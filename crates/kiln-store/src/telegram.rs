//! Telegram connection state and per-bot update checkpoints.

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Result, Store};
use kiln_protocol::{
    ids::{ProjectId, RuntimeRequestId, ThreadId},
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

/// What tapping a button of one of the bot's own menus does. These are about no request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TelegramMenuAction {
    /// Shows another page of the projects `/new` offers.
    NewPage {
        page: usize,
    },
    /// Waits for the prompt of a new thread in this project.
    #[serde(rename_all = "camelCase")]
    NewProject {
        project_id: ProjectId,
    },
    /// Gives up on `/new`.
    NewCancel,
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

/// A project picked with `/new`, waiting for its prompt.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramNewThread {
    pub project_id: ProjectId,
    pub picked_at: i64,
    /// The topic the project was picked in.
    pub topic: Option<i64>,
    /// The launch the prompt was given to. Only a replay of that message may repeat it.
    pub command_id: Option<String>,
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
    /// Retained through settlement so replay of the finishing text cannot start a turn.
    pub last_input: Option<(String, usize)>,
    pub step: usize,
    pub answers: serde_json::Map<String, serde_json::Value>,
    pub selected: Vec<usize>,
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
                tx.execute(
                    "INSERT INTO telegram_connection (singleton, configuration) VALUES (1, ?1)
                     ON CONFLICT(singleton) DO UPDATE SET configuration = excluded.configuration",
                    [serde_json::to_string(config)?],
                )?;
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

    /// Records a thread's topic, or forgets it with `None`.
    pub fn save_telegram_topic(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread_id: &ThreadId,
        topic: Option<&TelegramTopic>,
    ) -> Result<()> {
        self.write(|conn| {
            match topic {
                Some(topic) => conn.execute(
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
                )?,
                None => conn.execute(
                    "DELETE FROM telegram_topics
                     WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3",
                    params![bot_id, chat_id, thread_id.as_str()],
                )?,
            };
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

    /// Records an alert as sent, with the (first) message that carried it.
    pub fn save_telegram_alert(
        &self,
        bot_id: i64,
        chat_id: i64,
        key: &str,
        message_id: i64,
    ) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO telegram_sent (bot_id, chat_id, alert_key, message_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![bot_id, chat_id, key, message_id],
            )?;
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

    /// Makes buttons dead: the approval ones, or every one. With every one go the menu buttons
    /// and whatever a menu was waiting for.
    pub fn revoke_telegram_buttons(&self, approvals_only: bool) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM telegram_buttons WHERE approval OR NOT ?1",
                [approvals_only],
            )?;
            if !approvals_only {
                tx.execute("DELETE FROM telegram_menu_buttons", [])?;
                tx.execute("DELETE FROM telegram_new_thread", [])?;
                tx.execute("DELETE FROM telegram_question_drafts", [])?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Records menu buttons as `(id, action)` before they are sent.
    pub fn save_telegram_menu_buttons(
        &self,
        buttons: &[(String, TelegramMenuAction)],
        created_at: i64,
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
            tx.commit()?;
            Ok(())
        })
    }

    pub fn open_telegram_question(
        &self,
        bot: i64,
        chat: i64,
        draft: &TelegramQuestionDraft,
    ) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO telegram_question_drafts
                    (bot_id, chat_id, thread_id, request_id, topic_thread_id, draft)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    bot,
                    chat,
                    draft.thread_id.as_str(),
                    draft.request_id.as_str(),
                    draft.topic_thread_id.as_str(),
                    serde_json::to_string(draft)?
                ],
            )?;
            Ok(())
        })
    }

    pub fn telegram_question_drafts(
        &self,
        bot: i64,
        chat: i64,
        topic_thread: &ThreadId,
        input: &str,
    ) -> Result<Vec<Option<TelegramQuestionDraft>>> {
        self.read(|conn| {
            // A NULL draft is a settled question whose last input is being replayed.
            let mut query = conn.prepare(
                "SELECT draft FROM telegram_question_drafts
                 WHERE bot_id = ?1 AND chat_id = ?2 AND topic_thread_id = ?3
                   AND (draft IS NOT NULL OR last_input = ?4) ORDER BY rowid",
            )?;
            query
                .query_map(params![bot, chat, topic_thread.as_str(), input], |row| {
                    row.get::<_, Option<String>>(0)
                })?
                .map(|row| Ok(row?.map(|draft| serde_json::from_str(&draft)).transpose()?))
                .collect()
        })
    }

    pub fn telegram_question_draft(
        &self,
        bot: i64,
        chat: i64,
        thread: &ThreadId,
        request: &RuntimeRequestId,
    ) -> Result<Option<TelegramQuestionDraft>> {
        self.read(|conn| {
            let draft = conn
                .query_row(
                    "SELECT draft FROM telegram_question_drafts
                 WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3 AND request_id = ?4
                   AND draft IS NOT NULL",
                    params![bot, chat, thread.as_str(), request.as_str()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            Ok(draft
                .map(|draft| serde_json::from_str(&draft))
                .transpose()?)
        })
    }

    pub fn save_telegram_question_draft(
        &self,
        bot: i64,
        chat: i64,
        draft: &TelegramQuestionDraft,
    ) -> Result<bool> {
        self.write(|conn| {
            let changed = conn.execute(
                "UPDATE telegram_question_drafts SET draft = ?5, last_input = ?6
                 WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3 AND request_id = ?4
                   AND draft IS NOT NULL",
                params![
                    bot,
                    chat,
                    draft.thread_id.as_str(),
                    draft.request_id.as_str(),
                    serde_json::to_string(draft)?,
                    draft.last_input.as_ref().map(|(id, _)| id),
                ],
            )?;
            Ok(changed != 0)
        })
    }

    /// Drops saved answers after settlement, keeping the last text's ID for update replay.
    pub fn close_settled_telegram_question_drafts(
        &self,
        bot: i64,
        chat: i64,
        thread: &ThreadId,
    ) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "UPDATE telegram_question_drafts SET draft = NULL
                 WHERE bot_id = ?1 AND chat_id = ?2 AND thread_id = ?3 AND draft IS NOT NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM projection_runtime_requests AS request
                       WHERE request.thread_id = ?3 AND request.id = telegram_question_drafts.request_id
                         AND request.status = 'pending'
                   )",
                params![bot, chat, thread.as_str()],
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
        self.write(|conn| {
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
        })
    }

    pub fn save_telegram_prompt(
        &self,
        bot_id: i64,
        chat_id: i64,
        thread_id: &ThreadId,
        prompt: &TelegramPrompt,
        alert_key: Option<&str>,
    ) -> Result<()> {
        self.write(|conn| {
            let tx = conn.transaction()?;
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
            if let Some(key) = alert_key {
                tx.execute(
                    "INSERT OR REPLACE INTO telegram_sent (bot_id, chat_id, alert_key, message_id)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![bot_id, chat_id, key, prompt.message_id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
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
