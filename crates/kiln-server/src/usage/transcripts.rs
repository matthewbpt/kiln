//! The agents' transcripts as usage records. A file is parsed once and kept until it changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use kiln_protocol::usage::{UsageProviderKind, UsageTokenTotals};
use serde_json::Value;

/// One request's usage.
#[derive(Clone, Debug)]
pub(super) struct Record {
    pub at: DateTime<Utc>,
    pub model: String,
    pub totals: UsageTokenTotals,
    pub cache_write_1h: u64,
    pub session: String,
    /// Names the billed message, which may be written several times over.
    pub dedupe_key: Option<String>,
    pub aliases: Vec<String>,
    pub model_quality: ModelQuality,
    pub timestamp_quality: TimestampQuality,
    pub antigravity_model_id: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ModelQuality {
    #[default]
    Unknown,
    Named,
    Offline,
    Learned,
    Concrete,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TimestampQuality {
    #[default]
    File,
    Conversation,
    Request,
}

impl Record {
    /// Copies of one message can be partial: each token count is the largest seen. The first copy
    /// keeps its time, model and session, so it stays in its bucket.
    pub(super) fn absorb(&mut self, copy: &Record) {
        if copy.model_quality > self.model_quality {
            self.model.clone_from(&copy.model);
            self.model_quality = copy.model_quality;
        }
        if copy.timestamp_quality > self.timestamp_quality
            || (copy.timestamp_quality > TimestampQuality::File
                && copy.timestamp_quality == self.timestamp_quality
                && copy.at < self.at)
        {
            self.at = copy.at;
            self.timestamp_quality = copy.timestamp_quality;
        }
        let (a, b) = (&mut self.totals, &copy.totals);
        a.uncached_input_tokens = a.uncached_input_tokens.max(b.uncached_input_tokens);
        a.cached_input_tokens = a.cached_input_tokens.max(b.cached_input_tokens);
        a.cache_creation_tokens = a.cache_creation_tokens.max(b.cache_creation_tokens);
        a.output_tokens = a.output_tokens.max(b.output_tokens);
        a.reasoning_tokens = a.reasoning_tokens.max(b.reasoning_tokens);
        self.cache_write_1h = self.cache_write_1h.max(copy.cache_write_1h);
    }
}

#[derive(Debug, Default)]
pub(super) struct Transcript {
    pub records: Vec<Record>,
    pub malformed: u64,
    pub antigravity_models: super::antigravity::ModelNames,
}

/// A transcript as read from a file of this size and modification time.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            size: metadata.len(),
            modified: metadata.modified().ok()?,
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

type Stamp = (FileStamp, Option<FileStamp>);
type Parsed = (Stamp, Arc<Transcript>);

/// Parsed transcripts by path.
#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<(UsageProviderKind, PathBuf), Parsed>>);

impl Cache {
    /// `None` when the file cannot be read.
    pub(super) fn read(&self, path: &Path, provider: UsageProviderKind) -> Option<Arc<Transcript>> {
        let stamp = || {
            let file = FileStamp::read(path)?;
            let wal = if provider == UsageProviderKind::Antigravity {
                let mut name = path.as_os_str().to_os_string();
                name.push("-wal");
                FileStamp::read(Path::new(&name))
            } else {
                None
            };
            Some((file, wal))
        };
        let before = stamp()?;
        let key = (provider, path.to_path_buf());
        let held = self.0.lock().expect("transcript cache").get(&key).cloned();
        if let Some((held_stamp, transcript)) = held
            && held_stamp == before
        {
            return Some(transcript);
        }
        let transcript = Arc::new(if provider == UsageProviderKind::Antigravity {
            super::antigravity::read(path)?
        } else {
            read_jsonl(path, provider)?
        });
        if transcript.malformed == 0 && stamp().as_ref() == Some(&before) {
            self.0
                .lock()
                .expect("transcript cache")
                .insert(key, (before, transcript.clone()));
        }
        Some(transcript)
    }
}

fn read_jsonl(path: &Path, provider: UsageProviderKind) -> Option<Transcript> {
    // As T3: a stray byte spoils its line, not the file.
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let session = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    Some(match provider {
        UsageProviderKind::Codex => codex(&text, session),
        _ => claude(&text, &session),
    })
}

pub(super) fn instant(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

/// A last line with no newline may still be being written.
fn being_written(text: &str, line: &str) -> bool {
    !text.ends_with('\n') && text.ends_with(line)
}

/// Assistant messages carry `message.usage`, repeated on one line per content block.
fn claude(text: &str, file: &str) -> Transcript {
    let mut transcript = Transcript::default();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            transcript.malformed = transcript
                .malformed
                .saturating_add(u64::from(!being_written(text, line)));
            continue;
        };
        let message = &entry["message"];
        if entry["type"] != "assistant" || !message["usage"].is_object() {
            continue;
        }
        let model = message["model"].as_str().unwrap_or_default();
        if model.is_empty() || model == "<synthetic>" {
            continue;
        }
        let Some(at) = instant(&entry["timestamp"]) else {
            continue;
        };
        let usage = &message["usage"];
        let (id, request) = (message["id"].as_str(), entry["requestId"].as_str());
        transcript.records.push(Record {
            at,
            model: model.to_owned(),
            totals: UsageTokenTotals {
                uncached_input_tokens: count(&usage["input_tokens"]),
                cached_input_tokens: count(&usage["cache_read_input_tokens"]),
                cache_creation_tokens: count(&usage["cache_creation_input_tokens"]),
                output_tokens: count(&usage["output_tokens"]),
                // Anthropic folds thinking into output.
                reasoning_tokens: 0,
            },
            cache_write_1h: count(&usage["cache_creation"]["ephemeral_1h_input_tokens"]),
            session: entry["sessionId"].as_str().unwrap_or(file).to_owned(),
            aliases: Vec::new(),
            timestamp_quality: TimestampQuality::File,
            model_quality: ModelQuality::Unknown,
            antigravity_model_id: 0,
            dedupe_key: (id.is_some() || request.is_some())
                .then(|| format!("{}:{}", id.unwrap_or_default(), request.unwrap_or_default())),
        });
    }
    transcript
}

/// `turn_context` names the model; each `token_count` event reports a request's
/// `last_token_usage` (input includes the cached part; reasoning is part of output).
fn codex(text: &str, mut session: String) -> Transcript {
    let mut transcript = Transcript::default();
    let mut model = String::new();
    let mut named = false;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            transcript.malformed = transcript
                .malformed
                .saturating_add(u64::from(!being_written(text, line)));
            continue;
        };
        let payload = &entry["payload"];
        match entry["type"].as_str() {
            Some("session_meta") if !named => {
                if let Some(id) = payload["id"].as_str() {
                    session = id.to_owned();
                    named = true;
                }
            }
            Some("turn_context") => {
                if let Some(name) = payload["model"].as_str() {
                    model = name.to_owned();
                }
            }
            Some("event_msg") if payload["type"] == "token_count" => {
                let last = &payload["info"]["last_token_usage"];
                let (Some(at), true) = (instant(&entry["timestamp"]), last.is_object()) else {
                    continue;
                };
                let input = count(&last["input_tokens"]);
                let cached = count(&last["cached_input_tokens"]);
                let written = count(&last["cache_write_input_tokens"]);
                transcript.records.push(Record {
                    at,
                    model: if model.is_empty() {
                        "unknown".into()
                    } else {
                        model.clone()
                    },
                    totals: UsageTokenTotals {
                        uncached_input_tokens: input.saturating_sub(cached.saturating_add(written)),
                        cached_input_tokens: cached,
                        cache_creation_tokens: written,
                        output_tokens: count(&last["output_tokens"]),
                        reasoning_tokens: count(&last["reasoning_output_tokens"]),
                    },
                    cache_write_1h: 0,
                    session: session.clone(),
                    aliases: Vec::new(),
                    timestamp_quality: TimestampQuality::File,
                    model_quality: ModelQuality::Unknown,
                    antigravity_model_id: 0,
                    dedupe_key: None,
                });
            }
            _ => {}
        }
    }
    transcript
}
