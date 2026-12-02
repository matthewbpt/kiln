//! What the user opened and picked, and how that lifts a thread in search results:
//! `recordThreadOpen`, `pickedQuery`, `threadUsageBoost` and `rankMessageMatches`.

use serde::{Deserialize, Serialize};

use crate::message::{MESSAGE_PREFIX, fold_query_words};
use crate::title::{ThreadSearchSubject, score_thread_search};

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
/// Both activity recency and open counts halve every two weeks.
pub const SEARCH_RECENCY_HALF_LIFE_MS: f64 = 14.0 * DAY_MS;
/// Opens closer together than this count once, so flipping between threads is not frequency.
/// Clients skip sending them.
pub const THREAD_OPEN_DEDUPE_MS: f64 = 10.0 * 60.0 * 1000.0;
const THREAD_SEARCH_PICK_LIMIT: usize = 3;
/// Picked queries are stored this long; clients send no more.
const THREAD_SEARCH_PICK_MAX_LENGTH: usize = 32;
/// Picks expire from the pick time; opening a thread another way must not extend their
/// priority.
const PICK_WINDOW_MS: f64 = 21.0 * DAY_MS;
/// The start of a picked query counts from three letters: "n" is too little to go on.
pub(crate) const PICK_PREFIX_MIN_LENGTH: usize = 3;
/// Use reorders matches of about the same quality but never turns a mid-word hit on a busy
/// thread into a better result than a whole word on a quiet one.
const USE_BOOST_LIMIT: f64 = 2.5;

/// A search the user picked this thread from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    pub query: String,
    #[serde(with = "millis")]
    pub at: f64,
}

/// A thread's open history (`OrchestrationV2ThreadOpens`): `score` is an open count that halves
/// every two weeks, as of `opened_at`; `picks` holds lowercase search queries, newest first.
/// Times are epoch milliseconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadOpens {
    #[serde(with = "millis")]
    pub opened_at: f64,
    #[serde(with = "millis")]
    pub score: f64,
    pub picks: Vec<Pick>,
}

/// Whole numbers stay whole on the wire (`1764000000000`, not `1764000000000.0`).
mod millis {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        if value.fract() == 0.0 && value.abs() < 9.0e15 {
            serializer.serialize_i64(*value as i64)
        } else {
            serializer.serialize_f64(*value)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        f64::deserialize(deserializer)
    }
}

fn decay(age_ms: f64) -> f64 {
    2f64.powf(-age_ms.max(0.0) / SEARCH_RECENCY_HALF_LIFE_MS)
}

/// `query` as a pick is stored and compared: folded, then cut to the stored length without
/// splitting an emoji in two. Clients and the server both use it, so a long pick matches its
/// query again.
pub fn picked_query(query: &str) -> String {
    let folded = fold_query_words(query);
    let mut units = 0;
    let mut cut = String::new();
    for c in folded.chars() {
        units += c.len_utf16();
        if units > THREAD_SEARCH_PICK_MAX_LENGTH {
            break;
        }
        cut.push(c);
    }
    cut.trim().to_owned()
}

