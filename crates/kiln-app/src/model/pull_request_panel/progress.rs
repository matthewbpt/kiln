//! Whether an item of the tab is already in the user's unsent message, or was sent, or
//! named in a watch's wake. The message itself says so ([`RequestedFixes`]), and so does the wake
//! ([`Told`]). What was sent is kept in memory only.

use std::collections::{HashMap, HashSet};

use kiln_domain::pull_request_watch::Told;
use kiln_protocol::composer_context::Excerpt;
use kiln_protocol::composer_context::pull_request_requested::{PullRequestName, RequestedFixes};
use kiln_protocol::pull_request::{PullRequestCheck, PullRequestReviewThread};
use serde_json::Value;

use super::{
    FailingCheck, OutstandingComment, OutstandingKind, PullRequestReads, PullRequestTarget,
    ThreadPullRequest, checks,
};
use crate::model::queue::ThreadQueue;
use crate::model::{AppState, ItemId, ThreadId};

/// The one label of an item. The first that applies wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemProgress {
    InMessage,
    Sent,
    /// A watch woke the agent with it.
    AgentTold,
}

impl ItemProgress {
    pub fn label(self) -> &'static str {
        match self {
            Self::InMessage => "In your message",
            Self::Sent => "Sent",
            Self::AgentTold => "Agent told",
        }
    }
}

/// The messages sent from this app that ask for something to be fixed.
#[derive(Debug, Default)]
pub(super) struct SentMessages(HashMap<ThreadId, Vec<SentMessage>>);

#[derive(Debug)]
struct SentMessage {
    id: ItemId,
    text: String,
    attached: Vec<Excerpt>,
    asks: RequestedFixes,
    delivery: Delivery,
    since: HashMap<PullRequestTarget, Since>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    /// On its way, or in the conversation.
    Sent,
    /// Seen waiting in the thread's queue.
    Queued,
    /// Left the queue. It was removed, unless it turns up in the conversation.
    LeftQueue,
}

/// A check's name and page. Each run has a page of its own on GitHub; one without says nothing of
/// which commit it is on.
type CheckRun = (String, String);

fn check_runs(checks: &[PullRequestCheck]) -> HashSet<CheckRun> {
    let run = |check: &PullRequestCheck| Some((check.name.clone(), check.url.clone()?));
    checks.iter().filter_map(run).collect()
}

/// How a pull request was when it was first read for a message, and what is news since.
#[derive(Debug, Default)]
struct Since {
    head: Option<String>,
    new_head: bool,
    /// The checks there were that the detail, read before them, didn't list with that head. They
    /// may be a newer commit's.
    unplaced: HashSet<CheckRun>,
    /// Those the detail then listed with a new head: the message was about that commit.
    of_new_head: HashSet<CheckRun>,
    /// The reviews there were: a later one can say the same.
    reviews: Option<HashSet<String>>,
    threads: HashMap<String, Replies>,
}

#[derive(Debug)]
struct Replies {
    ids: HashSet<String>,
    count: u64,
    new: bool,
}

impl Replies {
    fn of(thread: &PullRequestReviewThread) -> Self {
        Replies {
            ids: thread.comments.iter().map(|c| c.id.clone()).collect(),
            count: thread.comment_count.unwrap_or(0),
            new: false,
        }
    }

    fn follow(&mut self, thread: &PullRequestReviewThread) {
        let now = Self::of(thread);
        // The count tells of those past the ones that are read.
        let new = self.new || now.count > self.count || !now.ids.is_subset(&self.ids);
        *self = Replies { new, ..now };
    }
}

impl Since {
    fn when_sent(reads: &PullRequestReads) -> Self {
        let mut since = Since::default();
        if let Some(latest) = checks::latest(reads).filter(|latest| latest.alone) {
            since.unplaced = check_runs(latest.checks);
        }
        since.follow(reads);
        since
    }

    fn follow(&mut self, reads: &PullRequestReads) {
        if let Some(facts) = reads.facts()
            && let Some(head) = &facts.head_sha
        {
            let listed = check_runs(&facts.checks);
            if self.head.as_ref().is_some_and(|known| known != head) {
                self.new_head = true;
                self.of_new_head = std::mem::take(&mut self.unplaced);
                self.of_new_head.retain(|run| listed.contains(run));
            } else {
                self.unplaced.retain(|run| !listed.contains(run));
            }
            self.head = Some(head.clone());
        }
        let Some(activity) = reads.activity.good() else {
            return;
        };
        let mut reviews = HashSet::new();
        for comment in &activity.value.outstanding {
            match &comment.kind {
                OutstandingKind::Thread(thread) => {
                    self.threads
                        .entry(thread.id.clone())
                        .and_modify(|replies| replies.follow(thread))
                        .or_insert_with(|| Replies::of(thread));
                }
                OutstandingKind::ChangesRequested(review) => {
                    reviews.insert(review.id.clone());
                }
            }
        }
        self.reviews.get_or_insert(reviews);
    }

