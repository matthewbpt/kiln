//! The one-time code that pairs a Telegram account. It is kept in memory only, so a restart
//! withdraws it.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

/// 96 random bits: 16 characters, short enough to type and also a valid `/start` payload.
const CODE_BYTES: usize = 12;
const CODE_CHARS: usize = 16;
const LIFETIME_SECS: i64 = 10 * 60;
const ATTEMPTS: u8 = 8;

#[derive(Clone)]
pub(super) struct Challenge {
    code: String,
    expires_at: i64,
    remaining: u8,
}

impl Challenge {
    pub(super) fn new(now: i64) -> Self {
        Self {
            // `rand::random` draws from the thread's cryptographically secure generator.
            code: URL_SAFE_NO_PAD.encode(rand::random::<[u8; CODE_BYTES]>()),
            expires_at: now + LIFETIME_SECS,
            remaining: ATTEMPTS,
        }
    }

    pub(super) fn code(&self, now: i64) -> Option<&str> {
        (now < self.expires_at && self.remaining > 0).then_some(self.code.as_str())
    }

    /// Whether `text` pairs. A `/start` with a payload, or anything shaped like a code, spends
    /// an attempt; ordinary messages and a bare `/start` do not.
    pub(super) fn attempt(&mut self, text: &str, now: i64) -> bool {
        let text = text.trim();
        let (candidate, started) = match text.strip_prefix("/start ") {
            Some(payload) => (payload.trim(), true),
            None => (text, false),
        };
        let code_shaped = candidate.len() == CODE_CHARS
            && candidate
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
        if self.code(now).is_none() || !(started || code_shaped) {
            return false;
        }
        let matches = candidate == self.code;
        self.remaining -= 1;
        matches
    }
}
