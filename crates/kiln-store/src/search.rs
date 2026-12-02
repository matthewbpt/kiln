//! The message search index and the candidate query behind `orchestration.searchThreads`.
//!
//! Upstream keeps a contentless FTS5 trigram table beside the messages and updates it with
//! triggers (`messageSearchIndex.ts`); so do we. The index holds the text of finished user and
//! assistant messages, apostrophes folded straight, keyed by the message row's `rowid`. Grading,
//! ranking and snippets are not the store's business (`kiln-search`): it hands back candidate
//! messages, newest first, and the caller says which count.

use rusqlite::{Connection, params_from_iter, types::Value};

use crate::db::Store;
use crate::error::Result;

/// The newest hits read per query. A common word stops here instead of reading every message, so
/// time stays flat as history grows.
pub const MESSAGE_HIT_LIMIT: usize = 2000;
/// How many of the newest index hits the filters may pass over to fill that limit.
pub const MESSAGE_CANDIDATE_LIMIT: usize = 10_000;
/// Without the index, how many of the newest messages a search scans.
pub const MESSAGE_SCAN_LIMIT: usize = 20_000;

const PLACEHOLDER: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

/// Whether a message row (`r` is `new`, `old` or `m`) belongs in the index: finished, said by the
/// user or the agent (notices in the user role do not count), not a subagent's, not the
/// placeholder a bare attachment sends.
fn indexed_condition(r: &str) -> String {
    let text = format!("json_extract({r}.payload_json, '$.text')");
    format!(
        "json_valid({r}.payload_json)
         AND json_extract({r}.payload_json, '$.streaming') = 0
         AND {text} IS NOT NULL
         AND (
           json_extract({r}.payload_json, '$.role') = 'assistant'
           OR (json_extract({r}.payload_json, '$.role') = 'user'
               AND COALESCE(json_extract({r}.payload_json, '$.createdBy'), 'user') = 'user')
         )
         AND NOT EXISTS (
           SELECT 1 FROM projection_threads AS sub
           WHERE sub.thread_id = {r}.thread_id
             AND json_extract(sub.payload_json, '$.lineage.relationshipToParent') = 'subagent'
         )
         AND (CASE
           WHEN substr({text}, 1, 11) = 'Ultrathink:' COLLATE NOCASE
             THEN ltrim(substr({text}, 12), char(9, 10, 11, 12, 13, 32, 160))
           ELSE {text}
         END) COLLATE BINARY <> '{PLACEHOLDER}'"
    )
}

/// What the index stores for a message: its text with curly apostrophes straightened, as a
/// query is.
fn indexed_text(r: &str) -> String {
    format!("replace(replace(json_extract({r}.payload_json, '$.text'), '’', ''''), '‘', '''')")
}

/// The migration that creates the index, its triggers, and fills it from the messages already
/// stored.
pub(crate) fn migration() -> String {
    format!(
        "CREATE VIRTUAL TABLE message_search USING fts5(
           text, content = '', contentless_delete = 1, tokenize = 'trigram remove_diacritics 1'
         );
         CREATE TRIGGER message_search_insert AFTER INSERT ON projection_messages
         WHEN {new_ok}
         BEGIN
           INSERT INTO message_search (rowid, text) VALUES (new.rowid, {new_text});
         END;
         -- Streaming deltas rewrite the row many times a second; wait until the message settles.
         CREATE TRIGGER message_search_update AFTER UPDATE ON projection_messages
         WHEN json_extract(old.payload_json, '$.streaming') = 0
           OR json_extract(new.payload_json, '$.streaming') = 0
         BEGIN
           DELETE FROM message_search WHERE rowid = old.rowid;
           INSERT INTO message_search (rowid, text)
             SELECT new.rowid, {new_text} WHERE {new_ok};
         END;
         CREATE TRIGGER message_search_delete AFTER DELETE ON projection_messages
         BEGIN
           DELETE FROM message_search WHERE rowid = old.rowid;
         END;
         INSERT INTO message_search (rowid, text)
           SELECT m.rowid, {m_text} FROM projection_messages AS m WHERE {m_ok};",
        new_ok = indexed_condition("new"),
        new_text = indexed_text("new"),
        m_ok = indexed_condition("m"),
        m_text = indexed_text("m"),
    )
}

