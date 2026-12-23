//! What a button press from the paired account does.

use super::{Service, client::BotClient, updates::Press};

impl Service {
    /// Acts on a press before its update is saved, so anything done here must be safe to do
    /// again. Every press is answered, or Telegram leaves it spinning. No message has buttons
    /// yet, so any press is of one that is gone.
    pub(super) async fn on_press(
        &self,
        client: &BotClient,
        press: &Press,
    ) -> Result<(), &'static str> {
        // A late answer is refused; that is no reason to handle the press again.
        let _ = client
            .answer_press(&press.id, "That button no longer does anything.")
            .await;
        Ok(())
    }
}
