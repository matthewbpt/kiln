//! What a message being written quotes: terminal output, and lines of a diff with a comment (spec:
//! `docs/reference/selection-quotes.md`).
//!
//! "Add to chat" stores an immutable excerpt in the thread's draft and puts a link to it in the
//! text, `[Build lines 12-14](t3-context://v1/terminal/terminal_<id>)`, which the composer draws
//! as a chip. The text and the excerpts stay together: removing the chip drops its
//! excerpt, and sending carries the excerpts the text still names as the message's `context`.

use kiln_protocol::composer_context::{self as wire, Excerpt, TerminalExcerpt};
use serde_json::Value;

use super::{AppState, ThreadId};

/// A link to an excerpt in a message's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExcerptLink {
    /// The whole link, as it sits in the text.
    pub range: std::ops::Range<usize>,
    pub kind: String,
    pub context_id: String,
    pub label: String,
}

/// The links to excerpts in `text`, in order.
pub fn excerpt_links(text: &str) -> Vec<ExcerptLink> {
    wire::collect_references(text)
        .into_iter()
        .filter(|o| Excerpt::is_kind(&o.kind))
        .map(|o| ExcerptLink {
            range: o.start..o.end,
            kind: o.kind,
            context_id: o.context_id,
            label: o.label,
        })
        .collect()
}

/// The lines of an excerpt with their terminal row numbers, as the agent reads them
/// (`12 | text`), the numbers right-aligned.
pub fn numbered_lines(excerpt: &TerminalExcerpt) -> String {
    let count = (excerpt.line_end + 1).saturating_sub(excerpt.line_start) as usize;
    let width = excerpt.line_end.to_string().len();
    excerpt
        .text
        .split('\n')
        .take(count)
        .enumerate()
        .map(|(i, line)| format!("{:>width$} │ {line}", excerpt.line_start as usize + i))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The records of `context` that are not excerpts.
fn other_records(context: Option<&Value>) -> Vec<Value> {
    context
        .filter(|c| c.get("version") == Some(&serde_json::json!(1)))
        .and_then(|c| c.get("records")?.as_array())
        .into_iter()
        .flatten()
        .filter(|record| !record["kind"].as_str().is_some_and(Excerpt::is_kind))
        .cloned()
        .collect()
}

/// The ids of the excerpts `text` links to.
fn referenced(text: &str) -> Vec<String> {
    excerpt_links(text)
        .into_iter()
        .map(|link| link.context_id)
        .collect()
}

impl AppState {
    /// What the selected thread's draft quotes.
    pub fn composer_excerpts(&self) -> &[Excerpt] {
        self.selected
            .as_ref()
            .and_then(|id| self.composer_excerpts.get(id))
            .map_or(&[], Vec::as_slice)
    }

    /// Whether the open thread has a field to write a message in: not one read from another
    /// machine, nor a subagent its provider runs, nor one that runs in the terminal.
    pub fn has_message_field(&self) -> bool {
        self.new_draft.is_none()
            && self.selected.as_ref().is_some_and(|id| {
                !self.is_linked(id) && self.subagent_bar(id).is_none() && !self.runs_in_terminal(id)
            })
    }

    /// Whether "Add to chat" is possible in the selected thread: it has a composer to write in
    /// (the new-thread page has no terminal or diff), and no question is waiting. A question's answer
    /// is plain text, so an excerpt could not ride along with it.
    pub fn can_add_to_message(&self) -> bool {
        self.new_draft.is_none()
            && self
                .selected
                .as_ref()
                .is_some_and(|id| !self.runs_in_terminal(id))
            && self.pending_question().is_none()
    }

    /// Stores `excerpt` in the selected thread's draft and returns the link to put in its text.
    /// `None` when [`Self::can_add_to_message`] says no.
    pub fn add_excerpt(&mut self, thread: &ThreadId, excerpt: Excerpt) -> Option<String> {
        if self.selected.as_ref() != Some(thread) || !self.can_add_to_message() {
            return None;
        }
        let reference = excerpt.reference();
        let pool = self.composer_excerpts.entry(thread.clone()).or_default();
        pool.retain(|e| e.context_id() != excerpt.context_id());
        pool.push(excerpt);
        Some(reference)
    }

    /// Drops the excerpts nothing links to any more: the draft's text, or the draft set aside
    /// while a queued message is edited.
    pub(super) fn prune_excerpts(&mut self, thread: &ThreadId) {
        let Some(pool) = self.composer_excerpts.get_mut(thread) else {
            return;
        };
        let mut keep = referenced(self.drafts.get(thread).map_or("", String::as_str));
        if let Some(editing) = self.editing_queued.get(thread) {
            keep.extend(referenced(&editing.stashed));
        }
        pool.retain(|e| keep.iter().any(|id| id == e.context_id()));
        if pool.is_empty() {
            self.composer_excerpts.remove(thread);
        }
    }

    /// The text to send and the `context` that goes with it: the excerpts `text` links to. A
    /// link whose excerpt is gone is dropped from the text (nothing could be sent for it).
    /// `original` is the `context` an edited message had: its other records stay.
    pub(super) fn message_context(
        &self,
        thread: &ThreadId,
        text: &str,
        original: Option<&Value>,
    ) -> (String, Option<Value>) {
        let pool = self
            .composer_excerpts
            .get(thread)
            .map_or(&[][..], Vec::as_slice);
        let mut records = other_records(original);
        let mut seen: Vec<&str> = Vec::new();
        let mut sent = String::new();
        let mut cursor = 0;
        for o in wire::collect_references(text) {
            sent.push_str(&text[cursor..o.start]);
            cursor = o.end;
            if !Excerpt::is_kind(&o.kind) {
                sent.push_str(&o.source);
                continue;
            }
            let Some(excerpt) = pool.iter().find(|e| e.context_id() == o.context_id) else {
                continue;
            };
            sent.push_str(&o.source);
            if !seen.contains(&excerpt.context_id()) {
                seen.push(excerpt.context_id());
                records.push(excerpt.record());
            }
        }
        sent.push_str(&text[cursor..]);
        let context =
            (!records.is_empty() || original.is_some()).then(|| wire::message_context(records));
        (sent.trim().to_owned(), context)
    }

    /// The excerpts a message being edited quoted, back in the draft's pool.
    pub(super) fn restore_excerpts(&mut self, thread: &ThreadId, context: Option<&Value>) {
        let pool = self.composer_excerpts.entry(thread.clone()).or_default();
        for excerpt in Excerpt::in_context(context) {
            if !pool.iter().any(|e| e.context_id() == excerpt.context_id()) {
                pool.push(excerpt);
            }
        }
    }
}