/// A message that may match, with where it lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageHit {
    pub message_id: String,
    pub thread_id: String,
    pub project_id: String,
    /// `user` or `assistant`.
    pub source: String,
    pub text: String,
    pub created_at: Option<String>,
}

/// Which messages to read.
#[derive(Clone, Debug, Default)]
pub struct MessageSearch {
    /// The FTS5 query, or `None` to scan the newest messages instead.
    pub fts_match: Option<String>,
    /// Only these projects, when set.
    pub project_ids: Option<Vec<String>>,
    /// Threads the caller already lists, left out before the hit limit.
    pub excluded_thread_ids: Vec<String>,
    /// How many accepted hits to read.
    pub hit_limit: usize,
    /// How many candidates to pass over to find them.
    pub candidate_limit: usize,
}

/// Threads a search may reach: live, unarchived, in a live project, neither a subagent nor a side
/// chat.
const ELIGIBLE: &str = "t.deleted_at IS NULL AND t.archived_at IS NULL AND p.deleted_at IS NULL
  AND json_extract(t.payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
  AND json_extract(t.payload_json, '$.lineage.sideChat') IS NOT 1";

/// Answers to an agent's question show inside its question card, where neither find nor a jump
/// can reach them; nor can they reach a rolled-back turn, or a message of a stopped turn that no
/// shown item carries, such as a queued prompt that never ran.
const REACHABLE: &str = "m.id NOT LIKE 'async-answer:%'
  AND NOT EXISTS (
    SELECT 1 FROM projection_runs AS r
    WHERE r.thread_id = m.thread_id AND r.id = m.run_id
      AND (
        r.status = 'rolled_back'
        OR (r.status = 'cancelled' AND NOT EXISTS (
          SELECT 1 FROM projection_turn_items AS i
          WHERE i.thread_id = m.thread_id AND i.kind IN ('user_message', 'assistant_message')
            AND json_extract(i.payload_json, '$.messageId') = m.id AND i.run_id = r.id
            AND (json_extract(i.payload_json, '$.inputIntent') IS NOT 'queued_turn'
                 OR json_extract(r.payload_json, '$.startedAt') IS NOT NULL)
        ))
      )
  )";

fn read_hits(
    conn: &Connection,
    search: &MessageSearch,
    mut accept: impl FnMut(&MessageHit) -> bool,
) -> Result<Vec<MessageHit>> {
    let mut args: Vec<Value> = Vec::new();
    let mut filters = String::new();
    if let Some(project_ids) = &search.project_ids {
        args.push(Value::Text(serde_json::to_string(project_ids)?));
        filters.push_str(&format!(
            " AND t.project_id IN (SELECT value FROM json_each(?{}))",
            args.len()
        ));
    }
    args.push(Value::Text(serde_json::to_string(
        &search.excluded_thread_ids,
    )?));
    filters.push_str(&format!(
        " AND t.thread_id NOT IN (SELECT value FROM json_each(?{}))",
        args.len()
    ));
    let (source, order) = match &search.fts_match {
        Some(fts) => {
            args.push(Value::Text(fts.clone()));
            (
                format!(
                    "message_search AS s
                     JOIN projection_messages AS m ON m.rowid = s.rowid
                     JOIN projection_threads AS t ON t.thread_id = m.thread_id
                     JOIN projection_projects AS p ON p.project_id = t.project_id
                     WHERE message_search MATCH ?{}",
                    args.len()
                ),
                "s.rowid",
            )
        }
        None => (
            format!(
                "projection_messages AS m
                 JOIN projection_threads AS t ON t.thread_id = m.thread_id
                 JOIN projection_projects AS p ON p.project_id = t.project_id
                 WHERE {} AND m.rowid > (SELECT coalesce(max(rowid), 0) FROM projection_messages) - {}",
                indexed_condition("m"),
                MESSAGE_SCAN_LIMIT
            ),
            "m.rowid",
        ),
    };
    let sql = format!(
        "SELECT m.id, m.thread_id, t.project_id,
                json_extract(m.payload_json, '$.role'),
                COALESCE(json_extract(m.payload_json, '$.text'), ''), m.at
         FROM {source} AND {ELIGIBLE} AND {REACHABLE}{filters}
         ORDER BY {order} DESC"
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(args))?;
    let mut hits = Vec::new();
    let mut seen = 0;
    while let Some(row) = rows.next()? {
        seen += 1;
        let hit = MessageHit {
            message_id: row.get(0)?,
            thread_id: row.get(1)?,
            project_id: row.get(2)?,
            source: row.get(3)?,
            text: row.get(4)?,
            created_at: row.get(5)?,
        };
        if accept(&hit) {
            hits.push(hit);
        }
        if hits.len() >= search.hit_limit || seen >= search.candidate_limit {
            break;
        }
    }
    Ok(hits)
}

/// What ranking reads of a thread besides its messages: how it has been opened, and when the user
/// last wrote in it (agent notices in the user role do not count).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadUse {
    pub thread_id: String,
    /// `opens` as stored (JSON), if the thread was ever opened.
    pub opens: Option<String>,
    pub latest_user_message_at: Option<String>,
}

