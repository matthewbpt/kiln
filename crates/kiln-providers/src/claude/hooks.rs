//! What Claude Code's hooks say of a CLI that runs a Terminal thread, as the events adapters emit.
//!
//! [`settings`] has the CLI post its hooks to Kiln; a [`HookReader`] follows one launch and turns
//! each payload into [`Step`]s. It knows nothing of runs: it names the turns itself, and says when
//! one starts. Payloads were recorded from Claude Code 2.1.358; fields and events it does not know
//! are ignored.
//!
//! Hooks say nothing of a turn the user stops, nor that they are turned off. For those the reader
//! is also given new rows of the session's transcript ([`HookReader::transcript`]) and the
//! terminal's title ([`HookReader::title`]). Both only add to the hooks: if Claude changes them,
//! an interrupted run ends with the next prompt or the CLI instead.

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use super::hook_subagents::{Notification, Subagents, notification_shaped, notifications};
use super::requests::Requests;
pub use super::requests::answer;
use super::subagents::{AGENT_TOOL, task_item_id};
use super::text;
use super::transcript::{self, Kind, NotificationOrigin};
use super::turn::{tool_item_kind, tool_result_text};
use crate::background::WakeNotice;
pub use crate::cli::{SessionChange, Step};
use crate::events::{
    ChildRequestEvent, FailureClass, ItemStatus, PrivateDetails, ProviderEvent, ProviderFailure,
    ProviderTurn, RequestKind, RuntimeRequest, RuntimeRequestStatus, ThreadDisposition, TurnItem,
    TurnItemKind, TurnStatus, TurnTerminal,
};
use crate::models::claude_reported_model_slug;
use crate::provider::HookEndpoint;

/// The hooks that can begin a turn, so Kiln may hold their answer ([`HookEndpoint::hold`]).
const HELD: [&str; 3] = ["UserPromptSubmit", "PreCompact", "PreToolUse"];
/// The hooks that only report.
const REPORTING: [&str; 8] = [
    "PostToolUse",
    "PostToolUseFailure",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "StopFailure",
    "PostCompact",
    "SessionEnd",
];
/// The file in the launch's own folder where the CLI notes each session it goes to, for
/// [`HookReader::sessions`]. Claude runs only commands for that hook, and one that posted it would
/// show the token among its arguments.
pub const SESSIONS: &str = "sessions.ndjson";
/// How long the CLI waits for an answer that Kiln does not hold.
const REPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// How much longer than a request can be answered the CLI waits for the answer: one given at the
/// last moment is still on its way.
const ANSWER_MARGIN: Duration = Duration::from_secs(10);
/// How long Claude must look idle before a turn it does not report on is over. A turn that ends
/// otherwise has its hook or its row by then.
pub const SETTLE: Duration = Duration::from_millis(1500);
/// How long a released prompt may wait for its transcript attribution.
const PROMPT_EVIDENCE_WAIT: Duration = Duration::from_secs(1);
/// Keep the hook queue bounded even if the CLI sends many tool results before the transcript.
const MAX_DEFERRED_HOOKS: usize = 16;
/// How much longer than Kiln holds an answer the CLI waits for it.
const HOLD_MARGIN: Duration = Duration::from_secs(2);

/// The `hooks` of the settings for one launch. If Kiln refuses a hook, is gone or takes too long,
/// Claude carries on.
pub(super) fn settings(endpoint: &HookEndpoint, private_dir: &Path) -> Map<String, Value> {
    let hook = |timeout: Duration| {
        json!([{"hooks": [{
            "type": "http",
            "url": endpoint.url,
            "headers": {"Authorization": endpoint.authorization_header},
            "timeout": timeout.as_secs(),
        }]}])
    };
    let held = HELD.map(|event| (event, endpoint.hold + HOLD_MARGIN));
    let reporting = REPORTING.map(|event| (event, REPORT_TIMEOUT));
    let asking = ("PermissionRequest", endpoint.answer_hold + ANSWER_MARGIN);
    let sessions = private_dir.join(SESSIONS).to_string_lossy().into_owned();
    // It must say nothing: that would be given to Claude.
    let note = format!("{{ cat; echo; }} >> '{}'", sessions.replace('\'', r"'\''"));
    let note = json!([{"hooks": [{
        "type": "command",
        "command": note,
        "timeout": REPORT_TIMEOUT.as_secs(),
    }]}]);
    held.into_iter()
        .chain(reporting)
        .chain([asking])
        .map(|(event, timeout)| (event.to_owned(), hook(timeout)))
        .chain([("SessionStart".to_owned(), note)])
        .collect()
}

/// The transcript whose new rows [`HookReader::transcript`] has a use for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wanted {
    Nothing,
    /// The one the hooks name.
    File(PathBuf),
    /// The prompt's evidence can refer to rows before the latest poll.
    Prompt(PathBuf),
    /// That of the session the CLI was started with; no hook has named it.
    Launched,
}

