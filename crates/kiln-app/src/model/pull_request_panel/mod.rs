//! The right panel's Pull request tab: which pull request it shows, what the last reads of it
//! said, and when to read it again. [`AppState::pull_request_reads`] is asked after every change
//! and at the time it last gave; it answers with a command only when something is due, so nothing
//! is read while the tab is off screen.

mod checks;
mod comments;
mod fix;
mod progress;
mod reads;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use kiln_domain::pull_request_watch::Told;
use kiln_protocol::composer_context::pull_request_requested::FindingOrigins;
use kiln_protocol::orchestration::{
    PullRequestKey, PullRequestSnapshot, PullRequestState as WireState, UNKNOWN_HOST,
};
use kiln_protocol::pull_request::{
    self as wire, PullRequestActivity, PullRequestChecks, PullRequestDetail, PullRequestFacts,
};
use serde_json::Value;

pub use checks::{CheckOutcome, CheckSummary, FailingCheck, is_https, site_name};
pub use comments::{CommentSummary, OutstandingComment, OutstandingKind, Remark};
pub use fix::{FixAllExtent, FixAvailability};
use progress::SentMessages;
pub use progress::{ItemProgress, PullRequestProgress};
pub use reads::ReadFailure;
use reads::Slot;

use super::queue::{QueuedMessage, ThreadQueue};
use super::{AppState, Command, EnvironmentId, ItemId, PullRequestState, ThreadId, ThreadShell};

/// A pull request and the server it is read through.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PullRequestTarget {
    pub environment_id: EnvironmentId,
    pub reference: wire::PullRequestRef,
}

/// The pull request a thread's tab is about, as the thread itself describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadPullRequest {
    pub target: PullRequestTarget,
    /// Tells it from the thread's others, whatever the case of its host and repository.
    pub key: PullRequestKey,
    /// `#7`, or `owner/repo#7` when the thread has another #7.
    pub name: String,
    pub url: String,
    /// `None` until something has read it, and for one only the branch has.
    pub title: Option<String>,
    pub state: Option<PullRequestState>,
    /// What the server last recorded on the link; a new one means the host has news.
    snapshot: Option<Box<PullRequestSnapshot>>,
}

/// What one read asks for: a `pullRequests.*` method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullRequestMethod {
    Detail,
    Checks,
    /// The conversation: reviews and review threads.
    Activity,
}

/// What a [`PullRequestMethod`] answered.
#[derive(Clone, Debug, PartialEq)]
pub enum PullRequestAnswer {
    Detail(Result<Box<PullRequestDetail>, ReadFailure>),
    /// `None`: the host's checks can't be read by themselves.
    Checks(Result<Option<PullRequestChecks>, ReadFailure>),
    Activity(Result<Box<PullRequestActivity>, ReadFailure>),
}

/// What has been read of one pull request.
#[derive(Debug, Default)]
struct PullRequestReads {
    detail: Slot<Arc<PullRequestDetail>>,
    checks: Slot<Option<PullRequestChecks>>,
    activity: Slot<Arc<CommentSummary>>,
    /// The detail request the user's **Refresh** made.
    refresh: Option<u64>,
    /// The checks' answer that last had the detail read early.
    outdated_by: Option<u64>,
    /// The link's snapshot when it was last read.
    snapshot: Option<Box<PullRequestSnapshot>>,
}

impl PullRequestReads {
    /// Whether its checks are worth polling by themselves: T3 does so once the detail is there,
    /// while the pull request is open, unless the host can't answer.
    fn polls_checks(&self, supported: bool) -> bool {
        supported
            && self.is_open()
            && self.detail.good().is_some()
            && self.checks.good().is_none_or(|good| good.value.is_some())
    }

    /// Notes that these are asked for now, and gives each a request number.
    fn ask(
        &mut self,
        methods: Vec<PullRequestMethod>,
        requests: &mut u64,
        now: Instant,
    ) -> Vec<(PullRequestMethod, u64)> {
        let mut number = |method| {
            *requests += 1;
            match method {
                PullRequestMethod::Detail => self.detail.ask(*requests, now),
                PullRequestMethod::Checks => self.checks.ask(*requests, now),
                PullRequestMethod::Activity => self.activity.ask(*requests, now),
            }
            (method, *requests)
        };
        methods.into_iter().map(&mut number).collect()
    }

    /// The pull request itself, as the detail last gave it.
    fn facts(&self) -> Option<&PullRequestFacts> {
        self.detail.good().map(|good| &good.value.facts)
    }

