use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

const CODE_BYTES: usize = 12;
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
            code: URL_SAFE_NO_PAD.encode(rand::random::<[u8; CODE_BYTES]>()),
            expires_at: now + LIFETIME_SECS,
            remaining: ATTEMPTS,
        }
    }

    pub(super) fn code(&self, now: i64) -> Option<&str> {
        (now < self.expires_at && self.remaining > 0).then_some(self.code.as_str())
    }

    pub(super) fn attempt(&mut self, text: &str, now: i64) -> bool {
        let Some(code) = self.code(now) else {
            return false;
        };
        let text = text.trim();
        let candidate = text.strip_prefix("/start ").unwrap_or(text);
        // Ordinary messages and Telegram's bare /start are unrelated to pairing.
        if candidate.len() != code.len()
            || !candidate.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return false;
        }
        let matches = candidate == code;
        self.remaining -= 1;
        matches
    }
}
