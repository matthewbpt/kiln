//! Kiln-only Telegram configuration shared by the server and Settings.

use serde::{Deserialize, Serialize};

pub const CAPABILITY: &str = "kilnTelegram";
pub const STATUS: &str = "kiln.telegram.status";
pub const SUBSCRIBE: &str = "kiln.telegram.subscribe";
pub const CONNECT: &str = "kiln.telegram.connect";
pub const CONFIGURE: &str = "kiln.telegram.configure";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    #[default]
    FullContent,
    AlertsOnly,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum Action {
    BeginPairing,
    SetMode { mode: Mode },
    SetCompletionAlerts { enabled: bool },
    SetRemoteApprovals { enabled: bool },
    Unpair,
    Remove,
    Test,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub bot_name: Option<String>,
    pub chat_url: Option<String>,
    pub topics_enabled: bool,
    pub paired_user_id: Option<i64>,
    pub mode: Mode,
    pub completion_alerts: bool,
    /// Whether approval requests can be answered from Telegram.
    #[serde(default)]
    pub remote_approvals: bool,
    pub problem: Option<String>,
    pub pairing_code: Option<String>,
}
