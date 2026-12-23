//! Shared alert rules for T3's thread transitions. The caller supplies the snapshot and clock
//! and decides how to present the alerts. The watcher neither reads state nor schedules timers.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use chrono::{DateTime, Duration, Utc};
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{
    Actor, NotificationOutcome, PendingBackgroundTask, PendingBackgroundTaskKind,
    ProviderFailureClass, RuntimeRequestKind, ShellThreadStatus, ThreadProjection,
    ThreadRelationship, ThreadShell,
};

/// How long a background-wake completion waits for a final wake to follow (T3's
/// `RELEASED_COMPLETION_GRACE_MS`).
pub const WAKE_GRACE: Duration = Duration::seconds(5);

/// Why a thread wants the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Completion,
    Approval,
    /// The agent asked a question.
    Input,
    Failed,
    /// A provider usage limit stopped the run.
    Limited,
    /// A guest wrote to the thread.
    GuestRequest,
}

impl Reason {
    fn key(self) -> &'static str {
        match self {
            Self::Completion => "completion",
            Self::Approval => "approval",
            Self::Input => "input",
            Self::Failed => "failed",
            Self::Limited => "limited",
            Self::GuestRequest => "request",
        }
    }
}

/// Something to tell the user about a thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert<Id = ThreadId> {
    pub thread: Id,
    pub reason: Reason,
    /// The thread's title: the notification body.
    pub body: String,
}

/// Which thread reports an alert. An unlisted child's requests go to its nearest listed
/// ancestor. Its own outcomes stay silent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Target<Id> {
    #[default]
    Thread,
    Parent(Id),
    Hidden,
}

