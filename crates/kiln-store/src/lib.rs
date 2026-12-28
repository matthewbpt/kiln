//! SQLite persistence for the orchestrator: the event log, command receipts, projections and
//! the effect outbox. See [`Store`] for the threading model.
//!
//! The store applies events to projections as upserts by entity id (events carry whole
//! entities) and never decides anything; decisions live in `kiln-domain`.

mod clock;
mod commit;
mod db;
mod error;
mod event;
mod log;
mod outbox;
mod projection;
mod resume;
mod scheduled_tasks;
mod schema;
mod search;
mod shell;
mod telegram;
mod terminal_threads;

pub use clock::{Clock, ManualClock, SystemClock};
pub use commit::{CommandReceipt, Commit, Committed};
pub use db::Store;
pub use error::{Result, StoreError};
pub use event::{AggregateKind, LoggedEvent, NewEvent, ProjectEvent, ProjectEventBody};
pub use outbox::{
    EffectCancel, EffectClaim, EffectLane, EffectRecord, EffectStatus, MAX_ATTEMPTS, NewEffect,
    PROCESS_BOUND_EFFECT_TYPES, REPLAY_SAFE_EFFECT_TYPES, ReconcileReport, RetryOutcome,
    retry_delay,
};
pub use projection::NativeSessionOwner;
pub use resume::{
    PruneReport, SHELL_REPLAY_MAX_BYTES, SHELL_REPLAY_MAX_EVENTS, ShellResume,
    THREAD_REPLAY_MAX_BYTES, THREAD_REPLAY_MAX_EVENTS, ThreadResume,
};
pub use scheduled_tasks::{RunCompletion, SaveScheduledTask, StoredScheduledTask, WebhookWrite};
pub use schema::is_too_new;
pub use search::{
    MESSAGE_CANDIDATE_LIMIT, MESSAGE_HIT_LIMIT, MESSAGE_SCAN_LIMIT, MessageHit, MessageSearch,
    ThreadUse,
};
pub use shell::SHELL_SCHEMA_VERSION;

pub use terminal_threads::{SessionClaim, TerminalThread};

pub use telegram::{
    TelegramAccount, TelegramBot, TelegramButton, TelegramChoice, TelegramConfiguration,
    TelegramMenuAction, TelegramMenuWait, TelegramNewThread, TelegramOffset, TelegramPart,
    TelegramProgress, TelegramPrompt, TelegramQuestionChoice, TelegramQuestionDraft,
    TelegramRevocation, TelegramRoute, TelegramTopic, TelegramTypedAnswer, telegram_message_prefix,
};
