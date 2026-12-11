//! A Claude Code or Codex CLI transcript, read as a conversation (ticket IMP2, spec:
//! `docs/specs/IMP2-cli-session-import.md`). Pure: text in, [`ParsedSession`] out.
//!
//! Follows T3's `AgentSessionScanner.ts` (`parseAgentSessionRecords`): user and assistant text
//! only; sidechain, meta and compact-summary records are skipped; Claude's command and shell
//! markup becomes what the user typed; Codex's duplicate copies of a prompt are dropped.

use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

/// The most messages a thread keeps: the first user message and the latest 199.
pub const MAX_MESSAGES: usize = 200;
const TITLE_CHARS: usize = 100;
/// Claude Code's model name for its own local errors, such as "Invalid API key".
const CLAUDE_SYNTHETIC_MODEL: &str = "<synthetic>";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    Claude,
    Codex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionMessage {
    pub role: Role,
    pub text: String,
    pub created_at: DateTime<Utc>,
    /// Where the message sits in the whole conversation, so a re-read of a longer transcript
    /// gives the same message the same slot.
    pub index: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedSession {
    pub session_id: String,
    /// The user's rename (Claude's `customTitle`).
    pub custom_title: Option<String>,
    /// The title the provider generated (Claude's `aiTitle`).
    pub generated_title: Option<String>,
    /// The first line of the first request.
    pub derived_title: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    /// Another app (Kiln, T3 Code, an SDK program) started it, not the user at a terminal.
    pub started_by_app: bool,
    /// The retained messages: the first user message, then the latest ones.
    pub messages: Vec<SessionMessage>,
    pub omitted: usize,
    pub created_at: DateTime<Utc>,
}

impl ParsedSession {
    /// The thread's title: the user's rename, the generated title, the Codex thread name, the
    /// first line of the first request.
    pub fn title(&self, codex_name: Option<&str>) -> String {
        self.custom_title
            .clone()
            .or_else(|| self.generated_title.clone())
            .or_else(|| codex_name.map(str::to_owned))
            .or_else(|| self.derived_title.clone())
            .unwrap_or_else(|| "Imported thread".to_owned())
    }
}

/// What the file's path and time say, for what the records leave out.
pub struct FileFacts<'a> {
    pub fallback_session_id: &'a str,
    pub last_active: DateTime<Utc>,
}

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("a fixed pattern"))
}

/// Text before the first non-blank line is dropped, trailing space too.
fn trim_blank_lines(text: &str) -> String {
    let body = text.trim_start_matches(|c: char| c.is_whitespace());
    let lead = &text[..text.len() - body.len()];
    let kept = match lead.rfind('\n') {
        Some(newline) => &text[newline + 1..],
        None => text,
    };
    kept.trim_end().to_owned()
}

