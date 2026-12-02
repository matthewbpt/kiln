//! `orchestration.searchThreads`: full-text search over thread messages
//! (`packages/contracts/src/threadSearch.ts`, `OrchestrationV2SearchThreads*` in
//! `orchestrationV2.ts`).

use serde::{Deserialize, Serialize};

use crate::ids::{MessageId, ProjectId, ThreadId};

/// Longer queries are cut to this before they are sent.
pub const THREAD_SEARCH_QUERY_MAX_LENGTH: usize = 200;
/// The most matches one search returns, and the default.
pub const THREAD_SEARCH_MAX_LIMIT: u32 = 50;
/// The longest snippet, in UTF-16 units.
pub const THREAD_SEARCH_SNIPPET_MAX_LENGTH: usize = 240;

/// Who wrote the matching message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadSearchSource {
    User,
    Assistant,
}

/// The client's thread search. The server ignores the keys it does not know, and clients send the
/// extra ones only to servers that advertise `shellOlderSettled`, which we do not.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchThreadsInput {
    /// Trimmed, 2 to 200 characters.
    pub query: String,
    /// 1 to 50; 50 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_ids: Option<Vec<ProjectId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_settled_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_label: Option<String>,
    /// Skips message search, for pickers that match titles only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub titles_only: Option<bool>,
}

/// The best matching message of one thread.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSearchMatch {
    pub thread_id: ThreadId,
    pub project_id: ProjectId,
    pub source: ThreadSearchSource,
    /// At most 240 UTF-16 units; the client finds the highlights again in it.
    pub snippet: String,
    pub message_created_at: Option<String>,
    /// How well the message matches: 1 for whole words, 0.8 when a word only starts one, 0.3 when
    /// one only appears inside words, 0.25 more when the words are written together as typed,
    /// else 0.1 more when they are near. Older servers omit it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_util::finite_option"
    )]
    pub quality: Option<f64>,
    /// How many of the thread's newest messages match. Older servers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hits: Option<u32>,
    /// The message the snippet is from. Older servers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchThreadsResult {
    pub matches: Vec<ThreadSearchMatch>,
}
