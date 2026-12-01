//! Desktop notifications, decided the way T3 decides them (`ThreadNotificationCoordinator.tsx`,
//! `.logic.ts` and `threadNotifications.ts` in `apps/web`): shell transitions of the threads in
//! the list go in, [`Alert`]s come out, and [`present`] says how each is shown. No I/O and no
//! clock of its own: the caller passes `now`, so every rule is testable.
//!
//! What alerts:
//! - a thread starts waiting on an approval, an answer, a guest, or fails (also: hits a usage
//!   limit), once for each request or failure;
//! - a run completes (but not one the user stopped, not one a monitor still holds open, and a
//!   background-wake run only after [`WAKE_GRACE`] with no follow-up run starting).
//!
//! What never alerts: a thread's first sighting (opening the app, reconnecting, a new machine
//! coming online is a silent baseline), archived and snoozed threads (a completion that landed
//! during a snooze stays silent after the wake), and threads that are not listed (subagents,
//! side chats, workflow steps, delegated tasks: their parent's row speaks for them).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};

use super::AppState;
use super::types::{SessionStatus, ThreadId, ThreadShell};

/// How long a background-wake completion waits for a final wake to follow (T3's
/// `RELEASED_COMPLETION_GRACE_MS`).
pub(super) const WAKE_GRACE: Duration = Duration::milliseconds(5_000);

/// The most in-app toasts shown at once; the oldest give way.
const MAX_TOASTS: usize = 4;

/// T3's `notificationMode` client setting, with its wire values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotificationMode {
    #[default]
    Off,
    Notifications,
    Sound,
    NotificationsAndSound,
}

impl NotificationMode {
    pub const ALL: [NotificationMode; 4] = [
        Self::Off,
        Self::Notifications,
        Self::Sound,
        Self::NotificationsAndSound,
    ];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notifications => "notifications",
            Self::Sound => "sound",
            Self::NotificationsAndSound => "notifications-and-sound",
        }
    }

    /// T3's `NOTIFICATION_MODE_LABELS`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Notifications => "Notifications only",
            Self::Sound => "Sound only",
            Self::NotificationsAndSound => "Notifications with sound",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.wire() == value)
    }

    pub fn has_sound(self) -> bool {
        matches!(self, Self::Sound | Self::NotificationsAndSound)
    }

    pub fn has_desktop(self) -> bool {
        matches!(self, Self::Notifications | Self::NotificationsAndSound)
    }
}

/// T3's per-device `notificationMode` and `inAppNotificationsEnabled` settings (both off until
/// the user turns them on).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NotificationSettings {
    pub mode: NotificationMode,
    /// Show a toast inside the window for a thread other than the open one.
    pub in_app: bool,
}

impl NotificationSettings {
    /// With both off nothing is watched at all.
    pub fn enabled(self) -> bool {
        self.mode != NotificationMode::Off || self.in_app
    }
}

/// Which of T3's two alert sounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    Completion,
    Input,
}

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
    /// The notification title, in T3's words.
    pub fn title(self) -> &'static str {
        match self {
            Self::Completion => "Thread completed",
            Self::Approval => "Approval needed",
            Self::Input => "Input needed",
            Self::Failed => "Thread failed",
            Self::Limited => "Usage limit reached",
            Self::GuestRequest => "Guest request",
        }
    }

    pub fn sound(self) -> Sound {
        match self {
            Self::Completion => Sound::Completion,
            _ => Sound::Input,
        }
    }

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
pub struct Alert {
    pub thread: ThreadId,
    pub reason: Reason,
    /// The thread's title: the notification body.
    pub body: String,
}

/// Where the user is, which decides how an alert is shown.
#[derive(Clone, Copy, Debug)]
pub struct Viewer<'a> {
    pub window_focused: bool,
    pub open_thread: Option<&'a ThreadId>,
}

/// How to show one [`Alert`] (T3's `present`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Presentation {
    pub sound: Option<Sound>,
    /// A toast in the window.
    pub toast: bool,
    /// A system notification.
    pub desktop: bool,
}

/// The sound plays whenever the mode has one. A toast is for a window that is in front but
/// showing another thread; a system notification is for a window that is not in front. A thread
/// the user is looking at, in a window in front, is already seen.
pub fn present(alert: &Alert, settings: NotificationSettings, viewer: Viewer<'_>) -> Presentation {
    let toast =
        settings.in_app && viewer.window_focused && viewer.open_thread != Some(&alert.thread);
    Presentation {
        sound: settings.mode.has_sound().then(|| alert.reason.sound()),
        toast,
        desktop: !toast && settings.mode.has_desktop() && !viewer.window_focused,
    }
}

// ---- observing threads -------------------------------------------------------------------