    /// Open, or not known yet.
    fn is_open(&self) -> bool {
        checks::latest(self).is_none_or(|latest| latest.state == PullRequestState::Open)
    }

    fn comments(&self) -> CommentsReading {
        CommentsReading {
            last: self
                .activity
                .good()
                .map(|good| (good.value.clone(), good.read_at)),
            failure: self.activity.failure().map(|(failure, _)| failure.clone()),
        }
    }
}

/// The state of the tab, for every pull request shown so far.
#[derive(Debug, Default)]
pub struct PullRequestPanel {
    /// The linked pull request the user chose for a thread, until it is unlinked.
    chosen: HashMap<ThreadId, PullRequestKey>,
    reads: HashMap<PullRequestTarget, PullRequestReads>,
    sent: SentMessages,
    /// What watches have told each thread's agent.
    told: HashMap<ThreadId, Told>,
    /// The pull request on screen when reads were last considered.
    shown: Option<PullRequestTarget>,
    /// The last request and answer numbers given out.
    requests: u64,
    answers: u64,
}

/// What the tab shows of its pull request.
#[derive(Clone, Debug, PartialEq)]
pub enum PullRequestContent {
    Loading,
    /// Nothing was ever read, and this is why.
    Failed(ReadFailure),
    /// Its comments were read, but nothing else ever was, and this is why.
    CommentsOnly {
        comments: CommentsReading,
        failure: ReadFailure,
    },
    Read(PullRequestResults),
}

impl PullRequestContent {
    /// How many items are known to be left to fix.
    pub fn outstanding(&self) -> usize {
        match self {
            Self::Loading | Self::Failed(_) => 0,
            Self::CommentsOnly { comments, .. } => comments.items().len(),
            Self::Read(results) => results.outstanding(),
        }
    }
}

/// The last reading of the review comments. They are read apart from the rest, so they can be
/// missing, or older, on their own.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommentsReading {
    /// The last good answer, and when it came.
    pub last: Option<(Arc<CommentSummary>, DateTime<Utc>)>,
    /// Why the read after it failed. With neither, the first is still to come.
    pub failure: Option<ReadFailure>,
}

impl CommentsReading {
    /// The comments to deal with, oldest first.
    pub fn items(&self) -> &[OutstandingComment] {
        self.last
            .as_ref()
            .map_or(&[], |(summary, _)| &summary.outstanding)
    }

    /// Whether every comment there is has been read, and nothing has failed since.
    pub fn is_complete(&self) -> bool {
        self.failure.is_none() && self.last.as_ref().is_some_and(|(last, _)| !last.partial)
    }
}

/// The last results.
#[derive(Clone, Debug, PartialEq)]
pub struct PullRequestResults {
    pub detail: Arc<PullRequestDetail>,
    pub state: PullRequestState,
    pub checks: CheckSummary,
    pub comments: CommentsReading,
    /// When what is shown was read from the host.
    pub read_at: DateTime<Utc>,
    /// What could not be read since, so may be out of date.
    pub stale: Vec<StalePart>,
}