impl Store {
    /// [`ThreadUse`] of each of `thread_ids`.
    pub fn thread_uses(&self, thread_ids: &[String]) -> Result<Vec<ThreadUse>> {
        self.read(|conn| {
            let mut statement = conn.prepare(
                "SELECT t.thread_id,
                        json_extract(t.payload_json, '$.opens'),
                        (SELECT json_extract(m.payload_json, '$.updatedAt')
                           FROM projection_messages AS m
                          WHERE m.thread_id = t.thread_id
                            AND json_extract(m.payload_json, '$.role') = 'user'
                            AND COALESCE(json_extract(m.payload_json, '$.createdBy'), 'user') = 'user'
                          ORDER BY json_extract(m.payload_json, '$.updatedAt') DESC, m.id DESC
                          LIMIT 1)
                   FROM projection_threads AS t
                  WHERE t.thread_id IN (SELECT value FROM json_each(?1))",
            )?;
            let rows = statement.query_map([serde_json::to_string(thread_ids)?], |row| {
                Ok(ThreadUse {
                    thread_id: row.get(0)?,
                    opens: row.get(1)?,
                    latest_user_message_at: row.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// The newest messages the search may reach that `accept` keeps, newest first, in one
    /// consistent read. Stops at `hit_limit` accepted hits or `candidate_limit` candidates.
    pub fn search_messages(
        &self,
        search: &MessageSearch,
        accept: impl FnMut(&MessageHit) -> bool,
    ) -> Result<Vec<MessageHit>> {
        self.read(|conn| {
            let tx = conn.transaction()?;
            read_hits(&tx, search, accept)
        })
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::params;
    use serde_json::json;

    use super::*;

    fn store() -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t3.sqlite")).unwrap();
        store
            .write(|c| {
                c.execute(
                    "INSERT INTO projection_projects VALUES ('p1', '2026-01-01T00:00:00.000Z', NULL, '{}')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        (store, dir)
    }

    fn thread(store: &Store, id: &str, lineage: serde_json::Value, archived: bool) {
        let payload = json!({"lineage": lineage}).to_string();
        store
            .write(|c| {
                c.execute(
                    "INSERT INTO projection_threads (thread_id, project_id, title, created_at, archived_at, projection_updated_at, payload_json)
                     VALUES (?1, 'p1', ?1, '2026-01-01T00:00:00.000Z', ?2, '2026-01-01T00:00:00.000Z', ?3)",
                    params![id, archived.then_some("2026-01-02T00:00:00.000Z"), payload],
                )?;
                Ok(())
            })
            .unwrap();
    }

    fn message(
        store: &Store,
        thread: &str,
        id: &str,
        role: &str,
        text: &str,
        extra: serde_json::Value,
    ) {
        let mut payload =
            json!({"role": role, "text": text, "streaming": false, "createdBy": role});
        for (key, value) in extra.as_object().unwrap() {
            payload[key] = value.clone();
        }
        let run = payload["runId"].as_str().map(str::to_owned);
        store
            .write(|c| {
                c.execute(
                    "INSERT INTO projection_messages (thread_id, id, run_id, kind, at, payload_json)
                     VALUES (?1, ?2, ?3, ?4, '2026-01-01T00:00:00.000Z', ?5)
                     ON CONFLICT(thread_id, id) DO UPDATE SET payload_json = excluded.payload_json",
                    params![thread, id, run, role, payload.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
    }

    fn found(store: &Store, fts: Option<&str>) -> Vec<String> {
        store
            .search_messages(
                &MessageSearch {
                    fts_match: fts.map(str::to_owned),
                    hit_limit: 100,
                    candidate_limit: 1000,
                    ..Default::default()
                },
                |_| true,
            )
            .unwrap()
            .into_iter()
            .map(|h| h.message_id)
            .collect()
    }

    #[test]
    fn finished_user_and_assistant_messages_are_found_newest_first() {
        let (store, _dir) = store();
        thread(&store, "t1", json!({}), false);
        message(&store, "t1", "m1", "user", "fix the sidebar", json!({}));
        message(
            &store,
            "t1",
            "m2",
            "assistant",
            "the sidebar is fixed",
            json!({}),
        );
        message(&store, "t1", "m3", "user", "unrelated", json!({}));
        assert_eq!(found(&store, Some("\"sidebar\"")), ["m2", "m1"]);
        // Case and accents are folded by the index.
        message(&store, "t1", "m4", "user", "Le Café ouvre", json!({}));
        assert_eq!(found(&store, Some("\"cafe\"")), ["m4"]);
        // Curly apostrophes are indexed straight.
        message(&store, "t1", "m5", "user", "it doesn’t work", json!({}));
        assert_eq!(found(&store, Some("\"doesn't\"")), ["m5"]);
    }

    #[test]
    fn a_message_is_indexed_when_it_settles_and_reindexed_when_it_changes() {
        let (store, _dir) = store();
        thread(&store, "t1", json!({}), false);
        message(
            &store,
            "t1",
            "m1",
            "assistant",
            "typing sidebar",
            json!({"streaming": true}),
        );
        assert!(found(&store, Some("\"sidebar\"")).is_empty());
        message(
            &store,
            "t1",
            "m1",
            "assistant",
            "typing sidebar done",
            json!({}),
        );
        assert_eq!(found(&store, Some("\"sidebar\"")), ["m1"]);
        message(
            &store,
            "t1",
            "m1",
            "assistant",
            "now about navigation",
            json!({}),
        );
        assert!(found(&store, Some("\"sidebar\"")).is_empty());
        assert_eq!(found(&store, Some("\"navigation\"")), ["m1"]);
    }

    #[test]
    fn notices_placeholders_subagents_archived_and_side_chats_are_left_out() {
        let (store, _dir) = store();
        thread(&store, "live", json!({}), false);
        thread(
            &store,
            "sub",
            json!({"relationshipToParent": "subagent"}),
            false,
        );
        thread(&store, "side", json!({"sideChat": true}), false);
        thread(&store, "old", json!({}), true);
        message(&store, "live", "ok", "user", "needle one", json!({}));
        message(
            &store,
            "live",
            "notice",
            "user",
            "needle notice",
            json!({"createdBy": "system"}),
        );
        message(&store, "live", "bare", "user", PLACEHOLDER, json!({}));
        message(&store, "live", "answer", "user", "needle answer", json!({}));
        store
            .write(|c| {
                c.execute(
                    "UPDATE projection_messages SET id = 'async-answer:1' WHERE id = 'answer'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        message(&store, "sub", "sub-1", "assistant", "needle sub", json!({}));
        message(&store, "side", "side-1", "user", "needle side", json!({}));
        message(&store, "old", "old-1", "user", "needle old", json!({}));
        assert_eq!(found(&store, Some("\"needle\"")), ["ok"]);
        // The scan path applies the same rules.
        assert_eq!(found(&store, None), ["ok"]);
    }

    #[test]
    fn rolled_back_and_never_started_cancelled_turns_are_left_out() {
        let (store, _dir) = store();
        thread(&store, "t1", json!({}), false);
        store
            .write(|c| {
                for (run, status) in [("r-back", "rolled_back"), ("r-cancel", "cancelled"), ("r-done", "completed")] {
                    c.execute(
                        "INSERT INTO projection_runs (thread_id, id, status, payload_json) VALUES ('t1', ?1, ?2, '{}')",
                        params![run, status],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        message(
            &store,
            "t1",
            "back",
            "user",
            "needle back",
            json!({"runId": "r-back"}),
        );
        message(
            &store,
            "t1",
            "cancelled",
            "user",
            "needle cancelled",
            json!({"runId": "r-cancel"}),
        );
        message(
            &store,
            "t1",
            "done",
            "user",
            "needle done",
            json!({"runId": "r-done"}),
        );
        assert_eq!(found(&store, Some("\"needle\"")), ["done"]);
    }

    #[test]
    fn project_scope_exclusions_and_limits_apply_before_the_hit_limit() {
        let (store, _dir) = store();
        thread(&store, "t1", json!({}), false);
        thread(&store, "t2", json!({}), false);
        for n in 0..5 {
            message(&store, "t1", &format!("a{n}"), "user", "needle", json!({}));
        }
        message(&store, "t2", "b0", "user", "needle", json!({}));
        let read = |search: MessageSearch| {
            store
                .search_messages(&search, |_| true)
                .unwrap()
                .into_iter()
                .map(|h| h.message_id)
                .collect::<Vec<_>>()
        };
        let base = MessageSearch {
            fts_match: Some("\"needle\"".into()),
            hit_limit: 100,
            candidate_limit: 1000,
            ..Default::default()
        };
        assert_eq!(
            read(MessageSearch {
                excluded_thread_ids: vec!["t2".into()],
                ..base.clone()
            })
            .len(),
            5
        );
        assert_eq!(
            read(MessageSearch {
                project_ids: Some(vec!["nope".into()]),
                ..base.clone()
            })
            .len(),
            0
        );
        assert_eq!(
            read(MessageSearch {
                project_ids: Some(vec!["p1".into()]),
                ..base.clone()
            })
            .len(),
            6
        );
        assert_eq!(
            read(MessageSearch {
                hit_limit: 2,
                ..base.clone()
            }),
            ["b0", "a4"]
        );
        assert_eq!(
            read(MessageSearch {
                candidate_limit: 1,
                ..base
            }),
            ["b0"]
        );
    }

    #[test]
    fn messages_stored_before_the_index_existed_are_backfilled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t3.sqlite");
        {
            // A database one migration behind: only the foundation.
            let mut conn = Connection::open(&path).unwrap();
            let sql = crate::schema::foundation_for_tests();
            conn.execute_batch(&sql).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute(
                "INSERT INTO projection_projects VALUES ('p1', '2026', NULL, '{}')",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO projection_threads (thread_id, project_id, title, created_at, projection_updated_at, payload_json) VALUES ('t1', 'p1', 't', '2026', '2026', '{}')", []).unwrap();
            conn.execute(
                "INSERT INTO projection_messages (thread_id, id, kind, payload_json) VALUES ('t1', 'm1', 'user', ?1)",
                [json!({"role": "user", "text": "old needle", "streaming": false}).to_string()],
            )
            .unwrap();
            let _ = &mut conn;
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(found(&store, Some("\"needle\"")), ["m1"]);
    }
}