/// How a turn stands, for one who wants it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    /// It has ended, or never was.
    Over,
    /// The terminal's title shows Claude at work on it.
    Working,
    /// A permission request or question waits for the user.
    Waiting,
    /// The title shows Claude idle, and nothing is known to wait. What ended the turn may still be
    /// on its way.
    Idle,
    /// The title does not say.
    Open,
}

struct Turn {
    id: String,
    native_thread_id: String,
    /// Claude's id for the prompt; every hook of the turn carries it.
    prompt_id: Option<String>,
    replies: usize,
    compactions: usize,
    /// The compaction item still open.
    compacting: Option<TurnItem>,
    /// The turn is a `/compact` the user typed, so it ends with the compaction.
    only_compacts: bool,
    /// The turn has called a tool.
    used_tool: bool,
    /// The terminal's title showed Claude at work on it.
    seen_working: bool,
    began: DateTime<Utc>,
    /// The catalogue name of the model its latest reply came from.
    model: Option<String>,
}

struct PendingPrompt {
    session_id: String,
    prompt_id: Option<String>,
    prompt: String,
    notices: Vec<Notification>,
    joins: bool,
    submitted: DateTime<Utc>,
    evidence_until: Instant,
    sampled_before_submit: bool,
    seen_working: bool,
    hooks: Vec<Value>,
    ambiguous_rows: usize,
}

impl PendingPrompt {
    fn fresh(&self, row: &transcript::Row) -> bool {
        row.written
            .is_some_and(|written| written.timestamp_millis() >= self.submitted.timestamp_millis())
    }

    fn has_identity(&self, session: &str, evidence: &transcript::NotificationPrompt) -> bool {
        self.prompt_id.as_deref() == Some(evidence.prompt_id.as_str())
            && self.session_id == session
            && self.prompt == evidence.text
    }

    fn fresh_evidence(
        &self,
        row: &transcript::Row,
        evidence: &transcript::NotificationPrompt,
        turn: Option<&Turn>,
    ) -> bool {
        match evidence.origin {
            NotificationOrigin::Absorbed { tool_result_at } => {
                // The attachment's timestamp is from enqueueing. Its UUID must be new
                // since the pre-hook sample, and its tool result must be of this turn.
                self.sampled_before_submit
                    && self.joins
                    && turn.is_some_and(|turn| {
                        tool_result_at.timestamp_millis() >= turn.began.timestamp_millis()
                    })
            }
            _ => self.fresh(row),
        }
    }

    fn defers(&self, payload: &Value, name: &str) -> bool {
        self.hooks.len() < MAX_DEFERRED_HOOKS
            && payload["session_id"] == self.session_id
            && match name {
                "SubagentStart" | "SubagentStop" => true,
                "PreToolUse" | "PostToolUse" | "PostToolUseFailure" => {
                    payload["agent_id"].is_string()
                        || payload["prompt_id"].as_str() == self.prompt_id.as_deref()
                }
                // A request needs to be shown now. A new submission or end of turn also
                // needs to settle this input before it can be handled.
                _ => false,
            }
    }
}

fn prompt_fingerprint(session: &str, id: &str, prompt: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    (session, id, prompt).hash(&mut hasher);
    hasher.finish()
}

/// Follows one launch of the CLI through its hooks.
pub struct HookReader {
    launched: DateTime<Utc>,
    /// The conversation the CLI is in.
    session_id: String,
    /// It has left that one, for another that no hook has named yet.
    between: bool,
    /// The ones it has left, so that an old line of [`SESSIONS`] is told from a new one.
    gone_from: HashSet<String>,
    /// Why it last left one, as its `SessionEnd` hook says.
    left: SessionChange,
    /// A hook has arrived.
    heard: bool,
    /// Kiln was told that none do.
    told: bool,
    /// The transcript the last hook named.
    transcript: Option<PathBuf>,
    /// Whether the terminal's title shows Claude at work.
    working: bool,
    requests: Requests,
    turn: Option<Turn>,
    /// The turn that ended last. Another program's Stop hook can have Claude carry on with it.
    last: Option<Turn>,
    /// Typed while a turn ran. Claude reads them at the turn's next tool result; what is left
    /// when it ends becomes a turn of its own, which no prompt hook announces.
    queued: Vec<String>,
    pending: Option<PendingPrompt>,
    /// A transcript tail can be read more than once, including immediately before a submission.
    seen_prompt_rows: HashSet<String>,
    /// An indistinguishable row for an unresolved submission could arrive during a later one.
    unresolved_prompts: HashMap<u64, usize>,
    subagents: Subagents,
}

/// Whether the title shows Claude at work, or idle: finished, or waiting for the user. `None`:
/// it does not say.
fn shows_working(title: &str) -> Option<bool> {
    match title.chars().next()? {
        '✳' => Some(false),
        // The spinner, as it is and as it was in earlier versions.
        '◐'..='◓' | '\u{2800}'..='\u{28ff}' => Some(true),
        _ => None,
    }
}

