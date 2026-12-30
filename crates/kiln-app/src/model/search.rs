//! Full-text thread search: the message hits of every connected environment, merged and ranked as
//! T3's command palette does, and the jump into a thread that a hit starts.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use kiln_search::{
    MessageRankInput, PendingFind, ThreadSearchSubject, find_for_message_match, fold_search_query,
    message_search_tokens, rank_message_matches,
};

use super::selection::{Cause, Destination, OpenDraft, SelectionOutcome};
use super::{AppState, Command, EnvironmentId, ThreadId, ThreadShell};

/// How many message rows the palette shows (`PALETTE_MESSAGE_LIMIT`).
pub const PALETTE_MESSAGE_LIMIT: usize = 10;

/// One thread's best matching message, as an environment answered (`orchestration.searchThreads`).
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub environment_id: EnvironmentId,
    pub thread_id: ThreadId,
    pub message_id: Option<String>,
    pub from_user: bool,
    pub snippet: String,
    pub created_at: Option<String>,
    pub quality: Option<f64>,
    pub hits: Option<u32>,
}

/// The search in flight or last answered.
#[derive(Default)]
pub(super) struct ThreadSearch {
    query: String,
    answers: HashMap<EnvironmentId, Result<Vec<SearchHit>, String>>,
    waiting: HashSet<EnvironmentId>,
}

/// A message row of the palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageRow {
    pub thread_id: ThreadId,
    pub title: String,
    /// `project · environment`.
    pub subtitle: String,
    pub from_user: bool,
    pub snippet: String,
    /// The query the row was found for, which lights up its snippet.
    pub query: String,
    /// What opening the row looks for in the thread.
    pub find: PendingFind,
}

/// Where opening a hit lands: the message, and the words to light up in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindTarget {
    pub thread_id: ThreadId,
    pub message_id: Option<String>,
    pub query: String,
}

impl AppState {
    /// Starts (or restarts) the search for the palette's `query`. `None` when there is nothing to
    /// ask: a query without a word of three letters matches no message, and the same query is
    /// not asked twice.
    pub fn start_thread_search(&mut self, query: &str) -> Option<Command> {
        let query = query.trim();
        let searchable =
            query.chars().count() >= 2 && !message_search_tokens(query).long.is_empty();
        if !searchable {
            self.thread_search = ThreadSearch::default();
            return None;
        }
        if self.thread_search.query == query {
            return None;
        }
        let environment_ids: Vec<EnvironmentId> = self
            .connected_environments()
            .into_iter()
            .map(|environment| environment.id.clone())
            .collect();
        self.thread_search = ThreadSearch {
            query: query.to_owned(),
            answers: HashMap::new(),
            waiting: environment_ids.iter().cloned().collect(),
        };
        (!environment_ids.is_empty()).then(|| Command::SearchThreads {
            query: query.to_owned(),
            environment_ids,
        })
    }

    pub(super) fn apply_thread_search(
        &mut self,
        query: String,
        environment_id: EnvironmentId,
        result: Result<Vec<SearchHit>, String>,
    ) {
        // An answer to a query that has been replaced says nothing about this one.
        if self.thread_search.query != query {
            return;
        }
        self.thread_search.waiting.remove(&environment_id);
        self.thread_search.answers.insert(environment_id, result);
    }

    /// Whether some environment has yet to answer.
    pub fn thread_search_pending(&self) -> bool {
        !self.thread_search.waiting.is_empty()
    }

    /// Every environment asked failed to answer, so no message rows says nothing about matches.
    pub fn thread_search_failed(&self) -> bool {
        !self.thread_search.answers.is_empty()
            && self.thread_search.answers.values().all(Result::is_err)
    }

