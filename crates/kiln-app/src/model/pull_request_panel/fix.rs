//! **Fix in this thread**: whether the open thread can be asked, what is asked, and putting it in
//! the thread's draft. The text is T3's ([`pull_request_fix`]).
//!
//! [`pull_request_fix`]: kiln_protocol::composer_context::pull_request_fix

use kiln_protocol::composer_context::Excerpt;
use kiln_protocol::composer_context::pull_request_fix::{
    FINDING_LIMIT, Finding, FixAll, Handoff, PullRequestContext,
};
use kiln_protocol::orchestration::PullRequestState as WireState;

use super::{FailingCheck, OutstandingComment, OutstandingKind, PullRequestResults};
use crate::model::{AppState, PullRequestState, ThreadId};

/// Whether a fix can be asked for in the open thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixAvailability {
    Ready,
    /// Not until the agent's question is answered: an answer is plain text and holds nothing else.
    QuestionPending,
    /// The thread has no composer.
    Never,
}

/// How many of the listed items one request for all of them holds, and how many it doesn't.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixAllExtent {
    pub included: usize,
    /// Over the limit.
    pub omitted: usize,
    /// Comments in which a reader sees no text.
    pub wordless: usize,
}

impl PullRequestResults {
    /// The request to fix one of its failing checks.
    pub fn fix_check(&self, check: &FailingCheck) -> Handoff {
        self.context()
            .fix_check(&check.name, check.description.as_deref())
    }

    /// The request to do what one of its review comments asks for.
    pub fn fix_comment(&self, comment: &OutstandingComment) -> Handoff {
        let context = self.context();
        match &comment.kind {
            OutstandingKind::Thread(thread) => context.fix_thread(thread),
            OutstandingKind::ChangesRequested(review) => context.fix_review(review),
        }
    }

    /// The request to fix everything that is listed. `FixAll::included` counts through the failing
    /// checks, then the comments, both as they are listed.
    pub fn fix_all(&self) -> FixAll {
        let checks = self.checks.failing.iter().map(|check| Finding::Check {
            name: &check.name,
            description: check.description.as_deref(),
        });
        let comments = self
            .comments
            .items()
            .iter()
            .map(|comment| match &comment.kind {
                OutstandingKind::Thread(thread) => Finding::Thread(thread),
                OutstandingKind::ChangesRequested(review) => Finding::Review(review),
            });
        let findings: Vec<_> = checks.chain(comments).collect();
        self.context()
            .fix_all(&findings, !self.comments.is_complete())
    }

    /// How [`Self::fix_all`] divides the items, without writing the request.
    pub fn fix_all_extent(&self) -> FixAllExtent {
        let comments = self.comments.items();
        let wordless = comments.iter().filter(|c| !c.has_text()).count();
        let findings = self.checks.failing.len() + comments.len() - wordless;
        FixAllExtent {
            included: findings.min(FINDING_LIMIT),
            omitted: findings.saturating_sub(FINDING_LIMIT),
            wordless,
        }
    }

    /// The pull request as it is now, to go with a request.
    fn context(&self) -> PullRequestContext {
        let facts = &self.detail.facts;
        PullRequestContext {
            number: self.detail.number,
            title: facts.title.clone(),
            url: facts.url.clone(),
            head_branch: facts.head_branch.clone(),
            base_branch: facts.base_branch.clone(),
            state: match self.state {
                PullRequestState::Open | PullRequestState::Draft => WireState::Open,
                PullRequestState::Closed => WireState::Closed,
                PullRequestState::Merged => WireState::Merged,
            },
            is_draft: facts.is_draft,
        }
    }
}

impl AppState {
    pub fn fix_availability(&self) -> FixAvailability {
        if !self.has_message_field() {
            FixAvailability::Never
        } else if !self.can_add_to_message() {
            FixAvailability::QuestionPending
        } else {
            FixAvailability::Ready
        }
    }

    /// Adds a request to the message being written in `thread`, whose text is `text`: stores the
    /// attachments and returns the new text. `None` when the thread can't take it.
    pub fn add_handoff(
        &mut self,
        thread: &ThreadId,
        handoff: &Handoff,
        text: &str,
    ) -> Option<String> {
        if self.selected() != Some(thread) || self.fix_availability() != FixAvailability::Ready {
            return None;
        }
        for attachment in &handoff.attachments {
            self.add_excerpt(thread, Excerpt::Review(attachment.clone()))?;
        }
        let quotes = self.draft_quotes.entry(thread.clone()).or_default();
        quotes.origins.note(handoff);
        let text = handoff.add_to(text);
        // At once: an attachment the draft doesn't link is dropped.
        self.set_draft(text.clone());
        Some(text)
    }
}