/// Next open stats after an open at `at` (epoch ms). `query` is the search that picked the
/// thread, when it was opened from search.
pub fn record_thread_open(
    previous: Option<&ThreadOpens>,
    at: f64,
    query: Option<&str>,
) -> ThreadOpens {
    let pick = picked_query(query.unwrap_or(""));
    // Picks that no longer count are not kept or synced.
    let earlier: Vec<Pick> = previous
        .map(|p| {
            p.picks
                .iter()
                .filter(|e| at - e.at <= PICK_WINDOW_MS)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let picks: Vec<Pick> = if pick.is_empty() {
        earlier
    } else {
        std::iter::once(Pick {
            query: pick.clone(),
            at,
        })
        .chain(earlier.into_iter().filter(|e| e.query != pick))
        .take(THREAD_SEARCH_PICK_LIMIT)
        .collect()
    };
    if let Some(previous) = previous
        && at - previous.opened_at < THREAD_OPEN_DEDUPE_MS
    {
        return ThreadOpens {
            opened_at: previous.opened_at,
            score: previous.score,
            picks,
        };
    }
    let score = previous.map_or(1.0, |p| p.score * decay(at - p.opened_at) + 1.0);
    ThreadOpens {
        opened_at: at,
        score,
        picks,
    }
}

/// How much use lifts a thread: 1 for a stale, never-opened thread, about 2 for one active
/// today, and up to 2.5 for threads opened often.
pub(crate) fn usage_boost(activity_at: Option<f64>, opens: Option<&ThreadOpens>, now: f64) -> f64 {
    let recency = activity_at.map_or(0.0, |at| decay(now - at));
    let opens = opens.map_or(0.0, |o| o.score * decay(now - o.opened_at));
    USE_BOOST_LIMIT.min(1.0 + recency + 0.5 * (1.0 + opens).log2())
}

/// The latest pick of the thread for this query, while it lasts.
pub(crate) fn active_pick(
    opens: Option<&ThreadOpens>,
    normalized_query: &str,
    now: f64,
) -> Option<Pick> {
    // Stored picks are cut to a length, so compare the query cut the same way.
    let query = picked_query(normalized_query);
    let prefix = query.chars().count() >= PICK_PREFIX_MIN_LENGTH;
    let mut exact: Option<&Pick> = None;
    let mut latest: Option<&Pick> = None;
    for pick in opens.map(|o| o.picks.as_slice()).unwrap_or_default() {
        if now - pick.at > PICK_WINDOW_MS {
            continue;
        }
        if pick.query == query && exact.is_none_or(|e| pick.at > e.at) {
            exact = Some(pick);
        }
        let matches = pick.query == query || (prefix && pick.query.starts_with(&query));
        if matches && latest.is_none_or(|l| pick.at > l.at) {
            latest = Some(pick);
        }
    }
    exact.or(latest).cloned()
}

/// How strongly a thread's messages match among matches of one quality: a thread that keeps
/// using the word outweighs a recent passing mention (21 hits about 5.5, one hit 2).
fn message_match_weight(hits: u32) -> f64 {
    1.0 + f64::from(1 + hits).log2()
}

/// What ranking reads of a message hit.
pub struct MessageRankInput {
    /// Older servers send none; their matches count as words.
    pub quality: Option<f64>,
    pub hits: Option<u32>,
    pub message_created_at: Option<String>,
}

/// Orders message hits as the palette shows them: word matches first, among them a pick, then
/// the closer match, then use. `subject_of` is the hit's thread (`None`: not listed, so left
/// out). With `without_title_matches`, threads the title ranking already lists are left out.
pub fn rank_message_matches<T>(
    matches: Vec<T>,
    input_of: impl Fn(&T) -> MessageRankInput,
    subject_of: impl Fn(&T) -> Option<ThreadSearchSubject>,
    normalized_query: &str,
    now: f64,
    picks: bool,
    without_title_matches: bool,
) -> Vec<T> {
    struct Row<T> {
        hit: T,
        quality: f64,
        picked_at: f64,
        score: f64,
        created_at: String,
    }
    let mut rows: Vec<Row<T>> = matches
        .into_iter()
        .filter_map(|hit| {
            let subject = subject_of(&hit)?;
            if without_title_matches
                && score_thread_search(normalized_query, &subject, now, false, false).is_some()
            {
                return None;
            }
            let input = input_of(&hit);
            let picked_at = if picks {
                active_pick(subject.opens.as_ref(), normalized_query, now).map_or(0.0, |p| p.at)
            } else {
                0.0
            };
            Some(Row {
                quality: input.quality.unwrap_or(1.0),
                picked_at,
                score: message_match_weight(input.hits.unwrap_or(1))
                    * usage_boost(subject.activity_at, subject.opens.as_ref(), now),
                created_at: input.message_created_at.unwrap_or_default(),
                hit,
            })
        })
        .collect();
    rows.sort_by(|l, r| {
        (r.quality >= MESSAGE_PREFIX)
            .cmp(&(l.quality >= MESSAGE_PREFIX))
            .then(r.picked_at.total_cmp(&l.picked_at))
            .then(r.quality.total_cmp(&l.quality))
            .then(r.score.total_cmp(&l.score))
            .then(r.created_at.cmp(&l.created_at))
    });
    rows.into_iter().map(|row| row.hit).collect()
}
