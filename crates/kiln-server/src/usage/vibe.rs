//! Mistral Vibe 3.2's unified recovery journal. Completion inputs record a
//! timestamp and per-request usage. Projection deltas carry the configured model.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use chrono::DateTime;
use kiln_protocol::usage::UsageTokenTotals;
use serde_json::Value;

use super::transcripts::{ModelQuality, Record, TimestampQuality, Transcript};

pub(super) const JOURNAL_ROOT: &str = "logs/session/unified";

pub(super) fn sessions(root: &Path) -> (Vec<PathBuf>, u64) {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            return (
                Vec::new(),
                u64::from(error.kind() != std::io::ErrorKind::NotFound),
            );
        }
    };
    let mut sessions = Vec::new();
    let mut unread = 0_u64;
    for entry in entries {
        match entry.and_then(|entry| Ok((entry.path(), entry.file_type()?))) {
            Ok((path, ty)) if ty.is_dir() => sessions.push(path),
            Ok(_) => {}
            Err(_) => unread = unread.saturating_add(1),
        }
    }
    sessions.sort();
    (sessions, unread)
}

pub(super) fn read(path: &Path) -> Option<Transcript> {
    let session = path.file_name()?.to_string_lossy();
    let mut journal = std::fs::read_dir(path.join("journal"))
        .ok()?
        .collect::<std::io::Result<Vec<_>>>()
        .ok()?;
    journal.sort_by_key(std::fs::DirEntry::file_name);
    let mut out = Transcript::default();
    let mut model = String::new();
    let mut sequence = 0_u64;
    let mut seen_actions = HashSet::new();
    for entry in journal
        .into_iter()
        .filter(|entry| entry.path().extension().is_some_and(|ex| ex == "jsonl"))
    {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            out.malformed = out.malformed.saturating_add(1);
            continue;
        };
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                out.malformed = out
                    .malformed
                    .saturating_add(u64::from(text.ends_with('\n') || !text.ends_with(line)));
                continue;
            };
            if let Some(next) = event["sequence"].as_u64() {
                if next > sequence.saturating_add(1) {
                    // A retained suffix cannot account for the requests pruned before it.
                    out.malformed = out.malformed.saturating_add(1);
                    model.clear();
                }
                sequence = next;
            }
            let payload = &event["payload"];
            match event["type"].as_str() {
                Some("projection_delta") => {
                    if let Some(current) =
                        payload["session_api"]["agent_config"]["completion"]["model"].as_str()
                    {
                        model = current.to_owned();
                    }
                }
                Some("core_input") => {
                    let input = &payload["input"];
                    let command = &input["command"];
                    if command["type"] != "completion_succeeded" {
                        continue;
                    }
                    let usage = &command["result"]["usage"];
                    if let Some(record) = completion(&session, &model, input, usage) {
                        if seen_actions.insert(record.dedupe_key.clone()) {
                            out.records.push(record);
                        }
                    } else {
                        out.malformed = out.malformed.saturating_add(1);
                    }
                }
                _ => {}
            }
        }
    }
    Some(out)
}

fn completion(session: &str, model: &str, input: &Value, usage: &Value) -> Option<Record> {
    let time = DateTime::from_timestamp_millis(input["determinism"]["time_unix_ms"].as_i64()?)?;
    let action = input["command"]["action_id"].as_str()?;
    if model.is_empty() || action.is_empty() {
        return None;
    }
    let cached = usage["cached_input_tokens"].as_u64().unwrap_or_default();
    let output = usage["output_tokens"].as_u64()?;
    let totals = UsageTokenTotals {
        uncached_input_tokens: usage["input_tokens"].as_u64()?.checked_sub(cached)?,
        cached_input_tokens: cached,
        cache_creation_tokens: usage["cache_write_tokens"].as_u64().unwrap_or_default(),
        output_tokens: output,
        reasoning_tokens: usage["reasoning_tokens"]
            .as_u64()
            .unwrap_or_default()
            .min(output),
    };
    Some(Record {
        at: time,
        model: model.to_owned(),
        totals,
        cache_write_1h: 0,
        session: session.to_owned(),
        aliases: Vec::new(),
        timestamp_quality: TimestampQuality::Request,
        model_quality: ModelQuality::Concrete,
        antigravity_model_id: 0,
        dedupe_key: Some(format!("{session}:{action}")),
    })
}