impl HookReader {
    /// Follows a CLI started at `launched` in the conversation `session_id`.
    pub fn new(launched: DateTime<Utc>, session_id: String) -> Self {
        HookReader {
            launched,
            session_id,
            between: false,
            gone_from: HashSet::new(),
            left: SessionChange::Other,
            heard: false,
            told: false,
            transcript: None,
            working: false,
            requests: Requests::default(),
            turn: None,
            last: None,
            queued: Vec::new(),
            pending: None,
            seen_prompt_rows: HashSet::new(),
            unresolved_prompts: HashMap::new(),
            subagents: Subagents::default(),
        }
    }

    /// The conversation the CLI is in, as far as its hooks have told.
    pub fn session(&self) -> Option<&str> {
        (!self.between).then_some(&self.session_id)
    }

    /// Where a row that matters now would be written.
    pub fn wanted(&self) -> Wanted {
        match &self.transcript {
            Some(path) if self.pending.is_some() => Wanted::Prompt(path.clone()),
            Some(path) if self.turn.is_some() => Wanted::File(path.clone()),
            _ if !self.heard && !self.told => Wanted::Launched,
            _ => Wanted::Nothing,
        }
    }

    /// The hook endpoint samples the transcript before a candidate and before later hooks
    /// that might need to record its effects.
    pub fn wants_prompt_evidence(&self, payload: &Value) -> bool {
        self.pending.is_some()
            || (payload["hook_event_name"] == "UserPromptSubmit"
                && payload["prompt"].as_str().is_some_and(notification_shaped))
    }

    /// Claude can write the row once the hook returns. Even if the hook is dropped,
    /// the pending input settles after its acknowledgement budget and evidence wait.
    pub fn prompt_acknowledgement_due(&mut self, hold: Duration, sampled_before_submit: bool) {
        if let Some(pending) = &mut self.pending {
            pending.evidence_until = Instant::now() + hold + PROMPT_EVIDENCE_WAIT;
            pending.sampled_before_submit |= sampled_before_submit;
        }
    }

    /// Whether a request still waits for an answer, as far as Claude has shown.
    pub fn awaits(&self, request_id: &str) -> bool {
        self.requests.waits(request_id)
    }

    /// The hook of this request was let go without an answer.
    pub fn let_go(&mut self, request_id: &str) {
        self.requests.let_go(request_id);
    }

    /// Reads new lines of [`SESSIONS`]. They say nothing of whether the other hooks reach Kiln.
    pub fn sessions(&mut self, lines: &[u8]) -> Vec<Step> {
        let mut out = Vec::new();
        // The CLI has left the ones before.
        let last = lines.split(|byte| *byte == b'\n').rev();
        let last = last.filter_map(|line| serde_json::from_slice::<Value>(line).ok());
        let Some(payload) = last.into_iter().next() else {
            return out;
        };
        // One it left before the hooks named its present one is read too late to say anything.
        let noted = payload["session_id"].as_str().unwrap_or_default();
        if !self.between && noted != self.session_id && self.gone_from.contains(noted) {
            return out;
        }
        match payload["source"].as_str() {
            Some("clear") => self.left = SessionChange::Cleared,
            Some("resume") => self.left = SessionChange::Resumed,
            _ => {}
        }
        self.follow_session(&payload, &mut out);
        self.left = SessionChange::Other;
        self.between = false;
        out
    }

    /// Reads the transcript tail for attribution, including any parent rows.
    pub fn prompt_evidence(&mut self, lines: &[u8]) -> Vec<Step> {
        let mut out = Vec::new();
        for row in transcript::rows(lines) {
            self.attribute(&row, &mut out);
        }
        out
    }

    fn attribute(&mut self, row: &transcript::Row, out: &mut Vec<Step>) {
        let (Some(evidence), Some(session)) = (&row.notification_prompt, &row.session_id) else {
            return;
        };
        if !self.seen_prompt_rows.insert(row.uuid.clone()) {
            return;
        }
        let fingerprint = prompt_fingerprint(session, &evidence.prompt_id, &evidence.text);
        if let Some(pending) = &mut self.pending
            && pending.has_identity(session, evidence)
        {
            if pending.fresh_evidence(row, evidence, self.turn.as_ref()) {
                if self.unresolved_prompts.contains_key(&fingerprint) {
                    // The row may belong to any of these submissions. Account for it
                    // when settling this prompt, without acting on its attribution.
                    pending.ambiguous_rows += 1;
                } else {
                    self.finish_prompt(Some(evidence.origin), out);
                    self.subagents.report_roster(out);
                }
            }
        } else {
            // A row observed outside of an indistinguishable pending submission can
            // account for an earlier fallback. It must not suppress a later report.
            self.account_late_rows(fingerprint, 1);
        }
    }

    fn account_late_rows(&mut self, fingerprint: u64, rows: usize) {
        if let Entry::Occupied(mut count) = self.unresolved_prompts.entry(fingerprint) {
            *count.get_mut() = count.get().saturating_sub(rows);
            if *count.get() == 0 {
                count.remove();
            }
        }
    }