    /// Whether the check may be the failure the message was about.
    fn same_commit(&self, check: &FailingCheck) -> bool {
        !self.new_head
            || check.reported_url.as_ref().is_some_and(|url| {
                self.of_new_head
                    .contains(&(check.name.clone(), url.clone()))
            })
    }
}

type Reads = HashMap<PullRequestTarget, PullRequestReads>;

impl SentMessage {
    fn new(id: ItemId, text: &str, context: Option<&Value>, reads: &Reads) -> Self {
        let attached = Excerpt::in_context(context);
        let mut message = SentMessage {
            id,
            asks: RequestedFixes::of(text, &attached),
            text: text.to_owned(),
            attached,
            delivery: Delivery::Sent,
            since: HashMap::new(),
        };
        message.since = reads
            .iter()
            .map(|(target, reads)| (target.clone(), Since::when_sent(reads)))
            .collect();
        message
    }

    fn follow(&mut self, target: &PullRequestTarget, reads: &PullRequestReads) {
        self.since.entry(target.clone()).or_default().follow(reads);
    }

    fn asks_for_check(
        &self,
        target: &PullRequestTarget,
        on: &PullRequestName<'_>,
        check: &FailingCheck,
    ) -> bool {
        self.asks
            .holds_check(on, &check.name, check.description.as_deref())
            && self
                .since
                .get(target)
                .is_none_or(|since| since.same_commit(check))
    }

    fn asks_for_comment(
        &self,
        target: &PullRequestTarget,
        on: &PullRequestName<'_>,
        comment: &OutstandingComment,
    ) -> bool {
        let since = self.since.get(target);
        holds_comment(&self.asks, on, comment)
            && since.is_none_or(|since| match &comment.kind {
                OutstandingKind::Thread(thread) => {
                    since.threads.get(&thread.id).is_none_or(|seen| !seen.new)
                }
                OutstandingKind::ChangesRequested(review) => since
                    .reviews
                    .as_ref()
                    .is_none_or(|seen| seen.contains(&review.id)),
            })
    }
}

fn holds_comment(
    asks: &RequestedFixes,
    on: &PullRequestName<'_>,
    comment: &OutstandingComment,
) -> bool {
    match &comment.kind {
        OutstandingKind::Thread(thread) => asks.holds_thread(&thread.id),
        OutstandingKind::ChangesRequested(review) => asks.holds_review(on, review),
    }
}

/// The URLs of what was said: a wake names one comment of a thread.
fn urls(comment: &OutstandingComment) -> Vec<&str> {
    match &comment.kind {
        OutstandingKind::Thread(thread) => {
            let said = thread.comments.iter();
            said.filter_map(|comment| comment.url.as_deref()).collect()
        }
        OutstandingKind::ChangesRequested(review) => review.url.as_deref().into_iter().collect(),
    }
}

impl SentMessages {
    pub(super) fn sent(
        &mut self,
        thread: &ThreadId,
        id: &ItemId,
        text: &str,
        context: Option<&Value>,
        reads: &Reads,
    ) {
        let message = SentMessage::new(id.clone(), text, context, reads);
        if !message.asks.is_empty() {
            self.0.entry(thread.clone()).or_default().push(message);
        }
    }

    /// The user changed a queued message. What it holds now follows once the queue has it.
    pub(super) fn edited(
        &mut self,
        thread: &ThreadId,
        id: &ItemId,
        text: &str,
        context: Option<&Value>,
        reads: &Reads,
    ) {
        let messages = self.0.entry(thread.clone()).or_default();
        if !messages.iter().any(|message| message.id == *id) {
            messages.push(SentMessage::new(id.clone(), text, context, reads));
        }
    }

    /// The thread's messages, but for those removed from the queue.
    fn still_sent(&self, thread: &ThreadId) -> impl Iterator<Item = &SentMessage> {
        let messages = self.0.get(thread).into_iter().flatten();
        messages.filter(|message| message.delivery != Delivery::LeftQueue)
    }

    pub(super) fn refused(&mut self, thread: &ThreadId, id: &ItemId) {
        if let Some(messages) = self.0.get_mut(thread) {
            messages.retain(|message| message.id != *id);
        }
    }

