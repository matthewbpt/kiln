//! Read-only Antigravity conversation SQLite reader. Field numbers follow T3's
//! antigravityUsageReader.ts, which decodes only the metadata needed for usage.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use kiln_protocol::usage::UsageTokenTotals;
use rusqlite::{Connection, OpenFlags};

use super::transcripts::{ModelQuality, Record, TimestampQuality, Transcript};

pub(super) fn roots(
    default: &Path,
    configured: Option<&str>,
    gemini: Option<&str>,
    home: Option<&str>,
) -> Vec<PathBuf> {
    let expand = |path: &str| PathBuf::from(crate::provider_settings::expand_home(path));
    let mut roots: Vec<_> = configured
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(expand)
        .collect();
    if roots.is_empty() {
        if let Some(home) = home {
            roots.push(Path::new(home).join(".gemini/antigravity"));
        } else {
            roots.push(default.to_owned());
        }
        if let Some(gemini) = roots[0]
            .parent()
            .and_then(|p| {
                if p.ends_with("antigravity") {
                    p.parent()
                } else {
                    Some(p)
                }
            })
            .map(Path::to_owned)
        {
            roots.extend(
                [
                    "antigravity-cli",
                    "antigravity-ide",
                    "antigravity-backup",
                    "antigravity-acp",
                ]
                .map(|name| gemini.join(name)),
            );
            if let Some(home) = gemini.parent() {
                roots.push(home.join(".config/antigravity"));
            }
        }
    }
    if let Some(gemini) = gemini {
        roots.push(expand(gemini).join("antigravity-acp"));
    }
    roots
        .into_iter()
        .map(|root| {
            let nested = root.join("conversations");
            if nested.is_dir() { nested } else { root }
        })
        .collect()
}

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

#[derive(Default)]
struct Fields<'a>(Vec<(u64, Field<'a>)>);

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (byte, remainder) = bytes.split_first()?;
        *bytes = remainder;
        if shift == 63 && *byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Some(value);
        }
    }
    None
}

impl<'a> Fields<'a> {
    fn parse(mut bytes: &'a [u8], wanted: &[u64]) -> Option<Self> {
        let mut fields = Vec::new();
        while !bytes.is_empty() {
            let tag = varint(&mut bytes)?;
            let number = tag >> 3;
            if number == 0 {
                return None;
            }
            let field = match tag & 7 {
                0 => Field::Number(varint(&mut bytes)?),
                2 => {
                    let len = usize::try_from(varint(&mut bytes)?).ok()?;
                    let (value, rest) = bytes.split_at_checked(len)?;
                    bytes = rest;
                    Field::Bytes(value)
                }
                1 | 5 => {
                    bytes = bytes.get(if tag & 7 == 1 { 8 } else { 4 }..)?;
                    continue;
                }
                _ => return None,
            };
            if wanted.contains(&number) {
                fields.push((number, field));
            }
        }
        Some(Self(fields))
    }

    fn number(&self, key: u64) -> u64 {
        self.0
            .iter()
            .find_map(|(n, field)| match field {
                Field::Number(value) if *n == key => Some(*value),
                _ => None,
            })
            .filter(|value| *value <= 9_007_199_254_740_991)
            .unwrap_or_default()
    }

    fn blobs(&self, key: u64) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.0.iter().filter_map(move |(n, field)| match field {
            Field::Bytes(value) if *n == key => Some(*value),
            _ => None,
        })
    }

    fn nested(&self, key: u64, wanted: &[u64]) -> Option<Self> {
        Self::parse(self.blobs(key).next().unwrap_or_default(), wanted)
    }

    fn text(&self, key: u64) -> Option<&'a str> {
        Some(
            std::str::from_utf8(self.blobs(key).next().unwrap_or_default())
                .ok()?
                .trim(),
        )
    }

    fn timestamp(&self) -> Option<DateTime<Utc>> {
        let seconds = self.number(1);
        (seconds > 0)
            .then(|| {
                DateTime::from_timestamp(seconds as i64, (self.number(2) % 1_000_000_000) as u32)
            })
            .flatten()
    }
}

struct Metadata {
    model: String,
    model_id: u64,
    time: Option<DateTime<Utc>>,
    usages: Vec<Request>,
}

struct Request {
    id: u64,
    totals: UsageTokenTotals,
    keys: Vec<String>,
}