/// What the gate needs to know of a thread at one moment (T3's `ThreadNotificationObservation`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Observation {
    /// Status and request (or run) while the thread needs the user.
    attention: Option<String>,
    /// What it needs: why the alert says what it says.
    reason: Option<Reason>,
    /// The pending request's id, when it has one.
    request_id: Option<String>,
    /// Idle and its latest run completed.
    settled: bool,
    completed_at: Option<DateTime<Utc>>,
    /// The latest run answers a background-work wake.
    background_wake: bool,
}

/// Why a thread may not alert (T3's gate options).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Silence {
    archived: bool,
    /// The user stopped the run.
    quiet: bool,
    snoozed: bool,
}

impl Silence {
    fn any(self) -> bool {
        self.archived || self.quiet || self.snoozed
    }
}

/// What a thread's own subagents are waiting on (T3's `pendingSubagentRequest`): they have no row
/// of their own, so their parent speaks for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildRequest {
    Approval,
    Input,
}

/// T3's `resolveSidebarThreadStatus` as far as notifications read it, and the run's outcome.
fn observe_shell(
    shell: &ThreadShell,
    child: Option<ChildRequest>,
    now: DateTime<Utc>,
) -> (Observation, Silence) {
    let a = &shell.activity;
    let working = a.run_active
        || matches!(
            shell.session,
            Some(SessionStatus::Starting | SessionStatus::Running)
        );
    let request = a.pending_request.as_ref();
    let own_approval = request.is_some_and(|r| !r.is_question);
    let own_input = request.is_some_and(|r| r.is_question);
    let reason = if own_approval || child == Some(ChildRequest::Approval) {
        Some(Reason::Approval)
    } else if own_input || child == Some(ChildRequest::Input) {
        Some(Reason::Input)
    } else if a.pending_guest_messages > 0 {
        Some(Reason::GuestRequest)
    } else if working {
        None
    } else if shell.session == Some(SessionStatus::Error) {
        Some(if a.usage_limited {
            Reason::Limited
        } else {
            Reason::Failed
        })
    } else {
        None
    };
    // Only the thread's own approval or question has an id (a subagent's is told by kind, a guest
    // or a failure by its run).
    let request_id = match reason {
        Some(Reason::Approval) if own_approval => a.pending_request_id.clone(),
        Some(Reason::Input) if own_input => a.pending_request_id.clone(),
        _ => None,
    };
    let attention = reason.map(|reason| match &request_id {
        Some(id) => format!("{}:{id}", reason.key()),
        None => format!(
            "{}:{}",
            a.latest_run_id.as_deref().unwrap_or_default(),
            reason.key()
        ),
    });
    let completed = reason.is_none() && !working && !a.background_hold && a.latest_run_ok;
    let settled = completed && !a.monitor_holds_wake;
    let observation = Observation {
        attention,
        reason,
        request_id,
        settled,
        completed_at: a.run_completed_at.filter(|_| settled),
        background_wake: a.background_wake,
    };
    let silence = Silence {
        archived: shell.archived || a.archived_at.is_some(),
        quiet: a.stop_requested,
        snoozed: snoozed_for_notification(shell, observation.completed_at, now),
    };
    (observation, silence)
}