fn extract_text(content: &Value) -> String {
    match content {
        Value::String(text) => trim_blank_lines(text),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| {
                matches!(
                    b["type"].as_str(),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .map(|b| trim_blank_lines(b["text"].as_str().unwrap_or_default()))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn timestamp(value: &Value, fallback: DateTime<Utc>) -> DateTime<Utc> {
    value
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map_or(fallback, |t| t.with_timezone(&Utc))
}

/// A string field, trimmed, `None` when empty.
fn text_of(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

// ---------------------------------------------------------------------------------------------
// Claude's own markup inside user turns.

/// How far the run of Claude's UI output blocks at the start of `text` goes.
fn claude_ui_output_end(text: &str) -> usize {
    static CELL: OnceLock<Regex> = OnceLock::new();
    let tags = [
        "local-command-stdout",
        "local-command-stderr",
        "local-command-caveat",
        "bash-stdout",
        "bash-stderr",
    ];
    let alternatives: Vec<String> = tags.iter().map(|t| format!("<{t}>.*?</{t}>\\s*")).collect();
    regex(&CELL, &format!("(?s)^(?:{})*", alternatives.join("|")))
        .find(text)
        .map_or(0, |m| m.end())
}

fn claude_command_blocks_end(text: &str) -> usize {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        "(?s)^(?:<command-name>.*?</command-name>\\s*|<command-message>.*?</command-message>\\s*|<command-args>.*?</command-args>\\s*)*",
    )
    .find(text)
    .map_or(0, |m| m.end())
}

/// Shell payloads can print closing tags verbatim, so a complete envelope is judged by its outer
/// tags; prose after a quoted block stays visible.
fn is_claude_shell_output(text: &str) -> bool {
    if text.starts_with("<bash-stderr>") {
        return text.ends_with("</bash-stderr>");
    }
    if !text.starts_with("<bash-stdout>") {
        return false;
    }
    static CELL: OnceLock<Regex> = OnceLock::new();
    text.ends_with("</bash-stdout>")
        || (text.ends_with("</bash-stderr>")
            && regex(&CELL, r"</bash-stdout>\s*<bash-stderr>").is_match(text))
}

/// A slash command as typed; its arguments may name the thread. `None` for any other text.
fn claude_command(text: &str) -> Option<(String, String)> {
    static START: OnceLock<Regex> = OnceLock::new();
    static NAME: OnceLock<Regex> = OnceLock::new();
    static MESSAGE: OnceLock<Regex> = OnceLock::new();
    static ARGS: OnceLock<Regex> = OnceLock::new();
    if !regex(&START, "^<command-(?:name|message)>").is_match(text)
        || claude_command_blocks_end(text) != text.len()
    {
        return None;
    }
    let capture = |cell: &'static OnceLock<Regex>, pattern: &str| {
        regex(cell, pattern)
            .captures(text)
            .map(|c| c[1].trim().to_owned())
    };
    let name = capture(&NAME, "(?s)<command-name>([^<]*)</command-name>")
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| {
            format!(
                "/{}",
                capture(&MESSAGE, "(?s)<command-message>([^<]*)</command-message>")
                    .unwrap_or_default()
            )
        });
    let args = capture(&ARGS, "(?s)<command-args>(.*?)</command-args>").unwrap_or_default();
    let shown = if args.is_empty() {
        name
    } else {
        format!("{name} {args}")
    };
    Some((shown, args))
}

/// What a Claude user turn shows the user typed, and the part of it that may name the thread.
fn claude_user_text(text: &str) -> (String, String) {
    static SCRATCH: OnceLock<Regex> = OnceLock::new();
    static INTERRUPTED: OnceLock<Regex> = OnceLock::new();
    static BASH_INPUT: OnceLock<Regex> = OnceLock::new();
    // Claude Desktop injects this reminder into sessions without a chosen folder.
    if let Some(reminder) = regex(
        &SCRATCH,
        r"(?s)^<system-reminder>\s*The user started this session without choosing a project folder, so your working directory is a scratch workspace the app created for it:.*?</system-reminder>(?:\r?\n)?",
    )
    .find(text)
    {
        let request = text[reminder.end()..].to_owned();
        return (request.clone(), request);
    }
    let output_end = claude_ui_output_end(text);
    if output_end == text.len()
        || text.starts_with("<task-notification>")
        || is_claude_shell_output(text)
        || regex(
            &INTERRUPTED,
            r"^\[Request interrupted by user(?: for tool use)?\]$",
        )
        .is_match(text)
    {
        return (String::new(), String::new());
    }
    if let Some(input) = regex(&BASH_INPUT, r"(?s)^<bash-input>(.*)</bash-input>$").captures(text) {
        return (format!("!{}", &input[1]), String::new());
    }
    claude_command(text).unwrap_or_else(|| {
        let from = if output_end > 0 {
            output_end
        } else {
            claude_command_blocks_end(text)
        };
        (text.to_owned(), text[from..].to_owned())
    })
}

/// Saved titles can be the raw markup of a user turn, such as the command that opened the session.
fn claude_title(title: &Value) -> Option<String> {
    let trimmed = text_of(title)?;
    (claude_user_text(&trimmed).0 == trimmed).then_some(trimmed)
}

// ---------------------------------------------------------------------------------------------
// Titles.

fn codex_title_preamble_end(text: &str) -> usize {
    static CELL: OnceLock<Regex> = OnceLock::new();
    let tags = [
        "recommended_plugins",
        "environment_context",
        "user_instructions",
        "INSTRUCTIONS",
        "in-app-browser-context",
        "external_codex_apps_open_page",
    ];
    let blocks: Vec<String> = tags
        .iter()
        .map(|t| format!(r"<{t}(?:\s[^>]*)?>.*?</{t}>"))
        .collect();
    let pattern = format!(
        r"(?s)^(?:\s*(?:{}|# AGENTS\.md instructions\b[^\n]*|## My request for Codex:))+",
        blocks.join("|")
    );
    regex(&CELL, &pattern).find(text).map_or(0, |m| m.end())
}

/// The first line of the request, at most 100 characters, cut between grapheme clusters.
fn derive_title(provider: Provider, text: &str) -> Option<String> {
    static PROJECT: OnceLock<Regex> = OnceLock::new();
    static WAKE: OnceLock<Regex> = OnceLock::new();
    let request = match provider {
        Provider::Codex => &text[codex_title_preamble_end(text)..],
        Provider::Claude => {
            let end = regex(
                &PROJECT,
                r#"(?s)^<project id="chan_[^"\s]+" type="project">(?:.*?</project>\s*|\z)"#,
            )
            .find(text)
            .map_or(0, |m| m.end());
            &text[end..]
        }
    };
    // Agent-started sessions wrap the prompt in a `<wake …>` envelope.
    let request = regex(&WAKE, r"(?s)^\s*<wake(?:\s[^>]*)?>(.*?)(?:</wake>|\z)")
        .replace(request, "$1")
        .into_owned();
    let line = request.trim().lines().next().unwrap_or_default();
    let mut title = String::new();
    let mut chars = 0;
    for grapheme in line.graphemes(true) {
        let count = grapheme.chars().count();
        if chars + count > TITLE_CHARS {
            break;
        }
        chars += count;
        title.push_str(grapheme);
    }
    let title = title.trim().to_owned();
    (!title.is_empty()).then_some(title)
}

// ---------------------------------------------------------------------------------------------
// Records.

fn records_of(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        // As T3: a stray byte spoils its line, not the file.
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(Value::is_object)
        .collect()
}

fn is_hidden_claude_record(record: &Value) -> bool {
    ["isSidechain", "isMeta", "isCompactSummary"]
        .iter()
        .any(|k| record[*k] == Value::Bool(true))
}

/// The cwd of a record, where Claude and Codex each keep it.
fn record_cwd(record: &Value) -> Option<String> {
    text_of(&record["cwd"]).or_else(|| text_of(&record["payload"]["cwd"]))
}

/// Parses a transcript. `None` when it holds no conversation worth a thread (no user message,
/// bare commands with no reply, only Claude's own error replies).
pub fn parse(provider: Provider, text: &str, facts: &FileFacts) -> Option<ParsedSession> {
    parse_records(provider, &records_of(text), facts)
}

/// [`parse`] over records already split, for a rewound Codex rollout that inherits a prefix.
pub fn parse_records(
    provider: Provider,
    records: &[Value],
    facts: &FileFacts,
) -> Option<ParsedSession> {
    Builder::new(provider, facts).run(records)
}

struct Draft {
    role: Role,
    text: String,
    created_at: DateTime<Utc>,
    /// A Codex user message that came from a response item, which an event copy may replace.
    codex_response_user: bool,
}

struct Builder<'a> {
    provider: Provider,
    facts: &'a FileFacts<'a>,
    messages: Vec<Draft>,
    first_user: Option<usize>,
    derived_title: Option<String>,
    bare_command_title: Option<String>,
    has_assistant: bool,
    has_synthetic_reply: bool,
    has_model_reply: bool,
}

impl<'a> Builder<'a> {
    fn new(provider: Provider, facts: &'a FileFacts<'a>) -> Self {
        Self {
            provider,
            facts,
            messages: Vec::new(),
            first_user: None,
            derived_title: None,
            bare_command_title: None,
            has_assistant: false,
            has_synthetic_reply: false,
            has_model_reply: false,
        }
    }

    fn retain(&mut self, draft: Draft, title_text: Option<&str>) {
        if draft.role == Role::User {
            if self.first_user.is_none() {
                self.first_user = Some(self.messages.len());
            }
            if self.derived_title.is_none() {
                self.derived_title = derive_title(self.provider, title_text.unwrap_or(&draft.text));
                self.bare_command_title.get_or_insert_with(|| {
                    derive_title(self.provider, &draft.text).unwrap_or_default()
                });
            }
        }
        self.has_assistant |= draft.role == Role::Assistant;
        self.messages.push(draft);
    }

    fn run(mut self, records: &[Value]) -> Option<ParsedSession> {
        let mut session_id = String::new();
        let mut custom_title: Option<String> = None;
        let mut generated_title: Option<String> = None;
        let mut model: Option<String> = None;
        let mut cwd: Option<String> = None;
        let mut branch: Option<String> = None;
        let mut started_by_app: Option<bool> = None;
        let mut has_codex_id = false;
        match self.provider {
            Provider::Claude => session_id = self.facts.fallback_session_id.to_owned(),
            Provider::Codex => {}
        }
        let canonical = (self.provider == Provider::Codex).then(|| canonical_codex_users(records));

        for (index, record) in records.iter().enumerate() {
            cwd = cwd.or_else(|| record_cwd(record));
            let at = timestamp(&record["timestamp"], self.facts.last_active);
            match self.provider {
                Provider::Claude => {
                    if is_hidden_claude_record(record) {
                        continue;
                    }
                    if started_by_app.is_none()
                        && let Some(entrypoint) = record["entrypoint"].as_str()
                    {
                        started_by_app =
                            Some(entrypoint.starts_with("sdk-") || entrypoint == "t3-code");
                    }
                    if let Some(id) = text_of(&record["sessionId"]) {
                        session_id = id;
                    }
                    if let Some(title) = claude_title(&record["aiTitle"]) {
                        generated_title = Some(title);
                    }
                    // Claude flushes the AI title after the user's rename; an empty rename
                    // clears it.
                    if let Some(renamed) = record.get("customTitle") {
                        custom_title = claude_title(renamed);
                    }
                    if let Some(name) = text_of(&record["gitBranch"]) {
                        branch = Some(name);
                    }
                    let message_model = text_of(&record["message"]["model"]);
                    if let Some(name) = &message_model
                        && name != CLAUDE_SYNTHETIC_MODEL
                    {
                        model = Some(name.clone());
                    }
                    let kind = record["type"].as_str();
                    let role = match kind {
                        Some("user") => Role::User,
                        Some("assistant") => Role::Assistant,
                        _ => continue,
                    };
                    let raw = extract_text(&record["message"]["content"]);
                    let (shown, title_text) = if role == Role::User {
                        claude_user_text(&raw)
                    } else {
                        (raw.clone(), raw)
                    };
                    if shown.is_empty() {
                        continue;
                    }
                    if role == Role::Assistant {
                        if message_model.as_deref() == Some(CLAUDE_SYNTHETIC_MODEL) {
                            self.has_synthetic_reply = true;
                        } else {
                            self.has_model_reply = true;
                        }
                    }
                    self.retain(
                        Draft {
                            role,
                            text: shown,
                            created_at: at,
                            codex_response_user: false,
                        },
                        Some(&title_text),
                    );
                }
                Provider::Codex => {
                    let payload = &record["payload"];
                    match record["type"].as_str() {
                        Some("session_meta") => {
                            if !has_codex_id
                                && let Some(id) = text_of(&payload["id"])
                                    .or_else(|| text_of(&payload["session_id"]))
                            {
                                session_id = id;
                                has_codex_id = true;
                            }
                            if started_by_app.is_none()
                                && let Some(originator) = payload["originator"].as_str()
                            {
                                started_by_app = Some(originator == "T3 Code");
                            }
                        }
                        Some("turn_context") => {
                            if let Some(name) = text_of(&payload["model"]) {
                                model = Some(name);
                            }
                        }
                        Some("event_msg") if payload["type"] == "user_message" => {
                            let text = payload["message"].as_str().unwrap_or_default();
                            if text.trim().is_empty() {
                                continue;
                            }
                            // Codex can duplicate prompts across formats; remove only matching
                            // response copies.
                            self.drop_response_copy(text);
                            self.retain(
                                Draft {
                                    role: Role::User,
                                    text: text.to_owned(),
                                    created_at: at,
                                    codex_response_user: false,
                                },
                                None,
                            );
                        }
                        Some("response_item") if payload["type"] == "message" => {
                            let role = match payload["role"].as_str() {
                                Some("user") => Role::User,
                                Some("assistant") => Role::Assistant,
                                _ => continue,
                            };
                            let text = extract_text(&payload["content"]);
                            if text.is_empty() {
                                continue;
                            }
                            if role == Role::User
                                && (canonical.as_ref().is_some_and(|set| set.contains(&index))
                                    || self.has_matching_event_in_turn(&text))
                            {
                                continue;
                            }
                            self.retain(
                                Draft {
                                    role,
                                    text,
                                    created_at: at,
                                    codex_response_user: role == Role::User,
                                },
                                None,
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
        self.finish(
            session_id,
            custom_title,
            generated_title,
            model,
            cwd,
            branch,
            started_by_app.unwrap_or(false),
        )
    }

    fn drop_response_copy(&mut self, text: &str) {
        let wanted = text.trim();
        for index in (0..self.messages.len()).rev() {
            let message = &self.messages[index];
            if message.role == Role::Assistant {
                break;
            }
            if message.codex_response_user && message.text.trim() == wanted {
                if self.first_user == Some(index) {
                    self.first_user = None;
                }
                self.messages.remove(index);
                break;
            }
        }
    }

    fn has_matching_event_in_turn(&self, text: &str) -> bool {
        let wanted = text.trim();
        for message in self.messages.iter().rev() {
            if message.role == Role::Assistant {
                return false;
            }
            if !message.codex_response_user && message.text.trim() == wanted {
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        self,
        session_id: String,
        custom_title: Option<String>,
        generated_title: Option<String>,
        model: Option<String>,
        cwd: Option<String>,
        branch: Option<String>,
        started_by_app: bool,
    ) -> Option<ParsedSession> {
        let claude = self.provider == Provider::Claude;
        let first_user = self.first_user?;
        let derived = self.derived_title.clone().filter(|t| !t.is_empty());
        if self.messages.is_empty()
            || session_id.trim().is_empty()
            // A Claude session of bare commands such as `/clear` that no reply followed did
            // nothing.
            || (claude && derived.is_none() && !self.has_assistant)
            // Nor did one whose only replies are Claude Code's own errors.
            || (claude && self.has_synthetic_reply && !self.has_model_reply)
        {
            return None;
        }
        let total = self.messages.len();
        let created_at = self
            .messages
            .first()
            .map_or(self.facts.last_active, |m| m.created_at);
        let all: Vec<SessionMessage> = self
            .messages
            .into_iter()
            .enumerate()
            .map(|(index, d)| SessionMessage {
                role: d.role,
                text: d.text,
                created_at: d.created_at,
                index,
            })
            .collect();
        let window_start = total.saturating_sub(MAX_MESSAGES);
        let mut messages: Vec<SessionMessage> = Vec::new();
        if first_user < window_start {
            messages.push(all[first_user].clone());
            messages.extend(all[total - (MAX_MESSAGES - 1)..].iter().cloned());
        } else {
            messages.extend(all[window_start..].iter().cloned());
        }
        let omitted = total - messages.len();
        let bare = self.bare_command_title.filter(|t| !t.is_empty());
        Some(ParsedSession {
            session_id,
            custom_title,
            generated_title,
            derived_title: derived.or(bare),
            model,
            cwd,
            branch,
            started_by_app,
            messages,
            omitted,
            created_at,
        })
    }
}

/// Indices of Codex response-item user messages whose prompt an event message repeats in the
/// same turn.
fn canonical_codex_users(records: &[Value]) -> std::collections::HashSet<usize> {
    use std::collections::HashSet;
    let mut result = HashSet::new();
    let mut event_texts: HashSet<String> = HashSet::new();
    let mut responses: Vec<(usize, String, String)> = Vec::new();
    let finish = |event_texts: &mut HashSet<String>,
                  responses: &mut Vec<(usize, String, String)>,
                  result: &mut HashSet<usize>| {
        let turns: HashSet<&String> = responses
            .iter()
            .filter(|(_, _, text)| event_texts.contains(text))
            .map(|(_, turn, _)| turn)
            .collect();
        for (index, turn, _) in responses.iter() {
            if turns.contains(turn) {
                result.insert(*index);
            }
        }
        event_texts.clear();
        responses.clear();
    };
    for (index, record) in records.iter().enumerate() {
        let payload = &record["payload"];
        match record["type"].as_str() {
            Some("response_item")
                if payload["type"] == "message" && payload["role"] == "assistant" =>
            {
                finish(&mut event_texts, &mut responses, &mut result);
            }
            Some("event_msg") if payload["type"] == "user_message" => {
                let text = payload["message"].as_str().unwrap_or_default().trim();
                if !text.is_empty() {
                    event_texts.insert(text.to_owned());
                }
            }
            Some("response_item") if payload["type"] == "message" && payload["role"] == "user" => {
                let turn = payload["internal_chat_message_metadata_passthrough"]["turn_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|t| !t.is_empty());
                let text = extract_text(&payload["content"]);
                if let Some(turn) = turn
                    && !text.is_empty()
                {
                    responses.push((index, turn.to_owned(), text.trim().to_owned()));
                }
            }
            _ => {}
        }
    }
    finish(&mut event_texts, &mut responses, &mut result);
    result
}

/// The `history_base` of a rewound Codex rollout: the thread whose first `end_byte_offset` bytes
/// it inherits.
pub fn codex_history_base(records: &[Value]) -> Option<(String, u64)> {
    let base = &records.iter().find(|r| r["type"] == "session_meta")?["payload"]["history_base"];
    Some((
        base["thread_id"].as_str()?.to_owned(),
        base["end_byte_offset"].as_u64()?,
    ))
}

/// Whether a Codex rollout belongs to a subagent, which is never a session of its own.
pub fn codex_is_subagent(records: &[Value]) -> bool {
    records
        .iter()
        .find(|r| r["type"] == "session_meta")
        .is_some_and(|meta| {
            let source = &meta["payload"]["source"];
            source.get("subagent").is_some() || source.get("subAgent").is_some()
        })
}

pub fn split_records(text: &str) -> Vec<Value> {
    records_of(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(records: &[Value]) -> String {
        records
            .iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    fn facts() -> FileFacts<'static> {
        FileFacts {
            fallback_session_id: "file-id",
            last_active: "2026-12-01T10:00:00Z".parse().unwrap(),
        }
    }

    fn claude_user(text: &str, at: &str) -> Value {
        json!({"type": "user", "timestamp": at, "sessionId": "s1", "cwd": "/work/app",
               "entrypoint": "cli", "message": {"role": "user", "content": text}})
    }

    fn claude_assistant(text: &str, at: &str, model: &str) -> Value {
        json!({"type": "assistant", "timestamp": at, "sessionId": "s1",
               "message": {"role": "assistant", "model": model,
                           "content": [{"type": "text", "text": text}]}})
    }

    #[test]
    fn a_claude_session_gives_its_conversation_title_model_and_folder() {
        let text = lines(&[
            claude_user("Fix the login bug\nit crashes", "2026-12-01T09:00:00Z"),
            claude_assistant("Looking now.", "2026-12-01T09:00:05Z", "claude-opus-5-5"),
            json!({"type": "ai-title", "aiTitle": "Login crash", "sessionId": "s1"}),
        ]);
        let session = parse(Provider::Claude, &text, &facts()).unwrap();
        assert_eq!(session.session_id, "s1");
        assert_eq!(session.title(None), "Login crash");
        assert_eq!(session.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(session.cwd.as_deref(), Some("/work/app"));
        assert!(!session.started_by_app);
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].role, Role::Assistant);
        assert_eq!(session.omitted, 0);
    }

    #[test]
    fn the_title_is_the_users_rename_then_the_generated_one_then_the_first_line() {
        let base = vec![
            claude_user("First line of the request\nmore", "2026-12-01T09:00:00Z"),
            claude_assistant("ok", "2026-12-01T09:00:05Z", "m"),
        ];
        let derived = parse(Provider::Claude, &lines(&base), &facts()).unwrap();
        assert_eq!(derived.title(None), "First line of the request");
        assert_eq!(derived.title(Some("Codex name")), "Codex name");
        let mut named = base.clone();
        named.push(json!({"aiTitle": "Generated", "sessionId": "s1"}));
        named.push(json!({"customTitle": "My name", "sessionId": "s1"}));
        let named = parse(Provider::Claude, &lines(&named), &facts()).unwrap();
        assert_eq!(named.title(None), "My name");
        let mut cleared = base;
        cleared.push(json!({"aiTitle": "Generated", "sessionId": "s1"}));
        cleared.push(json!({"customTitle": "", "sessionId": "s1"}));
        let cleared = parse(Provider::Claude, &lines(&cleared), &facts()).unwrap();
        assert_eq!(cleared.title(None), "Generated");
    }

    #[test]
    fn a_long_first_line_is_cut_at_a_hundred_characters() {
        let text = lines(&[
            claude_user(&"é".repeat(150), "2026-12-01T09:00:00Z"),
            claude_assistant("ok", "2026-12-01T09:00:05Z", "m"),
        ]);
        let session = parse(Provider::Claude, &text, &facts()).unwrap();
        assert_eq!(session.title(None).chars().count(), 100);
    }

    #[test]
    fn sidechain_meta_and_compact_summary_records_are_skipped() {
        let mut sidechain = claude_user("subagent prompt", "2026-12-01T09:00:01Z");
        sidechain["isSidechain"] = json!(true);
        let mut meta = claude_user("caveat", "2026-12-01T09:00:02Z");
        meta["isMeta"] = json!(true);
        let mut summary = claude_user("summary of earlier", "2026-12-01T09:00:03Z");
        summary["isCompactSummary"] = json!(true);
        let text = lines(&[
            claude_user("real request", "2026-12-01T09:00:00Z"),
            sidechain,
            meta,
            summary,
            claude_assistant("done", "2026-12-01T09:00:09Z", "m"),
        ]);
        let session = parse(Provider::Claude, &text, &facts()).unwrap();
        let texts: Vec<_> = session.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, ["real request", "done"]);
    }

    #[test]
    fn claude_markup_becomes_what_the_user_typed() {
        let text = lines(&[
            claude_user(
                "<command-name>/review</command-name>\n<command-message>review</command-message>\n<command-args>the diff</command-args>",
                "2026-12-01T09:00:00Z",
            ),
            claude_user(
                "<local-command-stdout>Reviewing…</local-command-stdout>",
                "2026-12-01T09:00:01Z",
            ),
            claude_user("<bash-input>ls -la</bash-input>", "2026-12-01T09:00:02Z"),
            claude_user(
                "<bash-stdout>total 0</bash-stdout><bash-stderr></bash-stderr>",
                "2026-12-01T09:00:03Z",
            ),
            claude_user("[Request interrupted by user]", "2026-12-01T09:00:04Z"),
            claude_assistant("Reviewed.", "2026-12-01T09:00:05Z", "m"),
        ]);
        let session = parse(Provider::Claude, &text, &facts()).unwrap();
        let texts: Vec<_> = session.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, ["/review the diff", "!ls -la", "Reviewed."]);
        // The arguments name the thread.
        assert_eq!(session.title(None), "the diff");
    }

    #[test]
    fn a_session_of_bare_commands_with_no_reply_is_not_a_session() {
        let text = lines(&[claude_user(
            "<command-name>/clear</command-name>\n<command-message>clear</command-message>\n<command-args></command-args>",
            "2026-12-01T09:00:00Z",
        )]);
        assert!(parse(Provider::Claude, &text, &facts()).is_none());
    }

    #[test]
    fn a_session_whose_only_replies_are_claudes_own_errors_is_not_a_session() {
        let text = lines(&[
            claude_user("hello", "2026-12-01T09:00:00Z"),
            claude_assistant("Invalid API key", "2026-12-01T09:00:01Z", "<synthetic>"),
        ]);
        assert!(parse(Provider::Claude, &text, &facts()).is_none());
        assert!(parse(Provider::Claude, "", &facts()).is_none());
    }

    #[test]
    fn the_entrypoint_says_whether_an_app_started_the_session() {
        for (entrypoint, by_app) in [
            ("cli", false),
            ("sdk-ts", true),
            ("sdk-cli", true),
            ("t3-code", true),
            ("vscode", false),
        ] {
            let mut first = claude_user("hi", "2026-12-01T09:00:00Z");
            first["entrypoint"] = json!(entrypoint);
            let text = lines(&[first, claude_assistant("yo", "2026-12-01T09:00:01Z", "m")]);
            let session = parse(Provider::Claude, &text, &facts()).unwrap();
            assert_eq!(session.started_by_app, by_app, "{entrypoint}");
        }
        // No entrypoint at all counts as the user's.
        let mut bare = claude_user("hi", "2026-12-01T09:00:00Z");
        bare.as_object_mut().unwrap().remove("entrypoint");
        let text = lines(&[bare, claude_assistant("yo", "2026-12-01T09:00:01Z", "m")]);
        assert!(
            !parse(Provider::Claude, &text, &facts())
                .unwrap()
                .started_by_app
        );
    }

    #[test]
    fn a_long_conversation_keeps_the_first_user_message_and_the_latest_199() {
        let mut records = vec![claude_user(
            "the very first request",
            "2026-12-01T08:00:00Z",
        )];
        for i in 0..300 {
            records.push(claude_assistant(
                &format!("reply {i}"),
                "2026-12-01T09:00:00Z",
                "m",
            ));
        }
        let session = parse(Provider::Claude, &lines(&records), &facts()).unwrap();
        assert_eq!(session.messages.len(), MAX_MESSAGES);
        assert_eq!(session.messages[0].text, "the very first request");
        assert_eq!(session.messages[1].text, "reply 101");
        assert_eq!(session.messages.last().unwrap().text, "reply 299");
        assert_eq!(session.omitted, 301 - MAX_MESSAGES);
        // The slot is the message's place in the whole conversation.
        assert_eq!(session.messages.last().unwrap().index, 300);
    }

    fn codex_meta(id: &str, originator: &str) -> Value {
        json!({"type": "session_meta", "timestamp": "2026-12-01T09:00:00Z",
               "payload": {"id": id, "cwd": "/work/lib", "originator": originator,
                           "source": "cli"}})
    }

    fn codex_event_user(text: &str, at: &str) -> Value {
        json!({"type": "event_msg", "timestamp": at,
               "payload": {"type": "user_message", "message": text}})
    }

    fn codex_response(role: &str, text: &str, at: &str, turn: Option<&str>) -> Value {
        let kind = if role == "user" {
            "input_text"
        } else {
            "output_text"
        };
        let mut payload = json!({"type": "message", "role": role,
                                 "content": [{"type": kind, "text": text}]});
        if let Some(turn) = turn {
            payload["internal_chat_message_metadata_passthrough"] = json!({"turn_id": turn});
        }
        json!({"type": "response_item", "timestamp": at, "payload": payload})
    }

    #[test]
    fn a_codex_rollout_drops_the_duplicate_copy_of_each_prompt() {
        let text = lines(&[
            codex_meta("019-aaa", "codex_cli_rs"),
            json!({"type": "turn_context", "payload": {"model": "gpt-5.5"}}),
            // Setup context comes first, as a user message of its own.
            codex_response(
                "user",
                "<environment_context>cwd</environment_context>",
                "2026-12-01T09:00:01Z",
                Some("t0"),
            ),
            codex_response("user", "Add a flag", "2026-12-01T09:00:02Z", Some("t1")),
            codex_event_user("Add a flag", "2026-12-01T09:00:02Z"),
            codex_response("assistant", "Added.", "2026-12-01T09:00:09Z", Some("t1")),
        ]);
        let session = parse(Provider::Codex, &text, &facts()).unwrap();
        assert_eq!(session.session_id, "019-aaa");
        assert_eq!(session.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(session.cwd.as_deref(), Some("/work/lib"));
        assert!(!session.started_by_app);
        let texts: Vec<_> = session.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "<environment_context>cwd</environment_context>",
                "Add a flag",
                "Added."
            ]
        );
        // The setup context is skipped when naming the thread.
        assert_eq!(session.title(None), "Add a flag");
        assert_eq!(session.title(Some("Renamed in Codex")), "Renamed in Codex");
    }

    #[test]
    fn codex_started_by_t3_code_is_another_apps_session() {
        let text = lines(&[
            codex_meta("019-bbb", "T3 Code"),
            codex_event_user("hello", "2026-12-01T09:00:02Z"),
            codex_response("assistant", "hi", "2026-12-01T09:00:03Z", None),
        ]);
        assert!(
            parse(Provider::Codex, &text, &facts())
                .unwrap()
                .started_by_app
        );
    }

    #[test]
    fn a_codex_subagent_rollout_is_recognised() {
        let mut meta = codex_meta("019-ccc", "codex_cli_rs");
        meta["payload"]["source"] = json!({"subagent": {"thread_spawn": {}}});
        assert!(codex_is_subagent(&[meta]));
        assert!(!codex_is_subagent(&[codex_meta("019-ddd", "codex_cli_rs")]));
    }

    #[test]
    fn a_rewound_rollout_names_the_history_it_inherits() {
        let mut meta = codex_meta("019-eee", "codex_cli_rs");
        meta["payload"]["history_base"] = json!({"thread_id": "019-aaa", "end_byte_offset": 1234});
        assert_eq!(codex_history_base(&[meta]), Some(("019-aaa".into(), 1234)));
        assert_eq!(codex_history_base(&[codex_meta("x", "y")]), None);
    }

    #[test]
    fn a_codex_title_skips_the_setup_blocks_before_the_request() {
        assert_eq!(
            derive_title(
                Provider::Codex,
                "<user_instructions>be nice</user_instructions>\n# AGENTS.md instructions for /x\n## My request for Codex:\nFix the build\nplease"
            )
            .as_deref(),
            Some("Fix the build")
        );
        assert_eq!(
            derive_title(
                Provider::Claude,
                "<wake reason=\"x\">Check the queue</wake>"
            )
            .as_deref(),
            Some("Check the queue")
        );
    }
}
