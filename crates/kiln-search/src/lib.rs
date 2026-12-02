//! Thread search, as T3 Code does it: how a query is split and folded, how messages are graded
//! and cut into snippets, which parts of a snippet light up, and how threads and message hits
//! are ranked. Pure: no I/O, shared by the server (grading, snippets, ranking) and the client
//! (highlights, title ranking, picks).
//!
//! A port of `packages/shared/src/paletteSearch.ts` and the grading half of
//! `apps/server/src/orchestration-v2/ThreadSearch.ts`. Offsets are char offsets.

mod message;
mod opens;
mod title;
mod unicode;

pub use message::{
    EXACT_PHRASE_GAP, MESSAGE_PREFIX, MID_WORD, MessageMatch, MessageMatcher, MessageTokens,
    PendingFind, Range, SNIPPET_LENGTH, SearchTextPart, build_search_snippet,
    find_for_message_match, find_message_phrase, find_search_token_ranges, fold_search_query,
    is_exact_query, message_search_tokens, split_search_text,
};
pub use opens::{
    MessageRankInput, Pick, SEARCH_RECENCY_HALF_LIFE_MS, THREAD_OPEN_DEDUPE_MS, ThreadOpens,
    picked_query, rank_message_matches, record_thread_open,
};
pub use title::{
    RankedThread, SearchPullRequest, ThreadSearchMatch, ThreadSearchSubject, WHOLE_NAME,
    matches_title, rank_threads, score_thread_search,
};