    /// Reads new lines of the transcript. A line may be given twice.
    pub fn transcript(&mut self, lines: &[u8]) -> Vec<Step> {
        let mut out = Vec::new();
        for row in transcript::rows(lines) {
            self.attribute(&row, &mut out);
            match row.kind {
                Kind::Stopped { .. } => {
                    if self.pending.as_ref().is_some_and(|pending| {
                        pending.prompt_id.is_some()
                            && pending.prompt_id == row.prompt_id
                            && row.session_id.as_deref() == Some(pending.session_id.as_str())
                            && pending.fresh(&row)
                    }) {
                        self.finish_prompt(None, &mut out);
                    }
                    let of_turn = |turn: &Turn| {
                        turn.prompt_id.is_some()
                            && turn.prompt_id == row.prompt_id
                            && row
                                .session_id
                                .as_ref()
                                .is_none_or(|id| id == &turn.native_thread_id)
                            && row.written.is_none_or(|written| {
                                written.timestamp_millis() >= turn.began.timestamp_millis()
                            })
                    };
                    if self.turn.as_ref().is_some_and(of_turn) {
                        self.stopped(&mut out);
                    }
                }
                // Claude waits for the prompt's hook before it writes the row. An older one is
                // from an earlier launch of the session.
                Kind::Prompt { typed: true } => {
                    let new = row.written.is_some_and(|written| written >= self.launched);
                    if new && !self.heard && !self.told {
                        self.told = true;
                        out.push(Step::NotReporting);
                    }
                }
                Kind::Reply => self.ran_on(&row, &mut out),
                _ => {}
            }
        }
        out
    }

    /// The model a reply of the running turn came from. Rows of subagents and `<synthetic>`
    /// notices are no replies of the conversation, and older ones are of an earlier turn.
    fn ran_on(&mut self, row: &transcript::Row, out: &mut Vec<Step>) {
        let (Some(turn), Some(written), Some(model)) = (&mut self.turn, row.written, &row.model)
        else {
            return;
        };
        // The transcript keeps milliseconds only.
        if written.timestamp_millis() < turn.began.timestamp_millis() {
            return;
        }
        let model = Some(claude_reported_model_slug(model));
        if turn.model != model {
            turn.model = model;
            out.push(Step::Event(Box::new(ProviderEvent::TurnUpdated {
                turn: ProviderTurn {
                    id: turn.id.clone(),
                    native_thread_id: turn.native_thread_id.clone(),
                    native_turn_id: None,
                    status: TurnStatus::Running,
                    model: turn.model.clone(),
                    token_usage: None,
                },
            })));
        }
    }

    /// The terminal's title changed. Also returns whether the turn may be over, to be decided by
    /// [`Self::settled`] after [`SETTLE`].
    pub fn title(&mut self, title: &str) -> (Vec<Step>, bool) {
        let mut out = Vec::new();
        if let Some(working) = shows_working(title) {
            // It shows idle for as long as anything waits for the user, whatever else goes on.
            // Only the change counts: a title may come later than the hook sent after it.
            if working && !self.working {
                over(self.requests.none_wait(), true, &mut out);
            }
            if !working {
                self.requests.idle();
            }
            self.working = working;
            if let Some(turn) = &mut self.turn {
                turn.seen_working |= working;
            }
            if let Some(pending) = &mut self.pending {
                pending.seen_working |= working;
            }
        }
        (out, self.withdrawn())
    }

    /// The title has stayed the same for [`SETTLE`].
    pub fn settled(&mut self) -> Vec<Step> {
        let mut out = Vec::new();
        if self.withdrawn() {
            self.stopped(&mut out);
        }
        out
    }

    /// How the turn that [`Step::StartTurn`] named stands.
    pub fn state_of(&self, provider_turn_id: &str) -> TurnState {
        match &self.turn {
            Some(turn) if turn.id == provider_turn_id => match (self.working, turn.seen_working) {
                (true, _) => TurnState::Working,
                (false, _) if self.requests.any_wait() => TurnState::Waiting,
                (false, true) => TurnState::Idle,
                (false, false) => TurnState::Open,
            },
            _ => TurnState::Over,
        }
    }