fn model_name(name: &str) -> String {
    let mut normalized = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    if let Some((base, effort)) = normalized
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once("-("))
    {
        normalized = format!("{base}-{effort}");
    }
    if let Some(claude) = normalized.strip_prefix("claude-") {
        if let Some((version, family)) = claude.split_once('-')
            && version.starts_with(|c: char| c.is_ascii_digit())
            && ["sonnet", "opus", "haiku"]
                .iter()
                .any(|prefix| family.starts_with(prefix))
        {
            let (family, suffix) = family.split_once('-').unwrap_or((family, ""));
            normalized = format!(
                "claude-{family}-{version}{}",
                if suffix.is_empty() {
                    String::new()
                } else {
                    format!("-{suffix}")
                }
            );
        }
        normalized = normalized.replace('.', "-");
    }
    normalized
}

fn concrete(model: &str) -> bool {
    if matches!(
        model,
        "gemini-3-flash-agent"
            | "gemini-3-flash-agent-a"
            | "gemini-3-flash-agent-b"
            | "gemini-3-flash-a"
            | "gemini-3-flash-b"
    ) {
        return false;
    }
    ["gemini-", "claude-sonnet-", "claude-opus-", "claude-haiku-"]
        .iter()
        .any(|prefix| {
            model
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with(|c: char| c.is_ascii_digit()))
        })
        || model.starts_with("gpt-")
}

fn request(bytes: &[u8]) -> Option<Request> {
    let data = Fields::parse(bytes, &[1, 2, 3, 4, 5, 7, 9, 10, 11, 12])?;
    let output = data
        .number(3)
        .max(data.number(9).saturating_add(data.number(10)));
    let mut keys = Vec::new();
    for field in [11, 12, 7] {
        let id = data.text(field)?;
        if !id.is_empty() {
            keys.push(format!("{field}:{id}"));
        }
    }
    Some(Request {
        id: data.number(1),
        totals: UsageTokenTotals {
            uncached_input_tokens: data.number(2),
            cached_input_tokens: data.number(5),
            cache_creation_tokens: data.number(4),
            output_tokens: output,
            reasoning_tokens: output.min(data.number(9)),
        },
        keys,
    })
}

fn metadata(bytes: &[u8], step: bool) -> Option<Metadata> {
    let (data, model, names, model_id, primary, retry, time);
    if step {
        data = Fields::parse(bytes, &[1, 8, 9, 24, 28])?;
        model = data.nested(24, &[1, 8, 12])?;
        names = [model.text(12)?, model.text(8)?];
        model_id = model.number(1);
        (primary, retry) = (9, 28);
        time = data
            .nested(8, &[1, 2])?
            .timestamp()
            .or(data.nested(1, &[1, 2])?.timestamp());
    } else {
        let wrapper = Fields::parse(bytes, &[1])?;
        data = Fields::parse(wrapper.blobs(1).next()?, &[3, 4, 9, 17, 19, 21])?;
        names = [data.text(19)?, data.text(21)?];
        model_id = data.number(3);
        (primary, retry) = (4, 17);
        time = data.nested(9, &[4])?.nested(4, &[1, 2])?.timestamp();
    }
    let names = names.map(model_name);
    let name = names.iter().find(|name| concrete(name)).or_else(|| {
        names.iter().find(|name| {
            !name.is_empty() && !name.starts_with("model_") && !name.starts_with("model-")
        })
    });
    let mut usages = Vec::new();
    if let Some(bytes) = data.blobs(primary).next() {
        usages.push(request(bytes)?);
    }
    let model_id = if model_id > 0 {
        model_id
    } else {
        usages.first().map_or(0, |usage| usage.id)
    };
    for bytes in data.blobs(retry) {
        if let Some(usage) = Fields::parse(bytes, &[2])?.blobs(2).next() {
            usages.push(request(usage)?);
        }
    }
    Some(Metadata {
        model: name.cloned().unwrap_or_default(),
        model_id,
        time,
        usages,
    })
}

fn rows(
    db: &Connection,
    sql: &str,
    step: bool,
    malformed: &mut u64,
) -> Option<Vec<(i64, Metadata)>> {
    let mut statement = db.prepare(sql).ok()?;
    let mut rows = statement.query([]).ok()?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next().ok()? {
        let bytes = row.get_ref(1).ok()?;
        if step && matches!(bytes, rusqlite::types::ValueRef::Null) {
            continue;
        }
        if let (Ok(index), Some(entry)) = (
            row.get(0),
            bytes.as_blob().ok().and_then(|bytes| metadata(bytes, step)),
        ) {
            entries.push((index, entry));
        } else {
            *malformed = (*malformed).saturating_add(1);
        }
    }
    Some(entries)
}

