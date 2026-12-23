//! Telegram connection state and per-bot update checkpoints.

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{Result, Store};
use kiln_protocol::telegram::Mode;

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

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TelegramConfiguration {
    pub bot: Option<TelegramBot>,
    pub mode: Mode,
    pub paired: Option<TelegramAccount>,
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
}