    fn search_subject(&self, thread: &ThreadShell) -> Option<ThreadSearchSubject> {
        let project = self.project(&thread.project_id)?;
        let environment_label = (self.connected_environments().len() > 1)
            .then(|| {
                self.environments
                    .iter()
                    .find(|e| e.id == project.environment_id)
                    .map(|e| e.label.clone())
            })
            .flatten();
        let activity = thread
            .activity
            .last_user_message_at
            .unwrap_or(thread.created_at);
        Some(ThreadSearchSubject {
            id: Some(thread.id.as_str().to_owned()),
            title: thread.title.clone(),
            branch: thread.branch.clone(),
            project_title: Some(project.name.clone()),
            environment_label,
            activity_at: Some(activity.timestamp_millis() as f64),
            opens: thread.activity.opens.clone(),
            ..Default::default()
        })
    }

    /// The palette's message rows for `query`: threads whose messages match, best first, leaving
    /// out threads the title ranking already lists.
    pub fn message_rows(&self, query: &str, now: DateTime<Utc>) -> Vec<MessageRow> {
        let query = query.trim();
        if self.thread_search.query != query {
            return Vec::new();
        }
        let hits: Vec<&SearchHit> = self
            .thread_search
            .answers
            .values()
            .flatten()
            .flatten()
            .filter(|hit| {
                self.threads
                    .get(&hit.thread_id)
                    .is_some_and(|thread| self.is_listed(thread) && !thread.archived)
            })
            .collect();
        let ranked = rank_message_matches(
            hits,
            |hit| MessageRankInput {
                quality: hit.quality,
                hits: hit.hits,
                message_created_at: hit.created_at.clone(),
            },
            |hit| self.search_subject(self.threads.get(&hit.thread_id)?),
            &fold_search_query(query),
            now.timestamp_millis() as f64,
            true,
            true,
        );
        ranked
            .into_iter()
            .take(PALETTE_MESSAGE_LIMIT)
            .filter_map(|hit| {
                let thread = self.threads.get(&hit.thread_id)?;
                let project = self.project(&thread.project_id)?;
                let environment = self
                    .environments
                    .iter()
                    .find(|e| e.id == project.environment_id)
                    .map(|e| e.label.as_str())
                    .unwrap_or_default();
                Some(MessageRow {
                    thread_id: hit.thread_id.clone(),
                    title: thread.title.clone(),
                    subtitle: format!("{} · {environment}", project.name),
                    from_user: hit.from_user,
                    snippet: hit.snippet.clone(),
                    query: query.to_owned(),
                    find: find_for_message_match(&hit.snippet, hit.message_id.as_deref(), query),
                })
            })
            .collect()
    }

    /// Opening a message hit: the thread opens on the message, and (as T3 does for a pick) the
    /// server learns the query that led there.
    pub fn open_message_hit(&mut self, row: &MessageRow, now: DateTime<Utc>) -> SelectionOutcome {
        // The thread already on screen is no pick (T3 skips it too).
        let pick = (self.selected() != Some(&row.thread_id)).then(|| row.query.clone());
        let outcome = if self.threads.contains_key(&row.thread_id) {
            let to = Destination::Thread {
                id: row.thread_id.clone(),
                pick,
                now,
            };
            self.move_selection(to, OpenDraft::SetAside, Cause::User)
        } else {
            SelectionOutcome::default()
        };
        self.show_conversation(&row.thread_id, true);
        self.find_target = Some(FindTarget {
            thread_id: row.thread_id.clone(),
            message_id: row.find.message_id.clone(),
            query: row.find.query.clone(),
        });
        outcome
    }

    /// The match to scroll to and light up in the open thread, if any.
    pub fn find_target(&self) -> Option<&FindTarget> {
        self.find_target
            .as_ref()
            .filter(|target| self.selected() == Some(&target.thread_id))
    }

    /// Forgets a target whose thread is no longer the open one.
    pub fn drop_stale_find_target(&mut self) {
        if self.find_target().is_none() {
            self.find_target = None;
        }
    }

    pub fn clear_find_target(&mut self) {
        self.find_target = None;
    }
}

#[cfg(test)]
mod tests;