/// Part of the results whose last read failed.
#[derive(Clone, Debug, PartialEq)]
pub struct StalePart {
    pub part: ResultPart,
    pub failure: ReadFailure,
    /// When what is shown of it was read.
    pub read_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultPart {
    /// The pull request with its checks.
    Everything,
    /// The pull request itself, which a fix is asked for with. Its checks were read since.
    PullRequest,
    Checks,
}

impl PullRequestResults {
    /// How many items are left to fix. A finished pull request has none.
    pub fn outstanding(&self) -> usize {
        match self.state {
            PullRequestState::Open | PullRequestState::Draft => {
                self.checks.failing.len() + self.comments.items().len()
            }
            PullRequestState::Closed | PullRequestState::Merged => 0,
        }
    }
}

impl PullRequestPanel {
    /// What to read now that `shown` is on screen, and when to ask again if nothing changes.
    fn due(
        &mut self,
        shown: Option<&ThreadPullRequest>,
        checks_supported: bool,
        now: Instant,
    ) -> (Option<Command>, Option<Instant>) {
        let target = shown.map(|shown| &shown.target);
        let opened = self.shown.as_ref() != target;
        if opened {
            self.shown = target.cloned();
        }
        let Some(shown) = shown else {
            return (None, None);
        };
        let reads = self.reads.entry(shown.target.clone()).or_default();
        let news = match (&reads.snapshot, &shown.snapshot) {
            (Some(read), Some(link)) => !read.same_as_read(link),
            (None, Some(_)) => !opened && reads.detail.asked(),
            (_, None) => false,
        };
        let mut wanted = Vec::new();
        // Even over a read under way, which may predate the news or never be answered. The server
        // shares one read of the host among those who ask at the same time.
        let at_once = opened || news;
        let detail_every = reads.is_open().then_some(reads::DETAIL_INTERVAL);
        // Once for each answer of the checks: a server may go on giving an older detail.
        let outdated_by = checks::outdate_detail(reads)
            .filter(|_| reads.is_open() && reads.detail.waits_for().is_none());
        let outdated = outdated_by.is_some() && outdated_by != reads.outdated_by;
        if outdated {
            reads.outdated_by = outdated_by;
        }
        if at_once || outdated || reads.detail.is_due(detail_every, now) {
            wanted.push(PullRequestMethod::Detail);
        }
        // With the detail, and again by itself only after failing.
        if !wanted.is_empty() || (reads.is_open() && reads.activity.is_due(None, now)) {
            wanted.push(PullRequestMethod::Activity);
        }
        let checks_every = checks::latest(reads).map(|latest| checks::interval(latest.checks));
        if reads.polls_checks(checks_supported)
            && (at_once || reads.checks.is_due(checks_every, now))
        {
            wanted.push(PullRequestMethod::Checks);
        }
        let wanted = reads.ask(wanted, &mut self.requests, now);
        reads.snapshot = shown.snapshot.clone();
        let next = [
            reads.detail.due_at(detail_every),
            reads
                .is_open()
                .then(|| reads.activity.due_at(None))
                .flatten(),
            reads
                .polls_checks(checks_supported)
                .then(|| reads.checks.due_at(checks_every))
                .flatten(),
        ];
        let command = (!wanted.is_empty()).then(|| Command::ReadPullRequest {
            target: shown.target.clone(),
            reads: wanted,
            invalidate: false,
        });
        (command, next.into_iter().flatten().min())
    }

    /// Reads everything again, past the server's cache.
    fn refresh(
        &mut self,
        target: &PullRequestTarget,
        checks_supported: bool,
        now: Instant,
    ) -> Command {
        let reads = self.reads.entry(target.clone()).or_default();
        let mut wanted = vec![PullRequestMethod::Detail, PullRequestMethod::Activity];
        if reads.polls_checks(checks_supported) {
            wanted.push(PullRequestMethod::Checks);
        }
        let wanted = reads.ask(wanted, &mut self.requests, now);
        reads.refresh = reads.detail.waits_for();
        Command::ReadPullRequest {
            target: target.clone(),
            reads: wanted,
            invalidate: true,
        }
    }

    /// Takes an answer; one that a later request has replaced is dropped.
    pub(super) fn answered(
        &mut self,
        target: &PullRequestTarget,
        request: u64,
        answer: PullRequestAnswer,
        now: DateTime<Utc>,
    ) {
        let Some(reads) = self.reads.get_mut(target) else {
            return;
        };
        self.answers += 1;
        match answer {
            PullRequestAnswer::Detail(result) => {
                reads
                    .detail
                    .finish(request, result.map(Arc::from), self.answers, now)
            }
            PullRequestAnswer::Checks(result) => {
                // Advertised, yet not served: the detail's checks do.
                let result = match result {
                    Err(ReadFailure::Unsupported) => Ok(None),
                    result => result,
                };
                reads.checks.finish(request, result, self.answers, now)
            }
            PullRequestAnswer::Activity(result) => reads.activity.finish(
                request,
                result.map(|activity| Arc::new(CommentSummary::of(&activity))),
                self.answers,
                now,
            ),
        }
        self.sent.follow(target, reads);
    }

    /// The user sent a message.
    pub(super) fn message_sent(
        &mut self,
        thread: &ThreadId,
        id: &ItemId,
        text: &str,
        context: Option<&Value>,
        origins: FindingOrigins,
    ) {
        self.sent
            .sent(thread, id, text, context, origins, &self.reads);
    }

    /// The user changed a message in the queue, which still says this there. `origins`: of the
    /// findings it asks for now.
    pub(super) fn queued_message_edited(
        &mut self,
        thread: &ThreadId,
        queued: &QueuedMessage,
        origins: FindingOrigins,
    ) {
        self.sent.edited(thread, queued, origins, &self.reads);
    }

