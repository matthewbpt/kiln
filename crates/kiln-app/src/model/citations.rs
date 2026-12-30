//! Quotes of assistant responses (spec: `docs/reference/selection-quotes.md`): citing selected
//! words of the open thread, and going back from a quote to the response it came from.
//!
//! A quote is a link in the message's text that holds everything ([`AssistantCitation`]), so
//! drafts, queued messages and sent ones need nothing beside the text. Opening one selects its
//! thread and then waits, or asks for earlier turns, until the response is there: the view calls
//! [`AppState::step_citation`] after each update and scrolls when it answers [`CitationStep::Show`].

pub use kiln_protocol::assistant_citation::AssistantCitation;

use chrono::{DateTime, Utc};

use super::SelectionOutcome;
use super::linked::LinkedHistory;
use super::{AppState, Command, ConnectionState, ItemKind, ThreadId};

/// How many pages of earlier turns opening one quote may load (T3's `MAX_CITATION_PAGES`).
const MAX_PAGES: usize = 20;

/// What a proposed plan's item puts above the plan itself, as it renders. T3 shows the plan
/// alone, so positions in it count from after this.
const PLAN_HEADING: &str = "Proposed plan\n";

/// A quoted response being opened.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CitationJump {
    thread: ThreadId,
    citation: AssistantCitation,
    /// The thread, or the page asked for, has yet to answer.
    waiting: bool,
    /// It was shown from what is held of the thread. Once the thread is read, which starts its
    /// list over, it is shown once more.
    shown: bool,
    pages: usize,
}

/// What opening a quote needs next.
#[derive(Clone, Debug, PartialEq)]
pub enum CitationStep {
    /// Nothing is being opened, or its thread is still loading.
    Wait,
    /// Load earlier turns, then ask again.
    Load(Command),
    /// The response is this item of the open thread's transcript.
    Show {
        item: usize,
        citation: AssistantCitation,
    },
}

/// Why a quote could not be shown where it came from. The quote itself is always kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CitationNotice {
    pub title: &'static str,
    pub detail: &'static str,
    pub quote: String,
}

/// The part of a response's rendered text that quotes count positions in: its byte offset and
/// the text.
pub fn quotable_text<'a>(kind: &ItemKind, rendered: &'a str) -> (usize, &'a str) {
    let offset = match kind {
        ItemKind::ProposedPlan { .. } if rendered.starts_with(PLAN_HEADING) => PLAN_HEADING.len(),
        _ => 0,
    };
    // The renderer ends every block with a line break; T3 has none after the last.
    (offset, rendered[offset..].trim_end_matches('\n'))
}

impl AppState {
    /// Whether responses of the open thread can be cited: there is a composer to put the quote
    /// in, and no question is waiting (its answer is plain text).
    pub fn can_cite(&self) -> bool {
        self.has_message_field() && self.can_add_to_message()
    }

    /// The quote of the bytes `range` of the `rendered` text of the open thread's response `item`.
    /// `None` when it cannot be cited or holds no words.
    pub fn cite(
        &self,
        item: &super::ItemId,
        rendered: &str,
        range: std::ops::Range<usize>,
    ) -> Option<AssistantCitation> {
        if !self.can_cite() {
            return None;
        }
        let thread = self.selected()?;
        let kind = &self.transcript(thread).get(item)?.kind;
        response_markdown(kind)?;
        let (offset, text) = quotable_text(kind, rendered);
        let within = |at: usize| at.saturating_sub(offset).min(text.len());
        AssistantCitation::from_selection(
            self.environment_of(thread)?.id.as_str(),
            thread.as_str(),
            item.as_str(),
            text,
            within(range.start)..within(range.end),
        )
    }

    /// Starts opening the response `citation` quotes: its thread is selected (over a link when
    /// only a linked environment has it), and [`Self::step_citation`] does the rest.
    pub fn open_citation(
        &mut self,
        citation: &AssistantCitation,
        now: DateTime<Utc>,
    ) -> SelectionOutcome {
        self.citation_notice = None;
        self.citation_jump = None;
        let previous = self.selected().cloned();
        let thread = previous.as_ref().and_then(|from| {
            self.thread_in_environment(from, &citation.environment_id, &citation.thread_id)
        });
        let Some(thread) = thread else {
            self.citation_unavailable(citation);
            return SelectionOutcome::default();
        };
        self.clear_find_target();
        let outcome = self.select(&thread, now);
        self.show_conversation(&thread, true);
        self.citation_jump = Some(CitationJump {
            // A thread that was not on screen is read again: what is held of it may be old.
            waiting: previous.as_ref() != Some(&thread),
            thread,
            citation: citation.clone(),
            shown: false,
            pages: 0,
        });
        outcome
    }