pub(super) fn read(path: &Path) -> Option<Transcript> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    db.busy_timeout(Duration::from_millis(100)).ok()?;
    db.execute_batch("BEGIN").ok()?;
    let mut tables = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .ok()?;
    let tables = tables
        .query_map([], |row| row.get::<_, String>(0))
        .ok()?
        .collect::<rusqlite::Result<std::collections::HashSet<_>>>()
        .ok()?;
    let mut transcript = Transcript::default();
    let generations = if tables.contains("gen_metadata") {
        rows(
            &db,
            "SELECT idx, data FROM gen_metadata ORDER BY idx",
            false,
            &mut transcript.malformed,
        )?
    } else {
        Vec::new()
    };
    let steps = if tables.contains("steps") {
        rows(
            &db,
            "SELECT idx, metadata FROM steps ORDER BY idx",
            true,
            &mut transcript.malformed,
        )?
    } else {
        Vec::new()
    };
    let mut fallback = None;
    if tables.contains("trajectory_metadata_blob") {
        let mut statement = db
            .prepare("SELECT data FROM trajectory_metadata_blob")
            .ok()?;
        let mut rows = statement.query([]).ok()?;
        while let Some(row) = rows.next().ok()? {
            let blob = row.get_ref(0).ok()?;
            if let Some(fields) = blob
                .as_blob()
                .ok()
                .and_then(|bytes| Fields::parse(bytes, &[2]))
                .and_then(|fields| fields.nested(2, &[1, 2]))
            {
                fallback = fields.timestamp().or(fallback);
            } else {
                transcript.malformed = transcript.malformed.saturating_add(1);
            }
        }
    }
    let trajectory_time = fallback;
    let fallback = trajectory_time
        .or_else(|| {
            std::fs::metadata(path)
                .ok()?
                .modified()
                .ok()
                .map(DateTime::<Utc>::from)
        })
        .unwrap_or_else(|| SystemTime::UNIX_EPOCH.into());
    let session = path.file_stem()?.to_string_lossy();
    let by_index: std::collections::HashMap<_, _> = generations
        .iter()
        .map(|(idx, entry)| (*idx, entry))
        .collect();
    for (_, entry) in steps
        .iter()
        .chain(&generations)
        .filter(|(_, entry)| entry.model_id > 0 && concrete(&entry.model))
    {
        transcript
            .antigravity_models
            .remember(entry.model_id, Some(&entry.model));
    }
    for (kind, entries) in [("step", &steps), ("generation", &generations)] {
        for (index, (idx, entry)) in entries.iter().enumerate() {
            for (usage_index, usage) in entry
                .usages
                .iter()
                .enumerate()
                .filter(|(_, usage)| usage.totals.processed() > 0)
            {
                let id = if usage.id > 0 {
                    usage.id
                } else {
                    entry.model_id
                };
                let matching_model = |entry: &&Metadata| {
                    (entry.model_id == id || id == 0) && !entry.model.is_empty()
                };
                let name = [Some(entry), by_index.get(idx).copied()]
                    .into_iter()
                    .flatten()
                    .find(matching_model)
                    .map(|entry| entry.model.as_str());
                let model = name.unwrap_or_default().to_owned();
                let model_quality = if concrete(&model) {
                    ModelQuality::Concrete
                } else {
                    ModelQuality::Named
                };
                let dedupe_key = usage
                    .keys
                    .first()
                    .cloned()
                    .unwrap_or_else(|| format!("{session}:{kind}:{index}:{usage_index}"));
                transcript.records.push(Record {
                    at: entry.time.unwrap_or(fallback),
                    model,
                    totals: usage.totals,
                    cache_write_1h: 0,
                    session: session.to_string(),
                    dedupe_key: Some(dedupe_key),
                    aliases: usage.keys.iter().skip(1).cloned().collect(),
                    timestamp_quality: if entry.time.is_some() {
                        TimestampQuality::Request
                    } else if trajectory_time.is_some() {
                        TimestampQuality::Conversation
                    } else {
                        TimestampQuality::File
                    },
                    model_quality,
                    antigravity_model_id: id,
                });
            }
        }
    }
    Some(transcript)
}

/// Names learned across all databases in this refresh. A conflict leaves the ID ambiguous.
#[derive(Debug, Default)]
pub(super) struct ModelNames(HashMap<u64, Option<String>>);