/// T3's `isSnoozedForNotification`: a completion that landed during a snooze stays suppressed
/// even when its update is processed after the wake.
fn snoozed_for_notification(
    shell: &ThreadShell,
    completed_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    if shell.is_snoozed(now) {
        return true;
    }
    let Some(completed_at) = completed_at else {
        return false;
    };
    if shell
        .activity
        .snoozed_at
        .is_some_and(|snoozed_at| completed_at < snoozed_at)
    {
        return false;
    }
    shell.is_snoozed(completed_at)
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
#[derive(Default)]
pub(super) struct Watcher {
    seen: HashMap<ThreadId, Seen>,
    /// The newest completion already alerted, or deliberately skipped.
    handled: HashMap<ThreadId, DateTime<Utc>>,
    /// Wake completions waiting out [`WAKE_GRACE`]: the completion's time and when it is due.
    releases: HashMap<ThreadId, (DateTime<Utc>, DateTime<Utc>)>,
    /// Requests seen since the thread last stopped needing the user.
    attended: HashMap<ThreadId, HashSet<String>>,
}

impl Watcher {
    /// Takes the threads as they are now (only the ones that have their own row) and returns
    /// the alerts their changes earn. Threads not passed are forgotten.
    fn observe<'a>(
        &mut self,
        threads: impl IntoIterator<Item = &'a ThreadShell>,
        children: &HashMap<ThreadId, ChildRequest>,
        now: DateTime<Utc>,
    ) -> Vec<Alert> {
        let mut alerts = Vec::new();
        let mut present = HashSet::new();
        for shell in threads {
            present.insert(shell.id.clone());
            let (observation, silence) =
                observe_shell(shell, children.get(&shell.id).copied(), now);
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
    fn poll(&mut self, now: DateTime<Utc>) -> Vec<Alert> {
        let due: Vec<ThreadId> = self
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
    pub(super) fn next_wake(&self) -> Option<DateTime<Utc>> {
        self.releases.values().map(|(_, due)| *due).min()
    }

    /// Forgets everything: the next sighting of every thread is a silent baseline again.
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn skip(&mut self, id: &ThreadId, at: Option<DateTime<Utc>>) {
        if let Some(at) = at
            && self.handled.get(id).is_none_or(|handled| at > *handled)
        {
            self.handled.insert(id.clone(), at);
        }
    }

    /// Whether a request or failure is one the user has not been told of.
    fn attend(&mut self, id: &ThreadId, prior: Option<&Observation>, next: &Observation) -> bool {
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
        id: &ThreadId,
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

// ---- in-app toasts -------------------------------------------------------------------------

/// A toast showing in the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    pub id: u64,
    pub alert: Alert,
}

/// The toasts on screen, oldest first.
#[derive(Default)]
pub(super) struct Toasts {
    next_id: u64,
    items: Vec<Toast>,
}

impl Toasts {
    fn push(&mut self, alert: Alert) {
        self.next_id += 1;
        self.items.push(Toast {
            id: self.next_id,
            alert,
        });
        if self.items.len() > MAX_TOASTS {
            self.items.remove(0);
        }
    }

    fn items(&self) -> &[Toast] {
        &self.items
    }

    fn dismiss(&mut self, id: u64) {
        self.items.retain(|t| t.id != id);
    }

    /// Opening a thread answers its toasts.
    fn close_thread(&mut self, thread: &ThreadId) {
        self.items.retain(|t| &t.alert.thread != thread);
    }

    /// Drops the toasts of threads that no longer exist.
    fn retain_threads(&mut self, keep: impl Fn(&ThreadId) -> bool) {
        self.items.retain(|t| keep(&t.alert.thread));
    }

    fn clear(&mut self) {
        self.items.clear();
    }
}

// ---- the app's notification state ------------------------------------------------------

impl AppState {
    pub fn notification_settings(&self) -> NotificationSettings {
        self.notification_settings
    }

    /// Turning both modes off stops watching and forgets everything, so turning them on again
    /// starts from a silent baseline (as T3's coordinator stops watching environments).
    pub fn set_notification_settings(&mut self, settings: NotificationSettings) {
        self.notification_settings = settings;
        if !settings.enabled() {
            self.watcher.clear();
        }
        if !settings.in_app {
            self.toasts.clear();
        }
    }

    /// The alerts earned by how the threads stand at `now`, including wake completions whose
    /// grace has run out. Call after updates are applied and when [`AppState::next_wake`] says.
    pub fn take_alerts(&mut self, now: DateTime<Utc>) -> Vec<Alert> {
        if !self.notification_settings.enabled() {
            return Vec::new();
        }
        let mut listed: Vec<&ThreadShell> = Vec::new();
        // What the threads without a row of their own wait on, told under their listed ancestor.
        let mut children: HashMap<ThreadId, ChildRequest> = HashMap::new();
        for thread in self.threads.values() {
            if self.is_listed(thread) {
                listed.push(thread);
                continue;
            }
            let Some(request) = &thread.activity.pending_request else {
                continue;
            };
            if thread.archived {
                continue;
            }
            let ancestor = self.listed_ancestor(&thread.id);
            if ancestor == thread.id {
                continue;
            }
            let kind = if request.is_question {
                ChildRequest::Input
            } else {
                ChildRequest::Approval
            };
            // An approval outranks a question, as in T3.
            let entry = children.entry(ancestor).or_insert(kind);
            if kind == ChildRequest::Approval {
                *entry = kind;
            }
        }
        let mut alerts = self.watcher.observe(listed, &children, now);
        alerts.extend(self.watcher.poll(now));
        // A toast for a thread that is gone has nothing to open.
        let threads = &self.threads;
        self.toasts.retain_threads(|id| threads.contains_key(id));
        alerts
    }

    pub fn toasts(&self) -> &[Toast] {
        self.toasts.items()
    }

    pub fn push_toast(&mut self, alert: Alert) {
        self.toasts.push(alert);
    }

    pub fn dismiss_toast(&mut self, id: u64) {
        self.toasts.dismiss(id);
    }

    /// Opening a thread answers its toasts.
    pub fn close_toasts_of(&mut self, thread: &ThreadId) {
        self.toasts.close_thread(thread);
    }
}

#[cfg(test)]
mod tests;
