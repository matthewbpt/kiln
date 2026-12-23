//! Desktop notification settings, presentation, and adaptation of app thread state.

use chrono::{DateTime, Utc};
use kiln_domain::alerts::{self, PendingRequest, RequestKind, Target, ThreadState};

use super::AppState;
use super::types::{SessionStatus, ThreadId, ThreadShell};

pub use alerts::Reason;
pub type Alert = alerts::Alert<ThreadId>;
pub(super) type Watcher = alerts::Watcher<ThreadId>;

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

/// The notification title, in T3's words.
pub fn title(reason: Reason) -> &'static str {
    match reason {
        Reason::Completion => "Thread completed",
        Reason::Approval => "Approval needed",
        Reason::Input => "Input needed",
        Reason::Failed => "Thread failed",
        Reason::Limited => "Usage limit reached",
        Reason::GuestRequest => "Guest request",
    }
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
        sound: settings.mode.has_sound().then_some(match alert.reason {
            Reason::Completion => Sound::Completion,
            _ => Sound::Input,
        }),
        toast,
        desktop: !toast && settings.mode.has_desktop() && !viewer.window_focused,
    }
}

fn thread_state(shell: &ThreadShell, target: Target<ThreadId>) -> ThreadState<ThreadId> {
    let a = &shell.activity;
    ThreadState {
        id: shell.id.clone(),
        title: shell.title.clone(),
        archived: shell.archived || (target == Target::Thread && a.archived_at.is_some()),
        target,
        snoozed_at: a.snoozed_at,
        snoozed_until: a.snoozed_until,
        pending_request: a.pending_request.as_ref().map(|request| PendingRequest {
            kind: if request.is_question {
                RequestKind::Input
            } else {
                RequestKind::Approval
            },
            id: a.pending_request_id.clone(),
        }),
        pending_guest_messages: a.pending_guest_messages,
        latest_run_id: a.latest_run_id.clone(),
        working: a.run_active
            || matches!(
                shell.session,
                Some(SessionStatus::Starting | SessionStatus::Running)
            ),
        failed: shell.session == Some(SessionStatus::Error),
        usage_limited: a.usage_limited,
        latest_run_ok: a.latest_run_ok,
        completed_at: a.run_completed_at,
        stop_requested: a.stop_requested,
        background_wake: a.background_wake,
        background_hold: a.background_hold,
        monitor_holds_wake: a.monitor_holds_wake,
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
        let threads: Vec<_> = self
            .threads
            .values()
            .filter_map(|thread| {
                let target = if self.is_listed(thread) {
                    Target::Thread
                } else {
                    thread.activity.pending_request.as_ref()?;
                    let ancestor = self.listed_ancestor(&thread.id);
                    if ancestor == thread.id {
                        return None;
                    }
                    Target::Parent(ancestor)
                };
                Some(thread_state(thread, target))
            })
            .collect();
        let mut alerts = self.watcher.observe(&threads, now);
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