    pub(super) fn forget(&mut self, thread: &ThreadId) {
        self.0.remove(thread);
    }

    pub(super) fn queue_changed(&mut self, thread: &ThreadId, queue: &ThreadQueue, reads: &Reads) {
        for message in self.0.get_mut(thread).into_iter().flatten() {
            let waiting = queue.messages.iter().find(|m| m.message_id == message.id);
            if let Some(waiting) = waiting {
                let attached = Excerpt::in_context(waiting.context.as_ref());
                if waiting.text != message.text || attached != message.attached {
                    let id = message.id.clone();
                    *message = SentMessage::new(id, &waiting.text, waiting.context.as_ref(), reads);
                }
                message.delivery = Delivery::Queued;
            } else if message.delivery == Delivery::Queued {
                message.delivery = Delivery::LeftQueue;
            }
        }
    }

    /// The server shows these in the thread's conversation.
    pub(super) fn in_conversation<'a>(
        &mut self,
        thread: &ThreadId,
        items: impl Iterator<Item = &'a ItemId> + Clone,
    ) {
        for message in self.0.get_mut(thread).into_iter().flatten() {
            if message.delivery != Delivery::Sent && items.clone().any(|id| *id == message.id) {
                message.delivery = Delivery::Sent;
            }
        }
    }

    /// A pull request was read again.
    pub(super) fn follow(&mut self, target: &PullRequestTarget, reads: &PullRequestReads) {
        for message in self.0.values_mut().flatten() {
            message.follow(target, reads);
        }
    }
}

/// How far the items of one pull request are in a thread.
pub struct PullRequestProgress<'a> {
    target: &'a PullRequestTarget,
    on: PullRequestName<'a>,
    unsent: Vec<RequestedFixes>,
    sent: Vec<&'a SentMessage>,
    told: Option<&'a Told>,
    /// The URL its watch knows it by.
    linked_url: &'a str,
    head: Option<&'a str>,
}

impl PullRequestProgress<'_> {
    pub fn check(&self, check: &FailingCheck) -> Option<ItemProgress> {
        let description = check.description.as_deref();
        self.label(
            |asks| asks.holds_check(&self.on, &check.name, description),
            |message| message.asks_for_check(self.target, &self.on, check),
            |told| told.of_check(self.on.number, self.linked_url, self.head, &check.watched()),
        )
    }

    pub fn comment(&self, comment: &OutstandingComment) -> Option<ItemProgress> {
        self.label(
            |asks| holds_comment(asks, &self.on, comment),
            |message| message.asks_for_comment(self.target, &self.on, comment),
            |told| {
                urls(comment)
                    .iter()
                    .any(|url| told.of_comment(self.on.number, self.linked_url, url))
            },
        )
    }

    fn label(
        &self,
        unsent: impl Fn(&RequestedFixes) -> bool,
        sent: impl Fn(&SentMessage) -> bool,
        told: impl Fn(&Told) -> bool,
    ) -> Option<ItemProgress> {
        if self.unsent.iter().any(unsent) {
            Some(ItemProgress::InMessage)
        } else if self.sent.iter().any(|message| sent(message)) {
            Some(ItemProgress::Sent)
        } else if self.told.is_some_and(told) {
            Some(ItemProgress::AgentTold)
        } else {
            None
        }
    }
}

impl AppState {
    /// How far the items of the selected thread's pull request are. `url`: its own, as last read.
    pub fn pull_request_progress<'a>(
        &'a self,
        shown: &'a ThreadPullRequest,
        url: &'a str,
    ) -> PullRequestProgress<'a> {
        let thread = self.selected_thread();
        let id = thread.map(|thread| &thread.id);
        // The draft set aside while a queued message is edited is still unsent.
        let drafts = id.into_iter().flat_map(|id| {
            let aside = self.editing_queued.get(id).map(|editing| &editing.stashed);
            self.drafts.get(id).into_iter().chain(aside)
        });
        let panel = &self.pull_request_panel;
        PullRequestProgress {
            target: &shown.target,
            on: PullRequestName {
                number: shown.target.reference.number,
                url,
                only_one: thread.is_some_and(|thread| self.thread_pull_requests(thread).len() == 1),
            },
            unsent: drafts
                .map(|text| RequestedFixes::of(text, self.composer_excerpts()))
                .collect(),
            sent: id
                .map(|id| panel.sent.still_sent(id).collect())
                .unwrap_or_default(),
            told: id.and_then(|id| panel.told.get(id)),
            linked_url: &shown.url,
            head: panel.head(&shown.target),
        }
    }
}