    /// What the quote being opened needs now. Once the response is found, or cannot be, nothing
    /// is being opened any more.
    pub fn step_citation(&mut self) -> CitationStep {
        let Some(mut jump) = self.citation_jump.take() else {
            return CitationStep::Wait;
        };
        if self.selected() != Some(&jump.thread) {
            return CitationStep::Wait; // The user went elsewhere.
        }
        let items = self.transcript(&jump.thread).items();
        if let Some(item) = items
            .iter()
            .position(|item| item.id.as_str() == jump.citation.message_id)
        {
            if response_markdown(&items[item].kind).is_none() {
                self.citation_failed(
                    &jump.citation,
                    "The citation does not refer to an assistant response",
                    "The selected text is still saved in your citation.",
                );
                return CitationStep::Wait;
            }
            let citation = jump.citation.clone();
            if jump.waiting {
                let shown = std::mem::replace(&mut jump.shown, true);
                self.citation_jump = Some(jump);
                if shown {
                    return CitationStep::Wait;
                }
            }
            return CitationStep::Show { item, citation };
        }
        let mut load = None;
        if let Some(linked) = self.linked(&jump.thread) {
            let read = &linked.read;
            let failed = read.error.is_some() && !read.loaded
                || read.history == LinkedHistory::Failed && jump.pages > 0 && !jump.waiting;
            let settled = read.loaded
                && read.history != LinkedHistory::Loading
                && !(jump.waiting && jump.pages > 0);
            if failed || (settled && read.more_history && jump.pages >= MAX_PAGES) {
                self.citation_not_loaded(
                    &jump.citation,
                    "Load earlier turns, then open the citation to try again. Your saved quote is unchanged.",
                );
                return CitationStep::Wait;
            }
            if settled {
                load = self.load_earlier_linked(&jump.thread);
                if load.is_none() {
                    self.citation_unavailable(&jump.citation);
                    return CitationStep::Wait;
                }
                jump.pages += 1;
                jump.waiting = true;
            }
        } else if self.offline(&jump.thread) {
            self.citation_not_loaded(
                &jump.citation,
                "Its machine is not connected. Your saved quote is unchanged.",
            );
            return CitationStep::Wait;
        } else if !jump.waiting && self.transcripts.contains_key(&jump.thread) {
            // Our own threads are held whole.
            self.citation_unavailable(&jump.citation);
            return CitationStep::Wait;
        }
        self.citation_jump = Some(jump);
        load.map_or(CitationStep::Wait, CitationStep::Load)
    }

    /// One of our own threads was read. A linked one is in once its read says so, after its turns
    /// ([`Self::citation_read_changed`]).
    pub(super) fn citation_transcript_read(&mut self, thread: &ThreadId) {
        if !self.is_linked(thread) {
            self.citation_answered(thread);
        }
    }

    /// How reading a linked thread is going changed.
    pub(super) fn citation_read_changed(&mut self, thread: &ThreadId) {
        let loading = self
            .linked(thread)
            .is_some_and(|linked| linked.read.history == LinkedHistory::Loading);
        if !loading {
            self.citation_answered(thread);
        }
    }

    fn citation_answered(&mut self, thread: &ThreadId) {
        if let Some(jump) = &mut self.citation_jump
            && &jump.thread == thread
        {
            jump.waiting = false;
        }
    }

    /// The response was opened, but the quoted words are not in it any more, or more than once.
    pub fn citation_text_changed(&mut self, citation: &AssistantCitation) {
        self.citation_failed(
            citation,
            "The quoted text has changed",
            "Showing the source response. The saved quote is unchanged.",
        );
    }

    fn offline(&self, thread: &ThreadId) -> bool {
        self.environment_of(thread).is_some_and(|env| {
            !matches!(
                env.connection,
                ConnectionState::Connected | ConnectionState::Connecting
            )
        })
    }

    fn citation_not_loaded(&mut self, citation: &AssistantCitation, detail: &'static str) {
        self.citation_failed(citation, "Could not load the cited response", detail);
    }

    fn citation_unavailable(&mut self, citation: &AssistantCitation) {
        self.citation_failed(
            citation,
            "The cited response is unavailable",
            "It may have been removed. The selected text is still saved in your citation.",
        );
    }

    fn citation_failed(
        &mut self,
        citation: &AssistantCitation,
        title: &'static str,
        detail: &'static str,
    ) {
        self.citation_notice = Some(CitationNotice {
            title,
            detail,
            quote: citation.text.clone(),
        });
    }

    pub fn citation_notice(&self) -> Option<&CitationNotice> {
        self.citation_notice.as_ref()
    }

    pub fn dismiss_citation_notice(&mut self) {
        self.citation_notice = None;
    }
}

/// The Markdown of an item that is an assistant response, which is what can be cited.
pub fn response_markdown(kind: &ItemKind) -> Option<&str> {
    match kind {
        ItemKind::AssistantMessage { markdown, .. } | ItemKind::ProposedPlan { markdown, .. } => {
            Some(markdown)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
