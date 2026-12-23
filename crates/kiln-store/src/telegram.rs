//! What the Telegram bot keeps: its configuration and update checkpoints, the route each
//! message took, its topics, what has been sent and how far, open buttons and prompts, and
//! what `/new` and a question in several parts are waiting for.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Result, Store};
use kiln_protocol::{
    ids::{ProjectId, RunId, RuntimeRequestId, ThreadId},
    orchestration::ApprovalDecision,
    telegram::Mode,
};

pub(crate) const MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS telegram_connection (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        configuration TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS telegram_offsets (
        bot_id INTEGER PRIMARY KEY,
        update_id INTEGER NOT NULL,
        handled_at INTEGER NOT NULL
    );
";

pub(crate) const ALERTS_MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS telegram_topics (
        bot_id INTEGER NOT NULL,
        chat_id INTEGER NOT NULL,
        thread_id TEXT NOT NULL,
        topic_id INTEGER NOT NULL,
        name TEXT NOT NULL,
        PRIMARY KEY (bot_id, chat_id, thread_id)
    );
    CREATE TABLE IF NOT EXISTS telegram_sent (
        bot_id INTEGER NOT NULL,
        chat_id INTEGER NOT NULL,
        alert_key TEXT NOT NULL,
        message_id INTEGER NOT NULL,
        PRIMARY KEY (bot_id, chat_id, alert_key)
    );
";

pub(crate) const BUTTONS_MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS telegram_buttons (
        id TEXT PRIMARY KEY,
        bot_id INTEGER NOT NULL,
        chat_id INTEGER NOT NULL,
        thread_id TEXT NOT NULL,
        request_id TEXT NOT NULL,
        choice TEXT NOT NULL,
        approval INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS telegram_prompts (
        bot_id INTEGER NOT NULL,
        chat_id INTEGER NOT NULL,
        thread_id TEXT NOT NULL,
        request_id TEXT NOT NULL,
        message_id INTEGER NOT NULL,
        text TEXT NOT NULL,
        html TEXT,
        PRIMARY KEY (bot_id, chat_id, thread_id, request_id)
    );
";

pub(crate) const MENU_BUTTONS_MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS telegram_menu_buttons (
        id TEXT PRIMARY KEY,
        action TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
";

pub(crate) const NEW_THREAD_MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS telegram_new_thread (
        bot_id INTEGER NOT NULL,
        chat_id INTEGER NOT NULL,
        state TEXT NOT NULL,
        PRIMARY KEY (bot_id, chat_id)
    );
";

/// Per-part delivery and update routes. The rows it drops were written in shapes that are no
/// longer read, and all of them are short-lived.
pub(crate) const DELIVERY_MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS telegram_progress (
        bot_id INTEGER NOT NULL,
        chat_id INTEGER NOT NULL,
        alert_key TEXT NOT NULL,
        parts_sent INTEGER NOT NULL,
        content TEXT NOT NULL,
        PRIMARY KEY (bot_id, chat_id, alert_key)
    );
    CREATE TABLE IF NOT EXISTS telegram_routes (
        bot_id INTEGER NOT NULL,
        command_id TEXT NOT NULL,
        route TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        PRIMARY KEY (bot_id, command_id)
    );
    DELETE FROM telegram_menu_buttons;
    DELETE FROM telegram_new_thread;
    DROP TABLE IF EXISTS telegram_question_drafts;
    CREATE TABLE IF NOT EXISTS telegram_question_state (
        bot_id INTEGER NOT NULL,
        chat_id INTEGER NOT NULL,
        thread_id TEXT NOT NULL,
        request_id TEXT NOT NULL,
        draft TEXT NOT NULL,
        PRIMARY KEY (bot_id, chat_id, thread_id, request_id)
    );
    -- Their drafts are gone, so questions still waiting are presented again.
    DELETE FROM telegram_sent WHERE EXISTS (
        SELECT 1 FROM projection_runtime_requests AS request
        WHERE request.status = 'pending'
          AND json_extract(request.payload_json, '$.kind') = 'user_input'
          AND (telegram_sent.alert_key = 'request:' || request.thread_id || ':' || request.id
               OR instr(telegram_sent.alert_key,
                        'question:' || request.thread_id || ':' || request.id || ':') = 1)
    );
";

const DELIVERY_TITLE_MIGRATION: &str = "ALTER TABLE telegram_progress ADD COLUMN title TEXT;";

pub(crate) fn migrate_delivery_title(conn: &Connection) -> Result<()> {
    let has_title = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('telegram_progress') WHERE name = 'title')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_title {
        conn.execute_batch(DELIVERY_TITLE_MIGRATION)?;
    }
    Ok(())
}

/// Routes older than this are forgotten: Telegram keeps an unconfirmed update for a day.
const ROUTE_LIFETIME_SECS: i64 = 7 * 24 * 60 * 60;

/// Prefix of message IDs that identify a run whose final answer is owed to this chat.
pub fn telegram_message_prefix(bot_id: i64, chat_id: i64) -> String {
    format!("message:telegram:{bot_id}:{chat_id}:")
}

/// What a message from the paired chat was taken to be. It is recorded before, or together
/// with, what it does, so that the same update delivered again does the same or nothing.
#[derive(Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TelegramRoute {
    /// This update lost its authority before it could finish.
    Revoked,
    /// A menu update already recorded its effects.
    Menu,
    /// Nothing to do but say this, or nothing.
    Say { text: Option<String> },
    /// The message's text goes to this thread.
    Send { thread_id: ThreadId },
    /// It was the last answer of a set of questions.
    Answer {
        thread_id: ThreadId,
        request_id: RuntimeRequestId,
        answers: serde_json::Map<String, serde_json::Value>,
        /// The last typed value comes from the update itself, after its route is loaded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        typed: Option<TelegramTypedAnswer>,
    },
    /// It is the prompt of a new thread. Recording this ends the wait for one.
    NewThread { project_id: ProjectId },
    /// `/stop` of this run.
    Stop { thread_id: ThreadId, run_id: RunId },
}

/// The checkpoint of a multipart alert, including the title that determined its split.
pub struct TelegramProgress {
    pub sent: usize,
    pub content: String,
    /// Absent for checkpoints written before the title was stored.
    pub title: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramTypedAnswer {
    pub question_id: String,
    pub trim: bool,
}

/// One part of an alert that Telegram has accepted.
pub struct TelegramPart<'a> {
    pub key: &'a str,
    /// How many of the alert's parts have now been sent.
    pub sent: usize,
    /// Names what was composed, so that progress is only resumed on the same content.
    pub content: &'a str,
    pub title: &'a str,
    pub message_id: i64,
    /// Whether that was all of it.
    pub complete: bool,
    /// The message as one to rewrite once its request closes, and the thread it asks in.
    pub prompt: Option<(&'a ThreadId, TelegramPrompt)>,
    /// The step of a question that is now wholly shown.
    pub shown: Option<(&'a ThreadId, &'a RuntimeRequestId, usize)>,
}

/// What tapping a button of one of the bot's own menus does. These are about no request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TelegramMenuAction {
    /// Shows another page of the projects `/new` offers.
    #[serde(rename_all = "camelCase")]
    NewPage {
        launch: String,
        page: usize,
    },
    /// Waits for the prompt of a new thread in this project.
    #[serde(rename_all = "camelCase")]
    NewProject {
        launch: String,
        project_id: ProjectId,
    },
    /// Gives up on `/new`.
    #[serde(rename_all = "camelCase")]
    NewCancel {
        launch: String,
    },
    #[serde(rename_all = "camelCase")]
    OpenThread {
        thread_id: ThreadId,
    },
    ThreadPage {
        page: usize,
    },
    #[serde(rename_all = "camelCase")]
    SnoozeThread {
        thread_id: ThreadId,
        minutes: i64,
    },
}

/// A `/new` in progress: its list of projects and then the wait for the prompt.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramNewThread {
    /// Names this `/new`, so that only its own buttons act on it.
    pub launch: String,
    /// The project picked, once one is: its prompt is then waited for.
    pub project_id: Option<ProjectId>,
    pub picked_at: i64,
    /// The topic the project was picked in.
    pub topic: Option<i64>,
}