    /// Where the findings of a message sent from this app came from.
    pub(super) fn origins_of(&self, thread: &ThreadId, id: &ItemId) -> FindingOrigins {
        self.sent.origins_of(thread, id)
    }

    pub(super) fn message_refused(&mut self, thread: &ThreadId, id: &ItemId) {
        self.sent.refused(thread, id);
    }

    pub(super) fn queue_changed(&mut self, thread: &ThreadId, queue: &ThreadQueue) {
        self.sent.queue_changed(thread, queue, &self.reads);
    }

    /// The server shows these items in the thread's conversation.
    pub(super) fn in_conversation<'a>(
        &mut self,
        thread: &ThreadId,
        items: impl Iterator<Item = &'a ItemId> + Clone,
    ) {
        self.sent.in_conversation(thread, items);
    }

    pub(super) fn watch_told(&mut self, thread: ThreadId, told: Told) {
        self.told.insert(thread, told);
    }

    pub(super) fn forget_thread(&mut self, thread: &ThreadId) {
        self.sent.forget(thread);
        self.told.remove(thread);
    }

    /// The head commit of a pull request, as last read.
    fn head(&self, target: &PullRequestTarget) -> Option<&str> {
        self.reads.get(target)?.facts()?.head_sha.as_deref()
    }

    fn content(&self, target: &PullRequestTarget) -> PullRequestContent {
        let Some(reads) = self.reads.get(target) else {
            return PullRequestContent::Loading;
        };
        let Some((detail, latest)) = reads.detail.good().zip(checks::latest(reads)) else {
            let Some((failure, _)) = reads.detail.failure() else {
                return PullRequestContent::Loading;
            };
            let failure = failure.clone();
            let finished = reads
                .snapshot
                .as_ref()
                .is_some_and(|link| link.state != WireState::Open);
            return if finished || reads.activity.good().is_none() {
                PullRequestContent::Failed(failure)
            } else {
                PullRequestContent::CommentsOnly {
                    comments: reads.comments(),
                    failure,
                }
            };
        };
        let part = |part, failure: &ReadFailure, read_at| StalePart {
            part,
            failure: failure.clone(),
            read_at,
        };
        // The detail stays old however new the checks are. A failure of the checks matters only
        // while nothing newer than it is shown.
        let stale_detail = reads.detail.failure().map(|(failure, _)| {
            let of = if latest.alone {
                ResultPart::PullRequest
            } else {
                ResultPart::Everything
            };
            part(of, failure, detail.read_at)
        });
        let stale_checks = reads
            .checks
            .failure()
            .filter(|(_, answer)| {
                *answer > latest.answer && (latest.alone || stale_detail.is_none())
            })
            .map(|(failure, _)| part(ResultPart::Checks, failure, latest.read_at));
        PullRequestContent::Read(PullRequestResults {
            state: match latest.state {
                PullRequestState::Open if detail.value.facts.is_draft => PullRequestState::Draft,
                state => state,
            },
            checks: CheckSummary::of(latest.checks, &detail.value),
            comments: reads.comments(),
            read_at: latest.read_at,
            detail: detail.value.clone(),
            stale: stale_detail.into_iter().chain(stale_checks).collect(),
        })
    }
}

fn links(thread: &ThreadShell, wanted: &PullRequestKey) -> bool {
    let links = &thread.pull_requests.links;
    links.iter().any(|link| link.key().same_as(wanted))
}

impl AppState {
    /// The pull request the tab shows for this thread: the one the user chose, else T3's current
    /// link, else the one its branch has (`threadPullRequestPanelTarget`).
    pub fn thread_pull_request(&self, thread: &ThreadShell) -> Option<ThreadPullRequest> {
        let mut all = self.thread_pull_requests(thread);
        let chosen = self.pull_request_panel.chosen.get(&thread.id);
        let shown = chosen
            .and_then(|chosen| all.iter().position(|one| one.key == *chosen))
            .or(thread.pull_requests.current)
            .unwrap_or(0);
        (shown < all.len()).then(|| all.swap_remove(shown))
    }

