//! Telegram connection state and per-bot update checkpoints.

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Result, Store};
use kiln_protocol::{ids::ThreadId, telegram::Mode};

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

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TelegramConfiguration {
    pub bot: Option<TelegramBot>,
    pub mode: Mode,
    pub paired: Option<TelegramAccount>,
    /// Stored as the exception, so that configuration saved before it existed has them on.
    #[serde(default)]
    pub completions_muted: bool,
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
}