    /// Kiln looks in from time to time: something that should have come may not have.
    pub fn check(&mut self) -> Vec<Step> {
        let mut out = Vec::new();
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| Instant::now() >= pending.evidence_until)
        {
            self.finish_prompt(None, &mut out);
        }
        if self.subagents.overdue(Instant::now()) {
            self.subagents.report_roster(&mut out);
        }
        out
    }

    /// The user stopped the turn.
    fn stopped(&mut self, out: &mut Vec<Step>) {
        self.finish_prompt(None, out);
        self.subagents.turn_stopped(out);
        self.withdraw_requests(out);
        self.subagents.report_roster(out);
        self.end(TurnStatus::Interrupted, None, out);
    }

    /// Whether the turn looks stopped before Claude had done anything: Esc then puts the prompt
    /// back in the input, and leaves neither a hook nor a row. Once it has called a tool Claude
    /// can be idle in a turn, waiting for the user, and a stop always leaves a row.
    fn withdrawn(&self) -> bool {
        let stopped = |turn: &Turn| turn.seen_working && !turn.used_tool;
        // The title also shows idle while a subagent's request waits, whatever the turn does.
        !self.working
            && !self.requests.any_wait()
            && (self.turn.as_ref().is_some_and(stopped)
                || self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| !pending.joins && pending.seen_working))
    }

    /// Reads one hook's payload. Payloads must come in the order the CLI sent them.
    pub fn read(&mut self, payload: &Value) -> Vec<Step> {
        let mut out = Vec::new();
        let name = payload["hook_event_name"].as_str().unwrap_or_default();
        if let Some(pending) = &mut self.pending {
            if pending.defers(payload, name) {
                pending.hooks.push(payload.clone());
                return out;
            }
            self.finish_prompt(None, &mut out);
        }
        self.read_hook(name, payload, &mut out);
        out
    }

    fn read_hook(&mut self, name: &str, payload: &Value, out: &mut Vec<Step>) {
        self.heard = true;
        if payload["agent_id"].is_string() {
            self.read_subagent(name, payload, out);
        } else {
            self.read_own(name, payload, out);
        }
        // Afterwards, as the hook may have been the first of a turn.
        self.follow_requests(name, payload, out);
        self.withdraw_requests(out);
        self.subagents.report_roster(out);
    }

    /// A hook of a subagent: its own work, not the thread's turn. After `/clear` it may name
    /// another prompt, or none.
    fn read_subagent(&mut self, name: &str, payload: &Value, out: &mut Vec<Step>) {
        let subagents = &mut self.subagents;
        match name {
            "SubagentStart" => {
                let turn = self.turn.as_ref().or(self.last.as_ref());
                subagents.started(payload, turn.map(|turn| turn.id.as_str()), out);
            }
            "PreToolUse" => subagents.tool(payload, ItemStatus::Running, None, out),
            "PostToolUse" => {
                let output = &payload["tool_response"];
                subagents.tool(payload, ItemStatus::Completed, Some(output), out);
            }
            "PostToolUseFailure" => {
                let output = &payload["error"];
                subagents.tool(payload, ItemStatus::Failed, Some(output), out);
            }
            "SubagentStop" => {
                subagents.stopped(payload, out);
                subagents.listed(payload, out);
                if self.turn.is_none() {
                    subagents.idle(Instant::now());
                }
            }
            _ => {}
        }
    }

    /// A hook of the thread's own conversation.
    fn read_own(&mut self, name: &str, payload: &Value, out: &mut Vec<Step>) {
        if let Some(path) = payload["transcript_path"].as_str() {
            self.transcript = Some(path.into());
        }
        self.follow_session(payload, out);
        self.between = name == "SessionEnd";
        let manual = payload["trigger"] == "manual";
        match name {
            "UserPromptSubmit" => {
                let Some(prompt) = text(payload, "prompt") else {
                    return;
                };
                let prompt_id = text(payload, "prompt_id");
                let session_id = self.session_id.clone();
                let joins = self.turn.as_ref().is_some_and(|turn| {
                    turn.native_thread_id == session_id
                        && turn.prompt_id.is_some()
                        && turn.prompt_id == prompt_id
                });
                if let Some(notices) = notifications(&prompt) {
                    if !joins {
                        self.end(TurnStatus::Interrupted, None, out);
                        self.subagents.busy();
                        out.push(Step::PrepareTurn);
                    }
                    self.pending = Some(PendingPrompt {
                        session_id,
                        prompt_id,
                        prompt,
                        notices,
                        joins,
                        submitted: Utc::now(),
                        evidence_until: Instant::now() + PROMPT_EVIDENCE_WAIT,
                        sampled_before_submit: false,
                        seen_working: self.working,
                        hooks: Vec::new(),
                        ambiguous_rows: 0,
                    });
                } else {
                    self.typed_prompt(session_id, prompt_id, prompt, joins, out);
                }
            }
            "PreToolUse" => {
                self.follow_queue(payload, out);
                self.tool(payload, ItemStatus::Running, None, out);
            }
            "PostToolUse" => {
                self.follow_queue(payload, out);
                let output = &payload["tool_response"];
                self.tool(payload, ItemStatus::Completed, Some(output), out);
                self.steer(out);
            }
            "PostToolUseFailure" => {
                self.follow_queue(payload, out);
                let output = &payload["error"];
                self.tool(payload, ItemStatus::Failed, Some(output), out);
                self.steer(out);
            }
            "Stop" => {
                self.follow_queue(payload, out);
                self.reply(payload, out);
                // First, so that the thread never looks finished while it is not.
                self.subagents.listed(payload, out);
                self.subagents.idle(Instant::now());
                self.subagents.report_roster(out);
                self.end(TurnStatus::Completed, None, out);
            }
            "StopFailure" => {
                self.follow_queue(payload, out);
                let message = text(payload, "last_assistant_message")
                    .or_else(|| text(payload, "error_details"))
                    .unwrap_or_else(|| "Claude ended the turn with an error.".into());
                let failure = failure(FailureClass::ProviderError, message, text(payload, "error"));
                self.end(TurnStatus::Failed, Some(failure), out);
            }
            "PreCompact" => {
                if manual {
                    let prompt = match payload["custom_instructions"].as_str() {
                        Some(more) if !more.is_empty() => format!("/compact {more}"),
                        _ => "/compact".into(),
                    };
                    self.start(payload, prompt, None, out);
                }
                if let Some(turn) = &mut self.turn {
                    turn.only_compacts = manual;
                    turn.compactions += 1;
                    let id = format!("{}:compaction:{}", turn.id, turn.compactions);
                    let mut item = turn.item(id, ItemStatus::Running, compaction());
                    item.title = Some("Compacting context".into());
                    turn.compacting = Some(item.clone());
                    out.push(event(item));
                }
            }
            "PostCompact" => {
                let Some(turn) = &mut self.turn else {
                    return;
                };
                if let Some(mut item) = turn.compacting.take() {
                    item.status = ItemStatus::Completed;
                    item.title = Some("Context compacted".into());
                    out.push(event(item));
                }
                if turn.only_compacts {
                    self.end(TurnStatus::Completed, None, out);
                }
            }
            // Also `/clear` and `/resume`, after which the CLI goes on with another session.
            "SessionEnd" => {
                self.left = match payload["reason"].as_str() {
                    Some("clear") => SessionChange::Cleared,
                    Some("resume") => SessionChange::Resumed,
                    _ => SessionChange::Other,
                };
                self.queued.clear();
                self.end(TurnStatus::Interrupted, None, out);
            }
            _ => {}
        }
    }

    fn finish_prompt(&mut self, origin: Option<NotificationOrigin>, out: &mut Vec<Step>) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if origin.is_none()
            && let Some(id) = &pending.prompt_id
        {
            let fingerprint = prompt_fingerprint(&pending.session_id, id, &pending.prompt);
            *self.unresolved_prompts.entry(fingerprint).or_default() += 1;
            self.account_late_rows(fingerprint, pending.ambiguous_rows);
        }
        if matches!(
            origin,
            Some(NotificationOrigin::Claude | NotificationOrigin::Absorbed { .. })
        ) {
            let reports: Vec<_> = pending
                .notices
                .iter()
                .map(|notice| self.subagents.notified(notice, out))
                .collect();
            // The running turn has read a mid-turn notification already.
            if !pending.joins {
                let said: Vec<_> = pending
                    .notices
                    .into_iter()
                    .map(|notice| notice.summary)
                    .collect();
                let wake = WakeNotice::from_reports(&reports);
                self.start_turn(
                    pending.session_id,
                    pending.prompt_id,
                    said.join("\n"),
                    Some(wake),
                    out,
                );
            }
        } else {
            self.typed_prompt(
                pending.session_id,
                pending.prompt_id,
                pending.prompt,
                pending.joins,
                out,
            );
        }
        if !pending.joins
            && let Some(turn) = &mut self.turn
        {
            turn.began = pending.submitted;
            turn.seen_working |= pending.seen_working;
        }
        for hook in pending.hooks {
            let name = hook["hook_event_name"].as_str().unwrap_or_default();
            self.read_hook(name, &hook, out);
        }
    }

    fn typed_prompt(
        &mut self,
        session_id: String,
        prompt_id: Option<String>,
        prompt: String,
        joins: bool,
        out: &mut Vec<Step>,
    ) {
        if joins {
            self.queued.push(prompt);
        } else {
            // One taken back from the queue is typed again, or was dropped.
            self.queued.clear();
            self.start_turn(session_id, prompt_id, prompt, None, out);
        }
    }

    /// `/clear` and `/resume` are seen in [`SESSIONS`], or in the next hook if that comes first.
    fn follow_session(&mut self, payload: &Value, out: &mut Vec<Step>) {
        if let Some(id) = text(payload, "session_id").filter(|id| *id != self.session_id) {
            self.finish_prompt(None, out);
            let left = std::mem::replace(&mut self.session_id, id.clone());
            self.gone_from.insert(left);
            out.push(Step::SessionChanged {
                native_thread_id: id,
                why: std::mem::replace(&mut self.left, SessionChange::Other),
            });
        }
    }

    /// The CLI is gone. `crashed`: neither the user nor Kiln ended it.
    pub fn exited(&mut self, crashed: bool) -> Vec<Step> {
        let mut out = Vec::new();
        let (status, failure) = if crashed {
            let message = "Claude Code exited before the turn finished.".into();
            let code = Some("process_exit".into());
            let failure = failure(FailureClass::TransportError, message, code);
            (TurnStatus::Failed, Some(failure))
        } else {
            (TurnStatus::Interrupted, None)
        };
        let ended = if crashed {
            ItemStatus::Failed
        } else {
            ItemStatus::Interrupted
        };
        self.finish_prompt(None, &mut out);
        self.subagents.end_all(ended, &mut out);
        self.withdraw_requests(&mut out);
        self.subagents.report_roster(&mut out);
        self.end(status, failure, &mut out);
        out
    }

    /// Begins a turn. One still open is over: a hook was missed, or a stop went unnoticed.
    fn start(
        &mut self,
        payload: &Value,
        prompt: String,
        wake: Option<WakeNotice>,
        out: &mut Vec<Step>,
    ) {
        self.start_turn(
            text(payload, "session_id").unwrap_or_default(),
            text(payload, "prompt_id"),
            prompt,
            wake,
            out,
        );
    }

    fn start_turn(
        &mut self,
        native_thread_id: String,
        prompt_id: Option<String>,
        prompt: String,
        wake: Option<WakeNotice>,
        out: &mut Vec<Step>,
    ) {
        self.end(TurnStatus::Interrupted, None, out);
        let turn = Turn {
            id: format!("provider-turn:claude-terminal:{}", uuid::Uuid::new_v4()),
            native_thread_id,
            prompt_id,
            replies: 0,
            compactions: 0,
            compacting: None,
            only_compacts: false,
            used_tool: false,
            seen_working: self.working,
            began: Utc::now(),
            model: None,
        };
        out.push(Step::StartTurn {
            provider_turn_id: turn.id.clone(),
            native_thread_id: turn.native_thread_id.clone(),
            prompt,
            wake,
        });
        self.turn = Some(turn);
        // Only now, so that the thread never looks finished in between.
        self.subagents.busy();
        self.subagents.report_roster(out);
    }

    /// Work on a prompt no hook announced: Claude took up what was queued, all of it at once.
    fn follow_queue(&mut self, payload: &Value, out: &mut Vec<Step>) {
        let prompt_id = text(payload, "prompt_id");
        let latest = self.turn.as_ref().or(self.last.as_ref());
        if !self.queued.is_empty() && latest.is_some_and(|turn| turn.prompt_id != prompt_id) {
            let prompt = std::mem::take(&mut self.queued).join("\n");
            self.start(payload, prompt, None, out);
        }
    }

    /// The turn a hook belongs to: the open one, or the one that just ended if Claude carried on
    /// with it.
    fn turn_of(&mut self, payload: &Value) -> Option<&mut Turn> {
        let prompt_id = text(payload, "prompt_id");
        match &mut self.turn {
            Some(turn) => Some(turn),
            None => self
                .last
                .as_mut()
                .filter(|turn| turn.prompt_id.is_some() && turn.prompt_id == prompt_id),
        }
    }

    fn tool(
        &mut self,
        payload: &Value,
        status: ItemStatus,
        output: Option<&Value>,
        out: &mut Vec<Step>,
    ) {
        let Some(turn) = self.turn_of(payload) else {
            return;
        };
        turn.used_tool = true;
        if payload["tool_name"] == AGENT_TOOL {
            let turn_id = turn.id.clone();
            self.subagents.agent_tool(payload, Some(&turn_id), out);
        } else if let Some(item) = tool_item(payload, &turn.id, status, output) {
            out.push(event(item));
        }
    }

    /// Keeps track of what waits for the user, in the turn itself or in a subagent.
    fn follow_requests(&mut self, name: &str, payload: &Value, out: &mut Vec<Step>) {
        let agent = payload["agent_id"].as_str();
        match name {
            "PreToolUse" => self.requests.called(payload),
            "PostToolUse" | "PostToolUseFailure" => over(self.requests.ran(payload), true, out),
            // One that was refused goes on, and stops without a result of the call.
            "SubagentStop" => over(
                self.requests.agent_stopped(agent.unwrap_or_default()),
                true,
                out,
            ),
            "PermissionRequest" => {
                if agent.is_none() {
                    self.follow_queue(payload, out);
                }
                self.ask(agent, payload, out);
            }
            _ => {}
        }
    }

    /// Raises a request on the thread. That of a subagent belongs to the turn that launched it,
    /// over or not, and waits for as long as the subagent runs.
    fn ask(&mut self, agent: Option<&str>, payload: &Value, out: &mut Vec<Step>) {
        // Some subagents Claude starts by itself are not reported: theirs are the turn's own.
        let agent = agent.and_then(|agent| Some((agent, self.subagents.turn_of(agent)?)));
        let turn_id = match (&agent, &mut self.turn) {
            (Some((_, turn_id)), _) => (*turn_id).to_owned(),
            (None, Some(turn)) => {
                turn.used_tool = true;
                turn.id.clone()
            }
            (None, None) => return,
        };
        let agent = agent.map(|(agent, _)| agent.to_owned());
        let Some(asked) = self.requests.asked(payload, &turn_id) else {
            return;
        };
        let request = RuntimeRequest {
            id: asked.id.clone(),
            provider_turn_id: turn_id.clone(),
            native_request_ref: Some(asked.id.clone()),
            kind: asked.kind,
            status: RuntimeRequestStatus::Pending,
            decision: None,
            answers: None,
            private: (asked.kind != RequestKind::UserInput).then(|| PrivateDetails::ClaudeTool {
                tool: asked.tool.clone(),
                input: payload["tool_input"].clone(),
            }),
        };
        let item = TurnItem {
            id: format!("{}:request", asked.id),
            provider_turn_id: turn_id.clone(),
            native_item_ref: Some(asked.id),
            parent_item_id: None,
            status: ItemStatus::Waiting,
            title: Some(asked.tool),
            kind: asked.item,
        };
        let Some(agent) = agent else {
            out.push(Step::Event(Box::new(
                ProviderEvent::RuntimeRequestUpdated {
                    runtime_request: request,
                },
            )));
            out.push(event(item));
            return;
        };
        for part in [
            ChildRequestEvent::Request(request),
            ChildRequestEvent::Item(item),
        ] {
            out.push(Step::Event(Box::new(ProviderEvent::SubagentRequest {
                parent_item_id: task_item_id(&agent),
                provider_turn_id: turn_id.clone(),
                event: Box::new(part),
            })));
        }
    }

    /// Withdraws what subagents that ended were waiting for.
    fn withdraw_requests(&mut self, out: &mut Vec<Step>) {
        let subagents = &self.subagents;
        let gone = self.requests.withdrawn(|agent| subagents.ended(agent));
        over(gone, false, out);
    }

    fn steer(&mut self, out: &mut Vec<Step>) {
        if let Some(turn) = &self.turn {
            out.extend(self.queued.drain(..).map(|text| Step::Steer {
                provider_turn_id: turn.id.clone(),
                text,
            }));
        }
    }

    fn reply(&mut self, payload: &Value, out: &mut Vec<Step>) {
        let reply = text(payload, "last_assistant_message").filter(|text| !text.trim().is_empty());
        if let (Some(text), Some(turn)) = (reply, self.turn_of(payload)) {
            turn.replies += 1;
            let kind = TurnItemKind::AssistantMessage {
                text,
                streaming: false,
                delivery: None,
            };
            let id = format!("{}:reply:{}", turn.id, turn.replies);
            out.push(event(turn.item(id, ItemStatus::Completed, kind)));
        }
    }

    fn end(&mut self, status: TurnStatus, failure: Option<ProviderFailure>, out: &mut Vec<Step>) {
        let Some(turn) = self.turn.take() else {
            return;
        };
        self.requests
            .turn_ended(&turn.id, status == TurnStatus::Completed);
        out.push(Step::Event(Box::new(ProviderEvent::TurnTerminal(
            TurnTerminal {
                provider_turn_id: turn.id.clone(),
                native_thread_id: turn.native_thread_id.clone(),
                status,
                failure,
                thread_disposition: ThreadDisposition::Reusable,
                usage: None,
                native_turn_id: None,
            },
        ))));
        self.last = Some(turn);
    }
}

