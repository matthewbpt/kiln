//! Codex rollouts contain request ledger entries and legacy context snapshots.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use kiln_protocol::usage::UsageTokenTotals;
use serde_json::{Value, json};

use super::transcripts::{
    ModelQuality, Record, TimestampQuality, Transcript, being_written, instant,
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Counters([u64; 6]);

impl Counters {
    fn read(value: &Value) -> Option<Self> {
        let fields = value.as_object()?;
        let optional = |key| fields.get(key).map_or(Some(0), Value::as_u64);
        let input = fields.get("input_tokens")?.as_u64()?;
        let output = fields.get("output_tokens")?.as_u64()?;
        Self::validated([
            input,
            optional("cached_input_tokens")?,
            optional("cache_write_input_tokens")?,
            output,
            optional("reasoning_output_tokens")?,
            match fields.get("total_tokens") {
                Some(total) => total.as_u64()?,
                None => input.checked_add(output)?,
            },
        ])
    }

    fn validated(fields: [u64; 6]) -> Option<Self> {
        let [input, cached, written, output, reasoning, total] = fields;
        (cached.checked_add(written)? <= input
            && reasoning <= output
            && input.checked_add(output)? <= total)
            .then_some(Self(fields))
    }

    fn combine(self, other: Self, op: fn(u64, u64) -> Option<u64>) -> Option<Self> {
        let mut fields = self.0;
        for (field, other) in fields.iter_mut().zip(other.0) {
            *field = op(*field, other)?;
        }
        Self::validated(fields)
    }

    fn delta(self, previous: Self) -> Option<Self> {
        self.combine(previous, u64::checked_sub)
    }

    fn add(self, usage: Self) -> Option<Self> {
        self.combine(usage, u64::checked_add)
    }

    fn has_tokens(self) -> bool {
        let [input, _, _, output, _, _] = self.0;
        input != 0 || output != 0
    }

    fn is_request(self) -> bool {
        let [input, _, _, output, _, total] = self.0;
        input.checked_add(output) == Some(total)
    }

    fn lowered_from(self, previous: Self) -> bool {
        self.0
            .into_iter()
            .zip(previous.0)
            .any(|(new, old)| new < old)
    }

    fn totals(self) -> UsageTokenTotals {
        let [input, cached, written, output, reasoning, _] = self.0;
        UsageTokenTotals {
            uncached_input_tokens: input.saturating_sub(cached).saturating_sub(written),
            cached_input_tokens: cached,
            cache_creation_tokens: written,
            output_tokens: output,
            reasoning_tokens: reasoning,
        }
    }
}

struct Request {
    at: DateTime<Utc>,
    model: String,
    usage: Counters,
}

impl Request {
    fn record(self, session: &str, dedupe_key: Option<String>) -> Record {
        Record {
            at: self.at,
            model: self.model,
            totals: self.usage.totals(),
            session: session.to_owned(),
            dedupe_key,
            cache_write_1h: 0,
            aliases: Vec::new(),
            timestamp_quality: TimestampQuality::Request,
            model_quality: ModelQuality::Unknown,
            antigravity_model_id: 0,
        }
    }
}

#[derive(Default)]
struct Rollout {
    session: String,
    saw_meta: bool,
    model: String,
    copy_anchor: Option<DateTime<Utc>>,
    last: Option<Counters>,
    cumulative: Option<Counters>,
    cumulative_at: Option<DateTime<Utc>>,
    sequence_start: Option<(DateTime<Utc>, Counters)>,
    ledger_active: bool,
    pending: Vec<Request>,
    responses: HashSet<String>,
}

impl Rollout {
    fn read(&mut self, entry: &Value, transcript: &mut Transcript) {
        let payload = &entry["payload"];
        match entry["type"].as_str() {
            Some("session_meta") => {
                if !self.saw_meta && payload.is_object() {
                    self.saw_meta = true;
                    if let Some(id) = payload["id"]
                        .as_str()
                        .or_else(|| payload["session_id"].as_str())
                    {
                        self.session = id.to_owned();
                    }
                    if payload["forked_from_id"].is_string()
                        || payload["source"]["subagent"]["thread_spawn"]["parent_thread_id"]
                            .is_string()
                    {
                        self.copy_anchor = instant(&entry["timestamp"]);
                    }
                }
                return;
            }
            Some("turn_context") => {
                if payload.is_object() {
                    self.ledger_active = false;
                    if let Some(model) = payload["model"].as_str() {
                        self.model = model.to_owned();
                    }
                }
                return;
            }
            _ => {}
        }

        let Some(at) = instant(&entry["timestamp"]).filter(|_| !self.model.is_empty()) else {
            return;
        };
        if entry["type"] == "token_usage_record" {
            if let Some(usage) = Counters::read(&payload["usage"])
                && !self.is_copy(at)
            {
                self.read_request(at, usage, payload["response_id"].as_str(), transcript);
            }
        } else if payload["type"] == "token_count" && payload["info"].is_object() {
            self.read_snapshot(at, &payload["info"], transcript);
        }
    }

    fn is_copy(&mut self, at: DateTime<Utc>) -> bool {
        let Some(anchor) = self.copy_anchor else {
            return false;
        };
        if at.signed_duration_since(anchor) < chrono::TimeDelta::milliseconds(1000) {
            self.copy_anchor = Some(at);
            return true;
        }
        self.copy_anchor = None;
        self.last = None;
        false
    }

    fn date_baseline(&mut self, at: DateTime<Utc>) {
        self.cumulative_at = self.cumulative_at.max(Some(at));
    }

    fn rebase(&mut self, cumulative: Counters, at: DateTime<Utc>) {
        self.cumulative = Some(cumulative);
        self.date_baseline(at);
        self.pending.clear();
        if !cumulative.has_tokens() {
            self.sequence_start = None;
        }
    }

    fn read_request(
        &mut self,
        at: DateTime<Utc>,
        usage: Counters,
        response: Option<&str>,
        transcript: &mut Transcript,
    ) {
        let request = Request {
            at,
            model: self.model.clone(),
            usage,
        };
        let Some(response) = response.filter(|id| !id.is_empty()) else {
            self.ledger_active = false;
            self.pending.push(request);
            return;
        };
        let key = json!(["codex", self.session, response]).to_string();
        self.ledger_active = true;
        for pending in std::mem::take(&mut self.pending) {
            self.cumulative = self.cumulative.unwrap_or_default().add(pending.usage);
            self.date_baseline(pending.at);
            transcript.records.push(pending.record(&self.session, None));
        }
        if self.responses.insert(response.to_owned()) {
            self.cumulative = self.cumulative.unwrap_or_default().add(usage);
            self.date_baseline(at);
        }
        // Keep the key for copies of the same ledger in different rollout files.
        transcript
            .records
            .push(request.record(&self.session, Some(key)));
    }

    fn read_snapshot(&mut self, at: DateTime<Utc>, info: &Value, transcript: &mut Transcript) {
        let last = Counters::read(&info["last_token_usage"]);
        let raw_total = &info["total_token_usage"];
        let cumulative = Counters::read(raw_total);

        if self.is_copy(at) {
            if let Some(cumulative) = cumulative {
                self.rebase(cumulative, at);
            } else if raw_total.is_null()
                && let Some(last) = last.filter(|last| Some(*last) != self.last)
            {
                self.cumulative = self.cumulative.unwrap_or_default().add(last);
                self.date_baseline(at);
            }
            self.last = last;
            return;
        }

        if self.ledger_active {
            if let Some(cumulative) = cumulative {
                self.rebase(cumulative, at);
            }
            return;
        }

        let previous = self.cumulative;
        let previous_at = self.cumulative_at;
        let mut pending = Vec::new();
        // Keep valid totals even if the request paired with them is malformed.
        if let Some(cumulative) = cumulative {
            pending = std::mem::take(&mut self.pending);
            self.rebase(cumulative, at);
        }

        let Some(last) = last.filter(|_| raw_total.is_null() || cumulative.is_some()) else {
            transcript.malformed = transcript.malformed.saturating_add(1);
            return;
        };
        // Context estimates have no input or output components.
        if !last.has_tokens() {
            self.last = None;
            return;
        }
        if cumulative.is_some() && cumulative == previous {
            return;
        }
        if !last.is_request() {
            transcript.malformed = transcript.malformed.saturating_add(1);
            return;
        }

        let mut request = Request {
            at,
            model: self.model.clone(),
            usage: last,
        };
        if let Some(cumulative) = cumulative {
            let restarted = cumulative == last;
            if restarted && self.sequence_start == Some((at, last)) {
                self.cumulative = previous;
                self.cumulative_at = previous_at;
                return;
            }
            let lowered = previous.is_some_and(|previous| cumulative.lowered_from(previous));
            let rewound = lowered && previous_at.is_some_and(|previous_at| at > previous_at);
            let reconciled = if let Some(previous) = previous.filter(|_| !rewound) {
                cumulative.delta(previous) == Some(last)
            } else {
                cumulative.delta(last).is_some()
            };
            if !restarted && !reconciled {
                let pending_sum = pending
                    .iter()
                    .try_fold(Counters::default(), |sum, request| sum.add(request.usage));
                let remainder = pending.last().and_then(|request| request.usage.delta(last));
                if let Some(remainder) = remainder
                    && let Some(pending_sum) = pending_sum
                    && previous.and_then(|previous| cumulative.delta(previous)) == Some(pending_sum)
                {
                    let final_request = pending.last_mut().expect("reconciled final request");
                    request.at = final_request.at;
                    request.model.clone_from(&final_request.model);
                    final_request.usage = remainder;
                    transcript.records.extend(
                        pending
                            .into_iter()
                            .filter(|request| request.usage.has_tokens())
                            .map(|request| request.record(&self.session, None)),
                    );
                } else {
                    if previous_at.is_some_and(|previous_at| {
                        at < previous_at
                            || (at == previous_at && lowered && cumulative.has_tokens())
                    }) {
                        self.cumulative = previous;
                        self.pending = pending;
                    }
                    transcript.malformed = transcript.malformed.saturating_add(1);
                    return;
                }
            } else {
                let original = pending.last().filter(|request| request.usage == last);
                if let Some(original) = original {
                    request.at = original.at;
                    request.model.clone_from(&original.model);
                }
                if !restarted && rewound {
                    transcript.malformed = transcript.malformed.saturating_add(
                        pending
                            .len()
                            .saturating_sub(usize::from(original.is_some()))
                            as u64,
                    );
                }
            }
            if restarted {
                self.sequence_start = Some((at, last));
            }
        } else {
            if self.last == Some(last) {
                return;
            }
            let Some(advanced) = previous.unwrap_or_default().add(last) else {
                transcript.malformed = transcript.malformed.saturating_add(1);
                return;
            };
            self.cumulative = Some(advanced);
            self.date_baseline(at);
        }

        self.last = Some(last);
        transcript.records.push(request.record(&self.session, None));
    }
}

pub(super) fn read(text: &str, session: String) -> Transcript {
    let mut transcript = Transcript::default();
    let mut rollout = Rollout {
        session,
        ..Rollout::default()
    };
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(entry) => rollout.read(&entry, &mut transcript),
            Err(_) if !being_written(text, line) => {
                transcript.malformed = transcript.malformed.saturating_add(1)
            }
            Err(_) => {}
        }
    }
    // Moved rollouts can be scanned from multiple directories. Number equal events within
    // each file so a pair of genuine requests with identical counts still contributes twice.
    let mut occurrences = HashMap::<String, u64>::new();
    for record in &mut transcript.records {
        if record.dedupe_key.is_none() {
            let key = json!([
                "codex-snapshot",
                record.session,
                record.at.timestamp_millis(),
                record.model,
                record.totals,
            ])
            .to_string();
            let occurrence = occurrences.entry(key.clone()).or_default();
            *occurrence = occurrence.saturating_add(1);
            record.dedupe_key = Some(format!("{key}:{occurrence}"));
        }
    }
    transcript
}