/// Whether a shell has its own row or reports through an ancestor.
pub fn thread_target(shell: &ThreadShell) -> Target<ThreadId> {
    let lineage = &shell.lineage;
    if lineage.relationship_to_parent == Some(ThreadRelationship::Subagent)
        || lineage.side_chat == Some(true)
        || lineage.workflow_step == Some(true)
    {
        lineage
            .parent_thread_id
            .clone()
            .map_or(Target::Hidden, Target::Parent)
    } else {
        Target::Thread
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    Approval,
    Input,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRequest {
    pub kind: RequestKind,
    pub id: Option<String>,
}

/// The part of a thread snapshot that determines whether it alerts. The id type lets desktop
/// callers retain their environment-specific routing and servers use their protocol ids.
#[derive(Clone, Debug)]
pub struct ThreadState<Id = ThreadId> {
    pub id: Id,
    pub title: String,
    pub target: Target<Id>,
    pub archived: bool,
    pub snoozed_at: Option<DateTime<Utc>>,
    pub snoozed_until: Option<DateTime<Utc>>,
    pub pending_request: Option<PendingRequest>,
    pub pending_guest_messages: u64,
    pub latest_run_id: Option<String>,
    pub working: bool,
    pub failed: bool,
    pub usage_limited: bool,
    pub latest_run_ok: bool,
    pub completed_at: Option<DateTime<Utc>>,
    pub stop_requested: bool,
    pub background_wake: bool,
    pub background_hold: bool,
    pub monitor_holds_wake: bool,
}

impl ThreadState {
    /// Not public: the shell omits pending guest messages and background wakes, so callers
    /// convert the projection.
    fn from_shell(shell: &ThreadShell) -> Self {
        use ShellThreadStatus as Status;

        let tasks = shell
            .pending_background_tasks
            .as_deref()
            .unwrap_or_default();
        let background_wake = shell.latest_run_background_wake == Some(true);
        Self {
            id: shell.id.clone(),
            title: shell.title.clone(),
            target: thread_target(shell),
            archived: shell.archived_at.is_some(),
            snoozed_at: shell.snoozed_at.flatten().map(|at| at.as_datetime()),
            snoozed_until: shell.snoozed_until.flatten().map(|at| at.as_datetime()),
            pending_request: shell
                .pending_runtime_request
                .as_ref()
                .map(|request| PendingRequest {
                    kind: if request.kind == RuntimeRequestKind::UserInput {
                        RequestKind::Input
                    } else {
                        RequestKind::Approval
                    },
                    id: Some(request.id.as_str().to_owned()),
                }),
            pending_guest_messages: shell.pending_guest_message_count.unwrap_or_default(),
            latest_run_id: shell
                .latest_run_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            working: shell.activity_run_status.flatten().is_some()
                || matches!(
                    shell.status,
                    Status::Preparing
                        | Status::Queued
                        | Status::Starting
                        | Status::Running
                        | Status::Waiting
                ),
            failed: shell.status == Status::Failed,
            usage_limited: shell.last_error_class == Some(Some(ProviderFailureClass::UsageLimit)),
            latest_run_ok: shell.latest_run_id.is_some() && shell.status == Status::Completed,
            completed_at: shell
                .latest_run_completed_at
                .flatten()
                .map(|at| at.as_datetime()),
            stop_requested: shell.latest_run_stop_requested == Some(true),
            background_wake,
            background_hold: crate::settlement::background_work_holds(tasks),
            monitor_holds_wake: monitor_holds_wake(tasks, background_wake),
        }
    }
}

impl<Id> ThreadState<Id> {
    /// The thread before anything happened in it: what a watcher that did not see it made is
    /// shown first, so that what it has already done counts as a change.
    pub fn as_begun(self) -> Self {
        Self {
            working: false,
            failed: false,
            latest_run_ok: false,
            latest_run_id: None,
            completed_at: None,
            pending_request: None,
            pending_guest_messages: 0,
            stop_requested: false,
            ..self
        }
    }
}

/// The guest messages still waiting, oldest first.
pub fn pending_guest_messages(
    projection: &ThreadProjection,
) -> impl DoubleEndedIterator<Item = &serde_json::Value> {
    projection
        .thread
        .guest_share
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(|share| share["messages"].as_array())
        .into_iter()
        .flatten()
        .filter(|message| message["status"] == "pending")
}

impl From<&ThreadProjection> for ThreadState {
    /// The server's view of a thread. Guest messages and the triggering message of a
    /// background wake are only in the projection. Leave deleted threads out of the snapshot.
    fn from(projection: &ThreadProjection) -> Self {
        let shell = crate::thread_shell(projection);
        let mut state = Self::from_shell(&shell);
        state.pending_guest_messages = pending_guest_messages(projection).count() as u64;
        let latest_run = shell
            .latest_run_id
            .as_ref()
            .and_then(|id| projection.runs.iter().find(|run| &run.id == id));
        // T3's isBackgroundWakeRunForShell: terminal notifications and delegated completions
        // finish normally. A user message steered into a progress wake makes it a normal run.
        state.background_wake = latest_run.is_some_and(|run| {
            crate::run_message(projection, run).is_some_and(|message| {
                message.delegated_completion.is_none()
                    && message.notification.as_ref().is_some_and(|notification| {
                        notification.outcome == NotificationOutcome::Updated
                            && matches!(
                                notification.source["kind"].as_str(),
                                Some("background_task" | "command" | "monitor")
                            )
                    })
            }) && !projection.messages.iter().any(|message| {
                message.run_id.as_ref() == Some(&run.id) && message.created_by == Actor::User
            })
        });
        state.monitor_holds_wake = monitor_holds_wake(
            shell
                .pending_background_tasks
                .as_deref()
                .unwrap_or_default(),
            state.background_wake,
        );
        state
    }
}

/// A pull request watch is a synthetic monitor and does not hold a background wake open.
pub fn monitor_holds_wake(tasks: &[PendingBackgroundTask], background_wake: bool) -> bool {
    background_wake
        && tasks.iter().any(|task| {
            task.kind == PendingBackgroundTaskKind::Monitor
                && !task.task_id.starts_with("pull-request-watch:")
        })
}

/// The listed thread that reports what an unlisted child of `parent` asks, found through any
/// unlisted parents between them. Missing or cyclic lineages have none.
pub fn listed_ancestor<'a, Id: Eq + Hash>(
    parent: &'a Id,
    target_of: impl Fn(&Id) -> Option<&'a Target<Id>>,
) -> Option<&'a Id> {
    let mut parent = parent;
    let mut seen = HashSet::new();
    while seen.insert(parent) {
        match target_of(parent)? {
            Target::Thread => return Some(parent),
            Target::Parent(ancestor) => parent = ancestor,
            Target::Hidden => break,
        }
    }
    None
}

/// Routes each child's request, given as `(id, target, waiting)`, up to its
/// [`listed_ancestor`]. Approval takes precedence if several children are waiting.
pub fn child_requests<'a, Id: Eq + Hash>(
    threads: impl Iterator<Item = (&'a Id, &'a Target<Id>, Option<RequestKind>)>,
) -> HashMap<&'a Id, RequestKind> {
    let threads: Vec<_> = threads.collect();
    let by_id: HashMap<_, _> = threads
        .iter()
        .map(|&(id, target, _)| (id, target))
        .collect();
    let mut children = HashMap::new();
    for &(_, target, waiting) in &threads {
        let (Target::Parent(parent), Some(kind)) = (target, waiting) else {
            continue;
        };
        if let Some(listed) = listed_ancestor(parent, |id| by_id.get(id).copied()) {
            let entry = children.entry(listed).or_insert(kind);
            if kind == RequestKind::Approval {
                *entry = kind;
            }
        }
    }
    children
}