impl Turn {
    fn item(&self, id: String, status: ItemStatus, kind: TurnItemKind) -> TurnItem {
        TurnItem {
            id,
            provider_turn_id: self.id.clone(),
            native_item_ref: None,
            parent_item_id: None,
            status,
            title: None,
            kind,
        }
    }
}

fn over(requests: Vec<String>, answered: bool, out: &mut Vec<Step>) {
    out.extend(requests.into_iter().map(|request_id| Step::RequestOver {
        request_id,
        answered,
    }));
}

/// The tool call a hook is about, as an item of the turn.
pub(super) fn tool_item(
    payload: &Value,
    turn_id: &str,
    status: ItemStatus,
    output: Option<&Value>,
) -> Option<TurnItem> {
    let id = text(payload, "tool_use_id")?;
    let name = payload["tool_name"].as_str().unwrap_or_default();
    // The input as it ran: another hook may have changed it since the call was announced.
    let mut kind = tool_item_kind(name, &payload["tool_input"]);
    if let Some(output) = output {
        match &mut kind {
            TurnItemKind::CommandExecution { output: shown, .. } => {
                *shown = Some(command_output(output));
            }
            TurnItemKind::DynamicTool { output: shown, .. } => {
                *shown = Some(tool_output(output));
            }
            _ => {}
        }
    }
    Some(TurnItem {
        id: id.clone(),
        provider_turn_id: turn_id.to_owned(),
        native_item_ref: Some(id),
        parent_item_id: None,
        status,
        title: Some(name.to_owned()),
        kind,
    })
}

fn event(turn_item: TurnItem) -> Step {
    Step::Event(Box::new(ProviderEvent::TurnItemUpdated { turn_item }))
}

fn compaction() -> TurnItemKind {
    TurnItemKind::Compaction {
        before_token_count: None,
        after_token_count: None,
    }
}

fn failure(class: FailureClass, message: String, code: Option<String>) -> ProviderFailure {
    ProviderFailure {
        class,
        message,
        code,
        retryable: None,
        reset_at: None,
    }
}

/// A command's output, from the `Bash` tool's response or its error text.
fn command_output(response: &Value) -> String {
    match response {
        Value::Object(_) => ["stdout", "stderr"]
            .iter()
            .filter_map(|stream| response[stream].as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        other => tool_result_text(other),
    }
}

/// Text where the response is text (an MCP tool's content blocks), else the response as it is.
fn tool_output(response: &Value) -> Value {
    let read = tool_result_text(response);
    if read.is_empty() {
        response.clone()
    } else {
        Value::String(read)
    }
}
