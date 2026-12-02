//! `orchestration.searchThreads`: the best matching message of each thread, ranked as the clients
//! rank them (`ThreadSearch.ts`). The store finds candidate messages through its trigram index;
//! `kiln-search` grades them, picks one per thread, ranks and cuts snippets.

use std::collections::HashMap;

use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::{MessageId, ProjectId, ThreadId};
use kiln_protocol::orchestration::{
    SearchThreadsInput, SearchThreadsResult, THREAD_SEARCH_MAX_LIMIT,
    THREAD_SEARCH_QUERY_MAX_LENGTH, ThreadSearchMatch, ThreadSearchSource,
};
use kiln_search::{
    EXACT_PHRASE_GAP, MessageMatch, MessageMatcher, MessageRankInput, ThreadOpens,
    ThreadSearchSubject, build_search_snippet, fold_search_query, message_search_tokens,
    rank_message_matches,
};
use kiln_store::{
    MESSAGE_CANDIDATE_LIMIT, MESSAGE_HIT_LIMIT, MessageHit, MessageSearch, Store, StoreError,
};
use regex::Regex;
use serde_json::{Value, json};

use crate::orchestrator::Orchestrator;
use crate::rpc::{Registry, RpcError};

/// A schema failure, as T3 reports one: a defect holding the message.
fn invalid(message: &str, key: &str) -> RpcError {
    RpcError::Die(json!(format!("{message}\n  at [\"{key}\"]")))
}

/// Checks the input against `OrchestrationV2SearchThreadsInput` and trims the query, as the
/// schema's `TrimmedString` does.
fn decode(input: Value) -> Result<SearchThreadsInput, RpcError> {
    let mut input: SearchThreadsInput = serde_json::from_value(input)
        .map_err(|error| RpcError::Die(json!(format!("Invalid payload: {error}"))))?;
    input.query = input.query.trim().to_owned();
    let length = input.query.chars().count();
    if length < 2 {
        return Err(invalid(
            "Expected a value with a length of at least 2",
            "query",
        ));
    }
    if length > THREAD_SEARCH_QUERY_MAX_LENGTH {
        return Err(invalid(
            "Expected a value with a length of at most 200",
            "query",
        ));
    }
    if input
        .limit
        .is_some_and(|limit| !(1..=i64::from(THREAD_SEARCH_MAX_LIMIT)).contains(&limit))
    {
        return Err(invalid("Expected a value between 1 and 50", "limit"));
    }
    Ok(input)
}

/// `[label](url)` and `![alt](url)` read as their text, as a thread shows them.
fn without_links(text: &str) -> String {
    thread_local! {
        static LINK: Regex = Regex::new(r"!?\[([^\]\n]*)\]\([^)\s]*\)").expect("static pattern");
    }
    LINK.with(|link| link.replace_all(text, "$1").into_owned())
}

/// What to ask the store for a query with at least one searchable word (`buildMessageSearch`).
fn message_search(query: &str, project_ids: Option<Vec<ProjectId>>) -> Option<MessageSearch> {
    let tokens = message_search_tokens(query);
    if tokens.long.is_empty() {
        return None;
    }
    // Two-character CJK words are too short for trigrams.
    let indexed = tokens.long.iter().all(|token| token.chars().count() >= 3);
    let phrases = tokens
        .long
        .iter()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    // An exact query's words sit together, so the index reads only hits that hold them that
    // close. The distance covers the widest phrase the matcher accepts.
    let near = (tokens.exact && tokens.long.len() > 1).then(|| {
        tokens.words.join(" ").chars().count() + (tokens.words.len() - 1) * EXACT_PHRASE_GAP
    });
    Some(MessageSearch {
        fts_match: indexed.then(|| match near {
            Some(near) => format!("NEAR({phrases}, {near})"),
            None => phrases,
        }),
        project_ids: project_ids.map(|ids| ids.iter().map(|id| id.to_string()).collect()),
        excluded_thread_ids: Vec::new(),
        // The matcher drops most hits that hold a phrase's words but not together, so a phrase
        // reads every candidate: the newest ones would otherwise hide an older match.
        hit_limit: if tokens.exact && tokens.words.len() > 1 {
            MESSAGE_CANDIDATE_LIMIT
        } else {
            MESSAGE_HIT_LIMIT
        },
        candidate_limit: MESSAGE_CANDIDATE_LIMIT,
    })
}

