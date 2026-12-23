//! What a message from the paired account does.

use kiln_protocol::telegram::Mode;

use super::{Service, updates::Message};

impl Service {
    /// Acts on a message before its update is saved, so anything done here must be safe to do
    /// again. Returns what to say back; `Err` leaves the update to be handled again.
    pub(super) async fn on_message(
        &self,
        message: &Message,
    ) -> Result<Option<&'static str>, &'static str> {
        tracing::debug!(topic = message.message_thread_id, "A Telegram message");
        Ok(Some(match self.0.state.lock().unwrap().config.mode {
            Mode::FullContent => "Kiln is connected. Telegram thread chat is not available yet.",
            Mode::AlertsOnly => "Kiln is in alerts-only mode and takes no messages or commands.",
        }))
    }
}
