use std::path::PathBuf;

use super::SAVE_ERROR;
use kiln_store::{Store, TelegramBot, TelegramConfiguration, TelegramRevocation};

use crate::provider_settings::{read_secret, secret_path, write_secret};

pub(super) struct Storage {
    pub store: Store,
    secrets: PathBuf,
}

impl Storage {
    pub(super) fn new(store: Store, home: &std::path::Path) -> Self {
        Self {
            store,
            secrets: home.join("secrets"),
        }
    }

    pub(super) fn token(&self, bot: &TelegramBot) -> Option<String> {
        read_secret(&self.secrets, &bot.secret_name)
    }

    pub(super) fn replace(
        &self,
        config: &TelegramConfiguration,
        token: &str,
        revoke: TelegramRevocation,
    ) -> Result<(), &'static str> {
        let bot = config.bot.as_ref().expect("replacing a bot");
        write_secret(&self.secrets, &bot.secret_name, token)
            .map_err(|_| "Could not save the Telegram bot token.")?;
        if self.store.save_telegram_settings(config, revoke).is_err() {
            self.forget(bot);
            return Err(SAVE_ERROR);
        }
        Ok(())
    }

    pub(super) fn forget(&self, bot: &TelegramBot) {
        if let Err(error) = std::fs::remove_file(secret_path(&self.secrets, &bot.secret_name))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("Could not remove a retired Telegram bot secret");
        }
    }
}