pub(crate) const QUESTIONS_MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS telegram_question_drafts (
        bot_id INTEGER NOT NULL,
        chat_id INTEGER NOT NULL,
        thread_id TEXT NOT NULL,
        request_id TEXT NOT NULL,
        topic_thread_id TEXT NOT NULL,
        draft TEXT,
        last_input TEXT,
        PRIMARY KEY (bot_id, chat_id, thread_id, request_id)
    );
    CREATE INDEX IF NOT EXISTS telegram_question_drafts_topic
        ON telegram_question_drafts (bot_id, chat_id, topic_thread_id);
";

/// A question shown in a topic, which may belong to a child of the listed thread.
#[derive(Clone, Serialize, Deserialize)]
pub struct TelegramQuestionDraft {
    pub thread_id: ThreadId,
    pub request_id: RuntimeRequestId,
    pub topic_thread_id: ThreadId,
    pub step: usize,
    /// The last step whose question has wholly reached the chat.
    #[serde(default)]
    pub shown: Option<usize>,
    pub answers: serde_json::Map<String, serde_json::Value>,
    pub selected: Vec<usize>,
}

pub enum TelegramMenuWait<'a> {
    Keep,
    Replace(Option<&'a TelegramNewThread>),
}

/// What tapping a button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TelegramChoice {
    Decision(ApprovalDecision),
    Question {
        step: usize,
        action: TelegramQuestionChoice,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TelegramQuestionChoice {
    Option(usize),
    Confirm,
    Clear,
    Skip,
}

/// What a button stands for: a choice about one request of one thread.
#[derive(Clone)]
pub struct TelegramButton {
    pub thread_id: ThreadId,
    pub request_id: RuntimeRequestId,
    pub choice: TelegramChoice,
}

/// A sent message that carries a request's buttons and has not been closed. `text` and `html`
/// are what it says, so that it can be rewritten without them.
#[derive(Clone)]
pub struct TelegramPrompt {
    pub request_id: RuntimeRequestId,
    pub message_id: i64,
    pub text: String,
    pub html: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TelegramConfiguration {
    pub bot: Option<TelegramBot>,
    pub mode: Mode,
    pub paired: Option<TelegramAccount>,
    /// Stored as the exception, so that configuration saved before it existed has them on.
    #[serde(default)]
    pub completions_muted: bool,
    #[serde(default)]
    pub remote_approvals: bool,
}

pub enum TelegramRevocation {
    None,
    Approvals,
    Chat,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TelegramBot {
    pub secret_name: String,
    pub id: i64,
    pub name: String,
    pub username: String,
    pub topics_enabled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramAccount {
    pub user_id: i64,
    pub chat_id: i64,
}

/// The forum topic a thread has in one bot's chat, and the name it was last given.
#[derive(Clone)]
pub struct TelegramTopic {
    pub topic_id: i64,
    pub name: String,
}

#[derive(Clone, Copy)]
pub struct TelegramOffset {
    pub update_id: i64,
    pub handled_at: i64,
}

impl Store {
    pub fn telegram_configuration(&self) -> Result<TelegramConfiguration> {
        self.read(|conn| {
            let config = conn
                .query_row(
                    "SELECT configuration FROM telegram_connection WHERE singleton = 1",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            match config {
                Some(config) => Ok(serde_json::from_str(&config)?),
                None => Ok(TelegramConfiguration::default()),
            }
        })
    }

    pub fn telegram_offset(&self, bot_id: i64) -> Result<Option<TelegramOffset>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT update_id, handled_at FROM telegram_offsets WHERE bot_id = ?1",
                    [bot_id],
                    |row| {
                        Ok(TelegramOffset {
                            update_id: row.get(0)?,
                            handled_at: row.get(1)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Checkpoint an update in the same transaction as any change to the pairing.
    pub fn save_telegram(
        &self,
        config: Option<&TelegramConfiguration>,
        offset: Option<(i64, TelegramOffset)>,
    ) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            if let Some(config) = config {
                save_configuration(&tx, config)?;
            }
            if let Some((bot_id, offset)) = offset {
                tx.execute(
                    "INSERT INTO telegram_offsets (bot_id, update_id, handled_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(bot_id) DO UPDATE SET update_id = excluded.update_id,
                        handled_at = excluded.handled_at",
                    params![bot_id, offset.update_id, offset.handled_at],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn telegram_topic(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread_id: &ThreadId,
    ) -> Result<Option<TelegramTopic>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT topic_id, name FROM telegram_topics
                     WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3",
                    params![bot_id, chat_id, thread_id.as_str()],
                    |row| {
                        Ok(TelegramTopic {
                            topic_id: row.get(0)?,
                            name: row.get(1)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// The thread a topic belongs to.
    pub fn telegram_topic_thread(
        &self,
        bot_id: i64,
        chat_id: i64,
        topic_id: i64,
    ) -> Result<Option<ThreadId>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT thread_id FROM telegram_topics
                     WHERE bot_id = ?1 AND chat_id = ?2 AND topic_id = ?3",
                    params![bot_id, chat_id, topic_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .map(ThreadId::new))
        })
    }

    pub fn save_telegram_topic(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread_id: &ThreadId,
        topic: &TelegramTopic,
    ) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO telegram_topics
                    (bot_id, chat_id, thread_id, topic_id, name)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    bot_id,
                    chat_id,
                    thread_id.as_str(),
                    topic.topic_id,
                    topic.name
                ],
            )?;
            Ok(())
        })
    }

    /// Forgets a deleted topic only if another sender has not already replaced it.
    pub fn forget_telegram_topic(&self, bot_id: i64, chat_id: i64, topic_id: i64) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "DELETE FROM telegram_topics WHERE bot_id = ?1 AND chat_id = ?2 AND topic_id = ?3",
                params![bot_id, chat_id, topic_id],
            )?;
            Ok(())
        })
    }

    /// Whether the alert named `key` has reached this chat.
    pub fn telegram_alert_sent(&self, bot_id: i64, chat_id: i64, key: &str) -> Result<bool> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM telegram_sent
                     WHERE bot_id = ?1 AND chat_id = ?2 AND alert_key = ?3",
                    params![bot_id, chat_id, key],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        })
    }

    pub fn telegram_answer_suppressed(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread: &ThreadId,
        run: &RunId,
    ) -> Result<bool> {
        self.telegram_alert_sent(bot_id, chat_id, &format!("revoked-answer:{thread}:{run}"))
    }

    /// Records an alert as done with, so that it is not sent (again). `message_id` is the last
    /// message that carried it, or 0 if it was dropped.
    pub fn save_telegram_alert(
        &self,
        bot_id: i64,
        chat_id: i64,
        key: &str,
        message_id: i64,
    ) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            complete_alert(&tx, bot_id, chat_id, key, message_id)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn telegram_alert_progress(
        &self,
        bot_id: i64,
        chat_id: i64,
        key: &str,
    ) -> Result<Option<TelegramProgress>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT parts_sent, content, title FROM telegram_progress
                     WHERE bot_id = ?1 AND chat_id = ?2 AND alert_key = ?3",
                    params![bot_id, chat_id, key],
                    |row| {
                        Ok(TelegramProgress {
                            sent: row.get::<_, i64>(0)? as usize,
                            content: row.get(1)?,
                            title: row.get(2)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Records a part as soon as Telegram has accepted it, with all that follows from it.
    pub fn save_telegram_part(
        &self,
        bot_id: i64,
        chat_id: i64,
        part: &TelegramPart<'_>,
    ) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            if part.complete {
                complete_alert(&tx, bot_id, chat_id, part.key, part.message_id)?;
            } else {
                tx.execute(
                    "INSERT OR REPLACE INTO telegram_progress
                        (bot_id, chat_id, alert_key, parts_sent, content, title)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        bot_id,
                        chat_id,
                        part.key,
                        part.sent as i64,
                        part.content,
                        part.title
                    ],
                )?;
            }
            if let Some((thread_id, prompt)) = &part.prompt {
                tx.execute(
                    "INSERT OR REPLACE INTO telegram_prompts
                        (bot_id, chat_id, thread_id, request_id, message_id, text, html)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        bot_id,
                        chat_id,
                        thread_id.as_str(),
                        prompt.request_id.as_str(),
                        prompt.message_id,
                        prompt.text,
                        prompt.html
                    ],
                )?;
            }
            if let Some((thread_id, request_id, step)) = part.shown
                && let Some(mut draft) = draft(&tx, bot_id, chat_id, thread_id, request_id)?
                && draft.step == step
            {
                draft.shown = Some(step);
                update_draft(&tx, bot_id, chat_id, &draft)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Makes every question still waiting one that has not been told, so that it is presented
    /// afresh to a chat that has just become able to answer it.
    pub fn forget_pending_telegram_questions(&self) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            for table in ["telegram_sent", "telegram_progress"] {
                tx.execute(
                    &format!(
                        "DELETE FROM {table} WHERE EXISTS (
                             SELECT 1 FROM projection_runtime_requests AS request
                             WHERE request.status = 'pending'
                               AND json_extract(request.payload_json, '$.kind') = 'user_input'
                               AND ({table}.alert_key =
                                        'request:' || request.thread_id || ':' || request.id
                                    OR instr({table}.alert_key,
                                        'question:' || request.thread_id || ':' || request.id
                                            || ':') = 1))"
                    ),
                    [],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// What the message named `command_id` was taken to be, if that has been decided.
    pub fn telegram_route(&self, bot_id: i64, command_id: &str) -> Result<Option<TelegramRoute>> {
        self.read(|conn| {
            let route = conn
                .query_row(
                    "SELECT route FROM telegram_routes WHERE bot_id = ?1 AND command_id = ?2",
                    params![bot_id, command_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            Ok(route
                .map(|route| serde_json::from_str(&route))
                .transpose()?)
        })
    }

    pub fn save_telegram_route(
        &self,
        bot_id: i64,
        chat_id: i64,
        command_id: &str,
        route: &TelegramRoute,
        now: i64,
    ) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            save_route(&tx, bot_id, command_id, route, now)?;
            if matches!(route, TelegramRoute::NewThread { .. }) {
                tx.execute(
                    "DELETE FROM telegram_new_thread WHERE bot_id = ?1 AND chat_id = ?2",
                    params![bot_id, chat_id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Records buttons as `(id, button)` before they are sent.
    pub fn save_telegram_buttons(
        &self,
        bot_id: i64,
        chat_id: i64,
        buttons: &[(String, TelegramButton)],
    ) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            for (id, button) in buttons {
                tx.execute(
                    "INSERT INTO telegram_buttons
                        (id, bot_id, chat_id, thread_id, request_id, choice, approval)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        id,
                        bot_id,
                        chat_id,
                        button.thread_id.as_str(),
                        button.request_id.as_str(),
                        serde_json::to_string(&button.choice)?,
                        matches!(button.choice, TelegramChoice::Decision(_)),
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn telegram_button(
        &self,
        bot_id: i64,
        chat_id: i64,
        id: &str,
    ) -> Result<Option<TelegramButton>> {
        self.read(|conn| {
            let found = conn
                .query_row(
                    "SELECT thread_id, request_id, choice FROM telegram_buttons
                     WHERE id = ?1 AND bot_id = ?2 AND chat_id = ?3",
                    params![id, bot_id, chat_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((thread, request, choice)) = found else {
                return Ok(None);
            };
            Ok(Some(TelegramButton {
                thread_id: ThreadId::new(thread),
                request_id: RuntimeRequestId::new(request),
                choice: serde_json::from_str(&choice)?,
            }))
        })
    }

    /// Persists a settings change and everything it revokes in the same transaction.
    pub fn save_telegram_settings(
        &self,
        config: &TelegramConfiguration,
        revoke: TelegramRevocation,
    ) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            if !matches!(revoke, TelegramRevocation::None) {
                tx.execute(
                    "DELETE FROM telegram_buttons WHERE approval OR ?1",
                    [matches!(revoke, TelegramRevocation::Chat)],
                )?;
            }
            if matches!(revoke, TelegramRevocation::Chat) {
                suppress_completed_answers(&tx)?;
                tx.execute("DELETE FROM telegram_menu_buttons", [])?;
                tx.execute("DELETE FROM telegram_new_thread", [])?;
                tx.execute("DELETE FROM telegram_question_state", [])?;
                // Completed commands already have receipts. Keep a tombstone for all
                // actionable routes so a replay cannot classify one again.
                tx.execute(
                    "UPDATE telegram_routes SET route = ?1
                     WHERE json_extract(route, '$.type') IN ('send', 'answer', 'newThread', 'stop')",
                    [serde_json::to_string(&TelegramRoute::Revoked)?],
                )?;
            }
            save_configuration(&tx, config)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Records a menu update, its new buttons, and any change to the launch it represents.
    pub fn save_telegram_menu(
        &self,
        (bot_id, chat_id): (i64, i64),
        command_id: &str,
        created_at: i64,
        buttons: &[(String, TelegramMenuAction)],
        waiting: TelegramMenuWait<'_>,
    ) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            for (id, action) in buttons {
                tx.execute(
                    "INSERT INTO telegram_menu_buttons (id, action, created_at)
                     VALUES (?1, ?2, ?3)",
                    params![id, serde_json::to_string(action)?, created_at],
                )?;
            }
            if let TelegramMenuWait::Replace(state) = waiting {
                save_waiting(&tx, bot_id, chat_id, state)?;
            }
            save_route(&tx, bot_id, command_id, &TelegramRoute::Menu, created_at)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Starts a question's draft, unless it has one.
    pub fn open_telegram_question(
        &self,
        bot_id: i64,
        chat_id: i64,
        question: &TelegramQuestionDraft,
    ) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO telegram_question_state
                    (bot_id, chat_id, thread_id, request_id, draft)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    bot_id,
                    chat_id,
                    question.thread_id.as_str(),
                    question.request_id.as_str(),
                    serde_json::to_string(question)?
                ],
            )?;
            Ok(())
        })
    }

    pub fn telegram_question_draft(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread_id: &ThreadId,
        request_id: &RuntimeRequestId,
    ) -> Result<Option<TelegramQuestionDraft>> {
        self.read(|conn| draft(conn, bot_id, chat_id, thread_id, request_id))
    }

    /// Saves an answer, and with it the route of the message that gave it. `false`: the
    /// question has no draft any more, and nothing was saved.
    pub fn save_telegram_question_draft(
        &self,
        bot_id: i64,
        chat_id: i64,
        question: &TelegramQuestionDraft,
        (command_id, route, now): (&str, &TelegramRoute, i64),
    ) -> Result<bool> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            if !update_draft(&tx, bot_id, chat_id, question)? {
                return Ok(false);
            }
            save_route(&tx, bot_id, command_id, route, now)?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Drops the saved answers of a thread's questions that are no longer waiting.
    pub fn close_settled_telegram_question_drafts(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread_id: &ThreadId,
    ) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "DELETE FROM telegram_question_state
                 WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3
                   AND NOT EXISTS (
                       SELECT 1 FROM projection_runtime_requests AS request
                       WHERE request.thread_id = ?3 AND request.id = telegram_question_state.request_id
                         AND request.status = 'pending'
                   )",
                params![bot_id, chat_id, thread_id.as_str()],
            )?;
            Ok(())
        })
    }

    /// A menu button's action and when it was offered.
    pub fn telegram_menu_button(&self, id: &str) -> Result<Option<(TelegramMenuAction, i64)>> {
        self.read(|conn| {
            let found = conn
                .query_row(
                    "SELECT action, created_at FROM telegram_menu_buttons WHERE id = ?1",
                    [id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()?;
            let Some((action, created_at)) = found else {
                return Ok(None);
            };
            Ok(Some((serde_json::from_str(&action)?, created_at)))
        })
    }

    pub fn telegram_new_thread(
        &self,
        bot_id: i64,
        chat_id: i64,
    ) -> Result<Option<TelegramNewThread>> {
        self.read(|conn| {
            let state = conn
                .query_row(
                    "SELECT state FROM telegram_new_thread WHERE bot_id = ?1 AND chat_id = ?2",
                    params![bot_id, chat_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            Ok(state.map(|s| serde_json::from_str(&s)).transpose()?)
        })
    }

    /// Records what a chat's `/new` is waiting for, or forgets it with `None`.
    pub fn save_telegram_new_thread(
        &self,
        bot_id: i64,
        chat_id: i64,
        state: Option<&TelegramNewThread>,
    ) -> Result<()> {
        self.write(|conn| save_waiting(conn, bot_id, chat_id, state))
    }

    /// The thread's messages that still show buttons.
    pub fn telegram_prompts(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread_id: &ThreadId,
    ) -> Result<Vec<TelegramPrompt>> {
        self.read(|conn| {
            let mut statement = conn.prepare(
                "SELECT request_id, message_id, text, html FROM telegram_prompts
                 WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3",
            )?;
            let prompts = statement
                .query_map(params![bot_id, chat_id, thread_id.as_str()], |row| {
                    Ok(TelegramPrompt {
                        request_id: RuntimeRequestId::new(row.get::<_, String>(0)?),
                        message_id: row.get(1)?,
                        text: row.get(2)?,
                        html: row.get(3)?,
                    })
                })?
                .collect::<std::result::Result<_, _>>()?;
            Ok(prompts)
        })
    }

    /// Forgets a message whose buttons are gone.
    pub fn close_telegram_prompt(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread_id: &ThreadId,
        request_id: &RuntimeRequestId,
    ) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "DELETE FROM telegram_prompts
                 WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3 AND request_id = ?4",
                params![bot_id, chat_id, thread_id.as_str(), request_id.as_str()],
            )?;
            Ok(())
        })
    }
}

fn complete_alert(
    conn: &Connection,
    bot_id: i64,
    chat_id: i64,
    key: &str,
    message_id: i64,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO telegram_sent (bot_id, chat_id, alert_key, message_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![bot_id, chat_id, key, message_id],
    )?;
    conn.execute(
        "DELETE FROM telegram_progress WHERE bot_id = ?1 AND chat_id = ?2 AND alert_key = ?3",
        params![bot_id, chat_id, key],
    )?;
    Ok(())
}

fn draft(
    conn: &Connection,
    bot_id: i64,
    chat_id: i64,
    thread_id: &ThreadId,
    request_id: &RuntimeRequestId,
) -> Result<Option<TelegramQuestionDraft>> {
    let found = conn
        .query_row(
            "SELECT draft FROM telegram_question_state
             WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3 AND request_id = ?4",
            params![bot_id, chat_id, thread_id.as_str(), request_id.as_str()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(found
        .map(|draft| serde_json::from_str(&draft))
        .transpose()?)
}

fn update_draft(
    conn: &Connection,
    bot_id: i64,
    chat_id: i64,
    question: &TelegramQuestionDraft,
) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE telegram_question_state SET draft = ?5
         WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3 AND request_id = ?4",
        params![
            bot_id,
            chat_id,
            question.thread_id.as_str(),
            question.request_id.as_str(),
            serde_json::to_string(question)?
        ],
    )?;
    Ok(changed != 0)
}

fn save_waiting(
    conn: &Connection,
    bot_id: i64,
    chat_id: i64,
    state: Option<&TelegramNewThread>,
) -> Result<()> {
    match state {
        Some(state) => conn.execute(
            "INSERT OR REPLACE INTO telegram_new_thread (bot_id, chat_id, state)
                     VALUES (?1, ?2, ?3)",
            params![bot_id, chat_id, serde_json::to_string(state)?],
        )?,
        None => conn.execute(
            "DELETE FROM telegram_new_thread WHERE bot_id = ?1 AND chat_id = ?2",
            params![bot_id, chat_id],
        )?,
    };
    Ok(())
}

/// Leave the title-only completion available while preventing startup from rebuilding an
/// answer for a run that had already finished when the chat lost full content.
fn suppress_completed_answers(conn: &Connection) -> Result<()> {
    let previous: Option<String> = conn
        .query_row(
            "SELECT configuration FROM telegram_connection WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(previous) = previous else {
        return Ok(());
    };
    let config: TelegramConfiguration = serde_json::from_str(&previous)?;
    let (Some(bot), Some(paired), Mode::FullContent) = (config.bot, config.paired, config.mode)
    else {
        return Ok(());
    };
    conn.execute(
        "INSERT OR IGNORE INTO telegram_sent (bot_id, chat_id, alert_key, message_id)
         SELECT ?1, ?2, 'revoked-answer:' || run.thread_id || ':' || run.id, 0
         FROM projection_runs AS run
         WHERE run.status = 'completed' AND EXISTS (
             SELECT 1 FROM projection_messages AS message
             WHERE message.thread_id = run.thread_id AND message.run_id = run.id
               AND instr(message.id, ?3) = 1
         )",
        params![
            bot.id,
            paired.chat_id,
            telegram_message_prefix(bot.id, paired.chat_id)
        ],
    )?;
    Ok(())
}

fn save_configuration(conn: &Connection, config: &TelegramConfiguration) -> Result<()> {
    conn.execute(
        "INSERT INTO telegram_connection (singleton, configuration) VALUES (1, ?1)
         ON CONFLICT(singleton) DO UPDATE SET configuration = excluded.configuration",
        [serde_json::to_string(config)?],
    )?;
    Ok(())
}

fn save_route(
    conn: &Connection,
    bot_id: i64,
    command_id: &str,
    route: &TelegramRoute,
    now: i64,
) -> Result<()> {
    conn.execute(
        "DELETE FROM telegram_routes WHERE created_at < ?1",
        [now.saturating_sub(ROUTE_LIFETIME_SECS)],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO telegram_routes (bot_id, command_id, route, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![bot_id, command_id, serde_json::to_string(route)?, now],
    )?;
    Ok(())
}