    /// The pull requests the tab can show for this thread: its links, in their order, else the
    /// one its branch has.
    pub fn thread_pull_requests(&self, thread: &ThreadShell) -> Vec<ThreadPullRequest> {
        let Some(project) = self.project(&thread.project_id) else {
            return Vec::new();
        };
        let target = |key: &PullRequestKey| PullRequestTarget {
            environment_id: project.environment_id.clone(),
            reference: wire::PullRequestRef {
                project_id: kiln_protocol::ids::ProjectId::new(thread.project_id.as_str()),
                host: Some(key.host.clone()).filter(|host| host != UNKNOWN_HOST),
                repository: key.repository.clone(),
                number: key.number,
            },
        };
        let prs = &thread.pull_requests;
        if prs.links.is_empty() {
            let branch = prs.branch.iter().map(|branch| ThreadPullRequest {
                target: target(&branch.key),
                key: branch.key.normalized(),
                name: format!("#{}", branch.key.number),
                url: branch.url.clone(),
                title: None,
                state: None,
                snapshot: None,
            });
            return branch.collect();
        }
        let links = prs.links.iter().map(|link| {
            let same_number = prs.links.iter().filter(|other| other.number == link.number);
            ThreadPullRequest {
                target: target(&link.key()),
                key: link.key().normalized(),
                name: match same_number.count() {
                    1 => format!("#{}", link.number),
                    _ => format!("{}#{}", link.repository, link.number),
                },
                url: link.url.clone(),
                title: link.title.clone(),
                state: link.state,
                snapshot: link.snapshot.clone(),
            }
        });
        links.collect()
    }

    /// Has the tab show this one of a thread's linked pull requests.
    pub fn choose_pull_request(&mut self, id: &ThreadId, key: &PullRequestKey) {
        if self.thread(id).is_some_and(|thread| links(thread, key)) {
            self.pull_request_panel
                .chosen
                .insert(id.clone(), key.clone());
        }
    }

    /// Drops the choice of a pull request that the thread no longer links.
    pub(super) fn keep_linked_choice(&mut self, id: &ThreadId) {
        let chosen = self.pull_request_panel.chosen.get(id);
        if chosen.is_some_and(|key| !self.thread(id).is_some_and(|thread| links(thread, key))) {
            self.pull_request_panel.chosen.remove(id);
        }
    }

    /// The selected thread's pull request; `None` leaves the tab out.
    pub fn selected_pull_request(&self) -> Option<ThreadPullRequest> {
        self.thread_pull_request(self.selected_thread()?)
    }

    /// What the tab shows of a pull request.
    pub fn pull_request_content(&self, target: &PullRequestTarget) -> PullRequestContent {
        self.pull_request_panel.content(target)
    }

    /// Whether what **Refresh** asked for is still to come.
    pub fn refreshing_pull_request(&self, target: &PullRequestTarget) -> bool {
        self.pull_request_panel
            .reads
            .get(target)
            .is_some_and(|reads| {
                reads.refresh.is_some() && reads.detail.waits_for() == reads.refresh
            })
    }

    /// The tab's name: with how many items are left, once that is known.
    pub fn pull_request_tab_label(&self, target: &PullRequestTarget) -> String {
        match self.pull_request_content(target).outstanding() {
            0 => "Pull request".to_owned(),
            left => format!("Pull request · {left}"),
        }
    }

    /// The name of the machine that reads a pull request.
    pub fn pull_request_machine(&self, target: &PullRequestTarget) -> String {
        self.environments()
            .iter()
            .find(|environment| environment.id == target.environment_id)
            .map_or_else(
                || "the server".to_owned(),
                |environment| environment.label.clone(),
            )
    }

    fn reads_checks_alone(&self, target: &PullRequestTarget) -> bool {
        self.environments().iter().any(|environment| {
            environment.id == target.environment_id && environment.pull_request_checks
        })
    }

    /// What to read of the selected thread's pull request, and when to ask again. `on_screen`:
    /// the tab can be seen.
    pub fn pull_request_reads(
        &mut self,
        on_screen: bool,
        now: Instant,
    ) -> (Option<Command>, Option<Instant>) {
        let shown = on_screen.then(|| self.selected_pull_request()).flatten();
        let supported = shown
            .as_ref()
            .is_some_and(|shown| self.reads_checks_alone(&shown.target));
        self.pull_request_panel.due(shown.as_ref(), supported, now)
    }

    /// **Refresh**: the selected thread's pull request, read again from the host.
    pub fn refresh_pull_request(&mut self, now: Instant) -> Option<Command> {
        let target = self.selected_pull_request()?.target;
        let supported = self.reads_checks_alone(&target);
        Some(self.pull_request_panel.refresh(&target, supported, now))
    }

    /// Whether the thread has something to show in the tab.
    pub(super) fn has_pull_request_tab(&self, thread: Option<&ThreadId>) -> bool {
        thread
            .and_then(|id| self.thread(id))
            .is_some_and(|thread| self.thread_pull_request(thread).is_some())
    }
}
