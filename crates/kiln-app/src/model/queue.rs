//! Sending while the agent works, as T3's composer does it: a message sent mid-run is either
//! *queued* (a run of its own that starts when the current one ends) or *steers* the run that is
//! going (`resolveComposerDispatchMode`, `deriveThreadQueueWorkflowState`).
//!
//! Which one Enter does is the *Follow-up behavior* setting (T3's `followUpBehavior`, steer by
//! default); ⌘/Ctrl-Enter does the other. A provider that cannot take steering input only queues.
//! Queued messages are listed above the composer, where each can be edited (`queued-run.edit`),
//! removed (`queued-run.cancel`), or sent now: steered into the active run
//! (`queued-message.promote-to-steer`), or started at once when nothing is running
//! (`queued-run.start`).

use super::attachments::MessageAttachment;
use super::composer_context::DraftQuotes;
use super::types::{HandoffEndpoint, ItemId};

/// What Enter does while the agent is running (the *Follow-up behavior* setting).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FollowUp {
    /// Inject the message into the run that is going.
    #[default]
    Steer,
    /// Line the message up as the next run.
    Queue,
}

impl FollowUp {
    pub const ALL: [FollowUp; 2] = [Self::Steer, Self::Queue];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::Queue => "queue",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Steer => "Steer",
            Self::Queue => "Queue",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.wire() == value)
    }
}

/// How a message is handed to the server (`ComposerDispatchMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendMode {
    /// Nothing is running: the server starts a run (`deliveryIntent: "auto"`).
    Start,
    /// A run of its own after the current one (`dispatchMode: queue_after_active`).
    Queue,
    /// Into the current run (`deliveryIntent: "steer"`).
    Steer,
}

/// `resolveComposerDispatchMode`: `alternate` is ⌘/Ctrl held (or the other send button).
pub fn resolve_send_mode(
    running: bool,
    follow_up: FollowUp,
    alternate: bool,
    can_steer: bool,
) -> SendMode {
    if !running {
        return SendMode::Start;
    }
    if !can_steer {
        return SendMode::Queue;
    }
    match (follow_up, alternate) {
        (FollowUp::Steer, false) | (FollowUp::Queue, true) => SendMode::Steer,
        (FollowUp::Queue, false) | (FollowUp::Steer, true) => SendMode::Queue,
    }
}

/// One message waiting for its turn.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedMessage {
    /// The queued run: what edit, cancel, steer and start name.
    pub run_id: String,
    pub message_id: ItemId,
    pub text: String,
    pub attachments: Vec<MessageAttachment>,
    /// The message's `context` as sent, kept whole so an edit leaves the records it does not
    /// touch alone.
    pub context: Option<serde_json::Value>,
}

/// A thread's queue, as its projection says.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadQueue {
    /// In the order they will run.
    pub messages: Vec<QueuedMessage>,
    /// A failure or a stop is holding the queue back: nothing starts until a person sends one
    /// now (or resumes it).
    pub held: bool,
    /// The provider takes steering input (or can restart the turn with it).
    pub can_steer: bool,
    /// A queued message can be steered into the active run right now.
    pub can_promote: bool,
    /// Nothing is running, so a queued message can be started at once.
    pub can_send_now: bool,
    /// What the last started run used, once the conversation shows anything: a message to a
    /// provider other than this one hands the conversation over.
    pub last_ran: Option<HandoffEndpoint>,
}

impl Default for ThreadQueue {
    /// Nothing queued; steering is assumed possible until the provider says otherwise.
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            held: false,
            can_steer: true,
            can_promote: false,
            can_send_now: false,
            last_ran: None,
        }
    }
}

impl ThreadQueue {
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn message(&self, run_id: &str) -> Option<&QueuedMessage> {
        self.messages.iter().find(|m| m.run_id == run_id)
    }
}

/// A queued message being edited in the composer: Enter saves it, Escape puts the draft back.
#[derive(Clone, Debug, PartialEq)]
pub struct EditingQueued {
    pub run_id: String,
    /// What the message said when editing began.
    pub original: String,
    /// The draft that was in the composer, restored when editing ends.
    pub stashed: String,
    /// What that draft quotes.
    pub(super) stashed_quotes: DraftQuotes,
    /// The `context` the message had when editing began.
    pub original_context: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_thread_just_sends() {
        for follow_up in FollowUp::ALL {
            for alternate in [false, true] {
                assert_eq!(
                    resolve_send_mode(false, follow_up, alternate, true),
                    SendMode::Start
                );
            }
        }
    }

    #[test]
    fn enter_follows_the_setting_and_the_modifier_does_the_other() {
        use SendMode::*;
        assert_eq!(resolve_send_mode(true, FollowUp::Steer, false, true), Steer);
        assert_eq!(resolve_send_mode(true, FollowUp::Steer, true, true), Queue);
        assert_eq!(resolve_send_mode(true, FollowUp::Queue, false, true), Queue);
        assert_eq!(resolve_send_mode(true, FollowUp::Queue, true, true), Steer);
    }

    #[test]
    fn a_provider_that_cannot_steer_only_queues() {
        for follow_up in FollowUp::ALL {
            for alternate in [false, true] {
                assert_eq!(
                    resolve_send_mode(true, follow_up, alternate, false),
                    SendMode::Queue
                );
            }
        }
    }

    #[test]
    fn the_setting_round_trips_and_defaults_to_steer() {
        assert_eq!(FollowUp::default(), FollowUp::Steer);
        for f in FollowUp::ALL {
            assert_eq!(FollowUp::parse(f.wire()), Some(f));
        }
        assert_eq!(FollowUp::parse("later"), None);
    }
}