impl ModelNames {
    fn remember(&mut self, id: u64, candidate: Option<&str>) {
        self.0
            .entry(id)
            .and_modify(|previous| match (previous.as_deref(), candidate) {
                (Some(previous_name), Some(candidate))
                    if rate_model(previous_name) == rate_model(candidate) => {}
                _ => *previous = None,
            })
            .or_insert_with(|| candidate.map(str::to_owned));
    }

    pub(super) fn absorb(&mut self, file: &Self) {
        for (&id, name) in &file.0 {
            self.remember(id, name.as_deref());
        }
    }

    pub(super) fn resolve(&self, record: &mut Record) {
        if record.model_quality == ModelQuality::Concrete {
            return;
        }
        let id = record.antigravity_model_id;
        let (model, quality) = match self.0.get(&id) {
            Some(Some(name)) => (Some(name.as_str()), ModelQuality::Learned),
            Some(None) => (None, record.model_quality),
            None => (fallback_model(id), ModelQuality::Offline),
        };
        if let Some(model) = model {
            record.model = model.to_owned();
            record.model_quality = quality;
        } else if record.model.is_empty() {
            record.model = if id == 0 {
                "antigravity-unknown".into()
            } else {
                format!("antigravity-model-{id}")
            };
            record.model_quality = ModelQuality::Unknown;
        }
    }
}

pub(super) fn rate_model(model: &str) -> &str {
    match model {
        "gemini-3-flash-agent"
        | "gemini-3-flash-agent-a"
        | "gemini-3-flash-agent-b"
        | "gemini-3-flash-a"
        | "gemini-3-flash-b" => "gemini-3.5-flash",
        "gemini-3.7-flash-safety-le" => "gemini-3.7-flash",
        "gemini-pro-orchestrator-neon" => "gemini-4-neon",
        "gemini-pro-orchestrator-argon" | "gemini-pro-orchestrator-g1-pro" => "gemini-4-argon",
        "gemini-pro-orchestrator" => "gemini-4-carbon",
        _ => {
            let base = [
                "-extra-low",
                "-low",
                "-medium",
                "-high",
                "-tiered",
                "-control",
                "-thinking",
                "-agent",
                "-orchestrator",
                "-trial",
                "-n",
                "-r",
            ]
            .iter()
            .find_map(|suffix| model.strip_suffix(suffix))
            .unwrap_or(model);
            if base == "gemini-3-flash" {
                "gemini-3-flash-preview"
            } else {
                base
            }
        }
    }
}

fn fallback_model(id: u64) -> Option<&'static str> {
    Some(match id {
        246 => "gemini-2.5-pro",
        312 => "gemini-2.5-flash",
        313 | 329 => "gemini-2.5-flash-thinking",
        330 => "gemini-2.5-flash-lite",
        281 | 282 => "claude-sonnet-4",
        290 | 291 => "claude-opus-4",
        333 | 334 => "claude-sonnet-4-5",
        340 | 341 => "claude-haiku-4-5",
        342 => "gpt-oss-120b-medium",
        1026 => "claude-opus-4-6",
        1035 => "claude-sonnet-4-6",
        1016 | 1036 | 1037 => "gemini-3.1-pro",
        1018 | 1084 | 1047 => "gemini-3-flash-preview",
        1020 => "gemini-3.5-flash-medium",
        1021 => "gemini-3.1-flash-image",
        1050 => "gemini-3.1-flash-lite",
        1071 => "gemini-3.6-flash-high",
        1072 => "gemini-3.6-flash-medium",
        1073 => "gemini-3.6-flash-low",
        1132 | 1133 => "gemini-3.5-flash-high",
        1187 => "gemini-3.5-flash-extra-low",
        1196 | 1266 => "gemini-3.6-flash",
        1298 => "gemini-3.7-flash-high",
        1299 => "gemini-3.7-flash-medium",
        1300 => "gemini-3.7-flash-low",
        1301 => "gemini-3.7-flash-tiered",
        1318 => "gemini-3.8-flash-high",
        1319 => "gemini-3.8-flash-medium",
        1320 => "gemini-3.8-flash-low",
        1322 => "gemini-3.8-flash-tiered",
        1402 => "claude-opus-5-5",
        1417..=1419 => "gemini-4-argon",
        1427 | 1437 => "gemini-4-carbon",
        1525..=1527 => "gemini-4-hydrogen",
        1532 | 1533 => "gemini-4-neon",
        1537 => "gemini-pro-orchestrator-neon",
        1667 => "gemini-pro-orchestrator",
        1669 => "gemini-4-hydrogen-orchestrator",
        1681 => "gemini-pro-orchestrator-argon",
        _ => return None,
    })
}
