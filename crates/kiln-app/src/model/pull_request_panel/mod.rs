//! The right panel's Pull request tab: which pull request it shows, what the last reads of it
//! said, and when to read it again. [`AppState::pull_request_reads`] is asked after every change
//! and at the time it last gave; it answers with a command only when something is due, so nothing
//! is read while the tab is off screen.

mod checks;
mod fix;
mod reads;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use kiln_protocol::orchestration::{PullRequestKey, PullRequestSnapshot};
use kiln_protocol::pull_request::{self as wire, PullRequestChecks, PullRequestDetail};

pub use checks::{CheckOutcome, CheckSummary, FailingCheck, is_https};
pub use fix::FixAvailability;
pub use reads::ReadFailure;
use reads::Slot;

use super::{AppState, Command, EnvironmentId, PullRequestState, ThreadId, ThreadShell};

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
}

/// What a [`PullRequestMethod`] answered.
#[derive(Clone, Debug, PartialEq)]
pub enum PullRequestAnswer {
    Detail(Result<Box<PullRequestDetail>, ReadFailure>),
    /// `None`: the host's checks can't be read by themselves.
    Checks(Result<Option<PullRequestChecks>, ReadFailure>),
}

/// What has been read of one pull request.
#[derive(Debug, Default)]
struct PullRequestReads {
    detail: Slot<Arc<PullRequestDetail>>,
    checks: Slot<Option<PullRequestChecks>>,
    /// The detail request the user's **Refresh** made.
    refresh: Option<u64>,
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

    /// Open, or not known yet.
    fn is_open(&self) -> bool {
        checks::latest(self).is_none_or(|latest| latest.state == PullRequestState::Open)
    }
}

/// The state of the tab, for every pull request shown so far.
#[derive(Debug, Default)]
pub struct PullRequestPanel {
    /// The linked pull request the user chose for a thread, until it is unlinked.
    chosen: HashMap<ThreadId, PullRequestKey>,
    reads: HashMap<PullRequestTarget, PullRequestReads>,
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
    Read(PullRequestResults),
}

/// The last results.
#[derive(Clone, Debug, PartialEq)]
pub struct PullRequestResults {
    pub detail: Arc<PullRequestDetail>,
    pub state: PullRequestState,
    pub checks: CheckSummary,
    /// When what is shown was read from the host.
    pub read_at: DateTime<Utc>,
    /// Why a later read failed: the results may be out of date.
    pub failure: Option<ReadFailure>,
}

impl PullRequestResults {
    /// How many items are left to fix. A finished pull request has none.
    pub fn outstanding(&self) -> usize {
        match self.state {
            PullRequestState::Open | PullRequestState::Draft => self.checks.failing.len(),
            PullRequestState::Closed | PullRequestState::Merged => 0,
        }
    }
}

impl PullRequestPanel {
    fn next_request(requests: &mut u64) -> u64 {
        *requests += 1;
        *requests
    }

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
        if at_once || reads.detail.is_due(detail_every, now) {
            let request = Self::next_request(&mut self.requests);
            reads.detail.ask(request, now);
            wanted.push((PullRequestMethod::Detail, request));
        }
        let checks_every = checks::latest(reads).map(|latest| checks::interval(latest.checks));
        if reads.polls_checks(checks_supported)
            && (at_once || reads.checks.is_due(checks_every, now))
        {
            let request = Self::next_request(&mut self.requests);
            reads.checks.ask(request, now);
            wanted.push((PullRequestMethod::Checks, request));
        }
        reads.snapshot = shown.snapshot.clone();
        let next = [
            reads.detail.due_at(detail_every),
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
        let request = Self::next_request(&mut self.requests);
        reads.detail.ask(request, now);
        reads.refresh = Some(request);
        let mut wanted = vec![(PullRequestMethod::Detail, request)];
        if reads.polls_checks(checks_supported) {
            let request = Self::next_request(&mut self.requests);
            reads.checks.ask(request, now);
            wanted.push((PullRequestMethod::Checks, request));
        }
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
        }
    }

    fn content(&self, target: &PullRequestTarget) -> PullRequestContent {
        let Some(reads) = self.reads.get(target) else {
            return PullRequestContent::Loading;
        };
        let Some((detail, latest)) = reads.detail.good().zip(checks::latest(reads)) else {
            return match reads.detail.failure() {
                Some((failure, _)) => PullRequestContent::Failed(failure.clone()),
                None => PullRequestContent::Loading,
            };
        };
        // A failure matters only while nothing newer than it is shown.
        let failure = [reads.detail.failure(), reads.checks.failure()]
            .into_iter()
            .flatten()
            .filter(|(_, answer)| *answer > latest.answer)
            .max_by_key(|(_, answer)| *answer)
            .map(|(failure, _)| failure.clone());
        PullRequestContent::Read(PullRequestResults {
            state: match latest.state {
                PullRequestState::Open if detail.value.facts.is_draft => PullRequestState::Draft,
                state => state,
            },
            checks: CheckSummary::of(latest.checks, &detail.value),
            read_at: latest.read_at,
            detail: detail.value.clone(),
            failure,
        })
    }
}

fn key(host: &str, repository: &str, number: u64) -> PullRequestKey {
    PullRequestKey {
        host: host.to_owned(),
        repository: repository.to_owned(),
        number,
    }
    .normalized()
}

fn links(thread: &ThreadShell, wanted: &PullRequestKey) -> bool {
    let links = &thread.pull_requests.links;
    links
        .iter()
        .any(|link| key(&link.host, &link.repository, link.number) == *wanted)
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
        let target = |host: &str, repository: &str, number: u64| PullRequestTarget {
            environment_id: project.environment_id.clone(),
            reference: wire::PullRequestRef {
                project_id: kiln_protocol::ids::ProjectId::new(thread.project_id.as_str()),
                host: Some(host.to_owned()).filter(|host| host != "unknown"),
                repository: repository.to_owned(),
                number,
            },
        };
        let prs = &thread.pull_requests;
        if prs.links.is_empty() {
            let branch = prs.branch.iter().map(|branch| ThreadPullRequest {
                target: target(&branch.host, &branch.repository, branch.number),
                key: key(&branch.host, &branch.repository, branch.number),
                name: format!("#{}", branch.number),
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
                target: target(&link.host, &link.repository, link.number),
                key: key(&link.host, &link.repository, link.number),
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
        match self.pull_request_content(target) {
            PullRequestContent::Read(results) if results.outstanding() > 0 => {
                format!("Pull request · {}", results.outstanding())
            }
            _ => "Pull request".to_owned(),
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