struct Hit {
    row: MessageHit,
    text: String,
    matched: MessageMatch,
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

/// The search, on the store (blocking).
pub fn search_messages(
    store: &Store,
    input: &SearchThreadsInput,
    now: f64,
) -> Result<SearchThreadsResult, StoreError> {
    if input.titles_only == Some(true) {
        return Ok(SearchThreadsResult::default());
    }
    let Some(request) = message_search(&input.query, input.project_ids.clone()) else {
        return Ok(SearchThreadsResult::default());
    };
    let matcher = MessageMatcher::new(&input.query);
    let rows = store.search_messages(&request, |hit| {
        matcher.grade(&without_links(&hit.text)).is_some()
    })?;

    // One message per thread: the best word match, then what the user wrote, since that is what
    // they remember asking, then the newest by when it was written.
    let mut best: HashMap<String, Hit> = HashMap::new();
    let mut counts: HashMap<String, u32> = HashMap::new();
    let better = |left: &Hit, right: &Hit| {
        right
            .matched
            .quality
            .total_cmp(&left.matched.quality)
            .then((left.row.source != "user").cmp(&(right.row.source != "user")))
            .then(
                right
                    .row
                    .created_at
                    .as_deref()
                    .unwrap_or_default()
                    .cmp(left.row.created_at.as_deref().unwrap_or_default()),
            )
            .is_lt()
    };
    for row in rows {
        let text = without_links(&row.text);
        let Some(matched) = matcher.grade(&text) else {
            continue;
        };
        let hit = Hit { row, text, matched };
        let thread = hit.row.thread_id.clone();
        match best.get(&thread) {
            None => {
                counts.insert(thread.clone(), 1);
            }
            Some(current) if hit.matched.quality > current.matched.quality => {
                counts.insert(thread.clone(), 1);
            }
            Some(current) if hit.matched.quality == current.matched.quality => {
                *counts.entry(thread.clone()).or_insert(1) += 1;
            }
            _ => {}
        }
        if best
            .get(&thread)
            .is_none_or(|current| better(&hit, current))
        {
            best.insert(thread, hit);
        }
    }

    // Ranked as clients rank them, with picks and use, before the limit cuts.
    let thread_ids: Vec<String> = best.keys().cloned().collect();
    let uses = store.thread_uses(&thread_ids)?;
    let subjects: HashMap<String, ThreadSearchSubject> = uses
        .into_iter()
        .map(|used| {
            let opens = used
                .opens
                .as_deref()
                .and_then(|json| serde_json::from_str::<ThreadOpens>(json).ok());
            let activity_at = used
                .latest_user_message_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.timestamp_millis() as f64);
            (
                used.thread_id,
                ThreadSearchSubject {
                    activity_at,
                    opens,
                    ..Default::default()
                },
            )
        })
        .collect();
    let ranked = rank_message_matches(
        best.into_values().collect(),
        |hit: &Hit| MessageRankInput {
            quality: Some(hit.matched.quality),
            hits: counts.get(&hit.row.thread_id).copied(),
            message_created_at: hit.row.created_at.clone(),
        },
        |hit| subjects.get(&hit.row.thread_id).cloned(),
        &fold_search_query(&input.query),
        now,
        true,
        false,
    );
    let limit = input.limit.unwrap_or(i64::from(THREAD_SEARCH_MAX_LIMIT)) as usize;
    let matches = ranked
        .into_iter()
        .take(limit)
        .map(|hit| ThreadSearchMatch {
            hits: counts.get(&hit.row.thread_id).copied(),
            thread_id: ThreadId::new(&hit.row.thread_id),
            message_id: Some(MessageId::new(&hit.row.message_id)),
            project_id: ProjectId::new(&hit.row.project_id),
            source: if hit.row.source == "user" {
                ThreadSearchSource::User
            } else {
                ThreadSearchSource::Assistant
            },
            snippet: build_search_snippet(&hit.text, hit.matched.offset),
            message_created_at: hit.row.created_at,
            quality: Some(hit.matched.quality),
        })
        .collect();
    Ok(SearchThreadsResult { matches })
}

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
    let o = orchestrator.clone();
    registry.register_unary(
        "orchestration.searchThreads",
        AuthScope::OrchestrationRead,
        move |_, input: Value| {
            let o = o.clone();
            async move {
                let input = decode(input)?;
                let now = now_ms();
                o.blocking(move |store| search_messages(store, &input, now))
                    .await
                    .map_err(|_| {
                        RpcError::Fail(json!({
                            "_tag": "OrchestrationSearchThreadsError",
                            "message": "Failed to search threads",
                        }))
                    })
            }
        },
    );
}