/// What the gate needs to know of a thread at one moment (T3's `ThreadNotificationObservation`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Observation {
    /// Status and request (or run) while the thread needs the user.
    attention: Option<String>,
    reason: Option<Reason>,
    request_id: Option<String>,
    settled: bool,
    completed_at: Option<DateTime<Utc>>,
    background_wake: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Silence {
    archived: bool,
    stopped: bool,
    snoozed: bool,
}

impl Silence {
    fn any(self) -> bool {
        self.archived || self.stopped || self.snoozed
    }
}

fn observe_thread<Id>(
    thread: &ThreadState<Id>,
    child: Option<RequestKind>,
    now: DateTime<Utc>,
) -> (Observation, Silence) {
    let request = thread.pending_request.as_ref();
    let own_kind = request.map(|request| request.kind);
    let reason = if own_kind == Some(RequestKind::Approval) || child == Some(RequestKind::Approval)
    {
        Some(Reason::Approval)
    } else if own_kind == Some(RequestKind::Input) || child == Some(RequestKind::Input) {
        Some(Reason::Input)
    } else if thread.pending_guest_messages > 0 {
        Some(Reason::GuestRequest)
    } else if thread.working {
        None
    } else if thread.failed {
        Some(if thread.usage_limited {
            Reason::Limited
        } else {
            Reason::Failed
        })
    } else {
        None
    };
    // Only the thread's own approval or question has an id. A subagent is told by kind,
    // a guest or a failure by its run.
    let request_id = request
        .filter(|request| {
            reason
                == Some(match request.kind {
                    RequestKind::Approval => Reason::Approval,
                    RequestKind::Input => Reason::Input,
                })
        })
        .and_then(|request| request.id.clone());
    let attention = reason.map(|reason| match &request_id {
        Some(id) => format!("{}:{id}", reason.key()),
        None => format!(
            "{}:{}",
            thread.latest_run_id.as_deref().unwrap_or_default(),
            reason.key()
        ),
    });
    let settled = reason.is_none()
        && !thread.working
        && !thread.background_hold
        && thread.latest_run_ok
        && !thread.monitor_holds_wake;
    let completed_at = thread.completed_at.filter(|_| settled);
    let observation = Observation {
        attention,
        reason,
        request_id,
        settled,
        completed_at,
        background_wake: thread.background_wake,
    };
    // Snoozes suppress completions, including a completion observed after the snooze ended.
    // T3's attention alerts can still wake the thread. T3's `effectiveSnoozed` also ends a
    // snooze early when the thread raises its hand; that thread has no completion to suppress,
    // so it makes no difference here.
    let snoozed = thread.snoozed_until.is_some_and(|until| {
        now < until
            || completed_at
                .is_some_and(|at| at < until && thread.snoozed_at.is_none_or(|start| at >= start))
    });
    let silence = Silence {
        archived: thread.archived,
        stopped: thread.stop_requested,
        snoozed,
    };
    (observation, silence)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fire {
    Input,
    Completion,
}

struct Seen {
    observation: Observation,
    silence: Silence,
    title: String,
}

/// Remembers what each thread last looked like and says when a change is worth an alert
/// (T3's `createThreadNotificationGate` and the coordinator around it).
pub struct Watcher<Id = ThreadId> {
    seen: HashMap<Id, Seen>,
    /// The newest completion already alerted, or deliberately skipped.
    handled: HashMap<Id, DateTime<Utc>>,
    /// Wake completions waiting out [`WAKE_GRACE`]: the completion's time and when it is due.
    releases: HashMap<Id, (DateTime<Utc>, DateTime<Utc>)>,
    /// Requests seen since the thread last stopped needing the user.
    attended: HashMap<Id, HashSet<String>>,
}

impl<Id> Default for Watcher<Id> {
    fn default() -> Self {
        Self {
            seen: HashMap::new(),
            handled: HashMap::new(),
            releases: HashMap::new(),
            attended: HashMap::new(),
        }
    }
}

impl<Id: Clone + Eq + Hash> Watcher<Id> {
    /// Takes a full snapshot and returns the alerts its changes earn. Threads omitted from
    /// the snapshot are forgotten. First sightings establish a silent baseline.
    pub fn observe(&mut self, threads: &[ThreadState<Id>], now: DateTime<Utc>) -> Vec<Alert<Id>> {
        let children = child_requests(threads.iter().map(|thread| {
            let waiting = thread.pending_request.as_ref();
            let kind = waiting.filter(|_| !thread.archived).map(|r| r.kind);
            (&thread.id, &thread.target, kind)
        }));
        let mut alerts = Vec::new();
        let mut present = HashSet::new();
        for shell in threads
            .iter()
            .filter(|thread| thread.target == Target::Thread)
        {
            present.insert(&shell.id);
            let (observation, silence) =
                observe_thread(shell, children.get(&shell.id).copied(), now);
            if let Some(seen) = self.seen.get_mut(&shell.id)
                && seen.observation == observation
                && seen.silence == silence
            {
                // Nothing changed; only the title may have.
                seen.title.clone_from(&shell.title);
                continue;
            }
            let prior = self.seen.remove(&shell.id).map(|seen| seen.observation);
            let fire = self.gate(&shell.id, prior.as_ref(), &observation, silence, now);
            let reason = match fire {
                Some(Fire::Input) => observation.reason,
                Some(Fire::Completion) => Some(Reason::Completion),
                None => None,
            };
            if let Some(reason) = reason {
                alerts.push(Alert {
                    thread: shell.id.clone(),
                    reason,
                    body: shell.title.clone(),
                });
            }
            self.seen.insert(
                shell.id.clone(),
                Seen {
                    observation,
                    silence,
                    title: shell.title.clone(),
                },
            );
        }
        self.seen.retain(|id, _| present.contains(id));
        self.handled.retain(|id, _| present.contains(id));
        self.releases.retain(|id, _| present.contains(id));
        self.attended.retain(|id, _| present.contains(id));
        alerts
    }

    /// The wake completions whose grace has run out.
    pub fn poll(&mut self, now: DateTime<Utc>) -> Vec<Alert<Id>> {
        let due: Vec<Id> = self
            .releases
            .iter()
            .filter(|(_, (_, due))| *due <= now)
            .map(|(id, _)| id.clone())
            .collect();
        let mut alerts = Vec::new();
        for id in due {
            let Some((at, _)) = self.releases.remove(&id) else {
                continue;
            };
            self.handled.insert(id.clone(), at);
            if let Some(seen) = self.seen.get(&id) {
                alerts.push(Alert {
                    thread: id,
                    reason: Reason::Completion,
                    body: seen.title.clone(),
                });
            }
        }
        alerts
    }

    /// When [`Self::poll`] next has something.
    pub fn next_wake(&self) -> Option<DateTime<Utc>> {
        self.releases.values().map(|(_, due)| *due).min()
    }

    /// Forgets everything: the next sighting of every thread is a silent baseline again.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn skip(&mut self, id: &Id, at: Option<DateTime<Utc>>) {
        if let Some(at) = at
            && self.handled.get(id).is_none_or(|handled| at > *handled)
        {
            self.handled.insert(id.clone(), at);
        }
    }

    /// Whether a request or failure is one the user has not been told of.
    fn attend(&mut self, id: &Id, prior: Option<&Observation>, next: &Observation) -> bool {
        let Some(attention) = &next.attention else {
            self.attended.remove(id);
            return false;
        };
        if next.request_id.is_none() {
            return prior.and_then(|p| p.attention.as_ref()) != Some(attention);
        }
        self.attended
            .entry(id.clone())
            .or_default()
            .insert(attention.clone())
    }

    fn gate(
        &mut self,
        id: &Id,
        prior: Option<&Observation>,
        next: &Observation,
        silence: Silence,
        now: DateTime<Utc>,
    ) -> Option<Fire> {
        // The grace survives updates that keep the wake's completion; anything else cancels it.
        if let Some((at, _)) = self.releases.get(id)
            && Some(*at) == next.completed_at
            && !silence.any()
        {
            return None;
        }
        self.releases.remove(id);
        // A first sighting, an archived or snoozed thread and a stopped run never alert a
        // completion: what they finished is marked as handled.
        if prior.is_none() || silence.any() {
            self.skip(id, next.completed_at);
        }
        let fresh = self.attend(id, prior, next);
        if prior.is_none() || silence.archived {
            return None;
        }
        if fresh {
            return Some(Fire::Input);
        }
        let at = next.completed_at?;
        if !next.settled || self.handled.get(id).is_some_and(|handled| at <= *handled) {
            return None;
        }
        if next.background_wake {
            self.releases.insert(id.clone(), (at, now + WAKE_GRACE));
            return None;
        }
        self.handled.insert(id.clone(), at);
        Some(Fire::Completion)
    }
}
