//! Codex rate limits → usage windows (`codexUsageLimits.ts`: `codexRateLimitsToWindows`).

use serde_json::Value;

use crate::events::{UsageWindow, UsageWindowKind};

const SESSION_MINS: u64 = 5 * 60;
const WEEK_MINS: u64 = 7 * 24 * 60;
const MONTH_MINS: u64 = 30 * 24 * 60;

/// The windows a `RateLimitSnapshot` (`account/rateLimits/updated.rateLimits`) describes.
/// `primary` / `secondary` are positions: without a window length, paid plans use 5-hour /
/// weekly windows and Free/Go plans monthly.
pub fn usage_windows(snapshot: &Value) -> Vec<UsageWindow> {
    // Model-specific limits stay out of the main allowance rows; older CLIs omit limit ids.
    if let Some(limit_id) = snapshot["limitId"].as_str()
        && limit_id != "codex"
    {
        return Vec::new();
    }
    let monthly_plan = matches!(snapshot["planType"].as_str(), Some("free" | "go"));
    let mut windows = Vec::new();
    for (id, fallback) in [
        (
            "primary",
            if monthly_plan {
                MONTH_MINS
            } else {
                SESSION_MINS
            },
        ),
        ("secondary", WEEK_MINS),
    ] {
        let window = &snapshot[id];
        let Some(used) = window["usedPercent"].as_f64().filter(|p| p.is_finite()) else {
            continue;
        };
        let minutes = window["windowDurationMins"].as_u64().unwrap_or(fallback);
        let kind = kind_for(minutes);
        windows.push(UsageWindow {
            id: id.to_string(),
            kind,
            label: label_for(kind).to_string(),
            used_percent: used.clamp(0.0, 100.0),
            resets_at_epoch_secs: window["resetsAt"].as_i64().filter(|t| *t > 0),
            window_duration_mins: Some(minutes),
        });
    }
    let individual = &snapshot["individualLimit"];
    if let Some(remaining) = individual["remainingPercent"]
        .as_f64()
        .filter(|p| p.is_finite())
    {
        windows.push(UsageWindow {
            id: "individual".into(),
            kind: UsageWindowKind::Monthly,
            label: "Monthly credit limit".into(),
            used_percent: (100.0 - remaining).clamp(0.0, 100.0),
            resets_at_epoch_secs: individual["resetsAt"].as_i64().filter(|t| *t > 0),
            window_duration_mins: None,
        });
    }
    windows
}

fn kind_for(minutes: u64) -> UsageWindowKind {
    if minutes >= MONTH_MINS {
        UsageWindowKind::Monthly
    } else if minutes >= WEEK_MINS {
        UsageWindowKind::Weekly
    } else {
        UsageWindowKind::Session
    }
}

fn label_for(kind: UsageWindowKind) -> &'static str {
    match kind {
        UsageWindowKind::Session => "Session",
        UsageWindowKind::Weekly => "Weekly",
        _ => "Monthly",
    }
}

/// The app-server reports cumulative usage per thread. Keep the baseline across turns
/// and add only the increments attributed to the active native turn.
#[derive(Default)]
pub(super) struct TurnUsage {
    baseline: Option<Tokens>,
    turn: Tokens,
    pub has_subagents: bool,
    model: Option<String>,
}

#[derive(Clone, Copy, Default)]
struct Tokens {
    input: u64,
    cached: u64,
    cache_creation: Option<u64>,
    output: u64,
    reasoning: u64,
}

impl Tokens {
    fn read(value: &Value) -> Self {
        Self {
            input: value["inputTokens"].as_u64().unwrap_or_default(),
            cached: value["cachedInputTokens"].as_u64().unwrap_or_default(),
            cache_creation: value["cacheWriteInputTokens"].as_u64(),
            output: value["outputTokens"].as_u64().unwrap_or_default(),
            reasoning: value["reasoningOutputTokens"].as_u64().unwrap_or_default(),
        }
    }

    fn since(self, before: Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_sub(before.input)?,
            cached: self.cached.checked_sub(before.cached)?,
            cache_creation: self
                .cache_creation
                .zip(before.cache_creation)
                .and_then(|(current, previous)| current.checked_sub(previous)),
            output: self.output.checked_sub(before.output)?,
            reasoning: self.reasoning.checked_sub(before.reasoning)?,
        })
    }

    fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.cached = self.cached.saturating_add(other.cached);
        self.output = self.output.saturating_add(other.output);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
        self.cache_creation = self
            .cache_creation
            .zip(other.cache_creation)
            .map(|(total, next)| total.saturating_add(next));
    }
}

impl TurnUsage {
    pub fn start(&mut self) {
        self.turn = Tokens {
            cache_creation: Some(0),
            ..Tokens::default()
        };
        self.has_subagents = false;
    }

    pub fn notify(&mut self, method: &str, params: &Value, active_turn: Option<&str>) {
        match method {
            "thread/settings/updated" => self.report_model(&params["threadSettings"]["model"]),
            "model/rerouted" => self.report_model(&params["toModel"]),
            "thread/tokenUsage/updated" => {
                let report = &params["tokenUsage"];
                let current = Tokens::read(&report["total"]);
                let previous = self.baseline.replace(current);
                if active_turn.is_some() && active_turn == params["turnId"].as_str() {
                    let delta = previous
                        .and_then(|before| current.since(before))
                        .unwrap_or_else(|| Tokens::read(&report["last"]));
                    self.turn.add(delta);
                }
            }
            _ => {}
        }
    }

    fn report_model(&mut self, model: &Value) {
        if let Some(model) = model.as_str().filter(|model| !model.trim().is_empty()) {
            self.model = Some(model.to_owned());
        }
    }

    pub fn complete(&self, status: crate::events::TurnStatus) -> Value {
        let turn = self.turn;
        let mut usage = serde_json::json!({
            "usageStatus": "unavailable",
            "usageScope": "main_agent",
            "hasSubagents": self.has_subagents,
        });
        if turn.input > 0 || turn.cached > 0 || turn.output > 0 || turn.reasoning > 0 {
            let complete = status == crate::events::TurnStatus::Completed;
            usage["usageStatus"] = serde_json::json!(if complete { "complete" } else { "partial" });
            usage["inputTokens"] = serde_json::json!(turn.input);
            usage["cachedInputTokens"] = serde_json::json!(turn.cached.min(turn.input));
            if let Some(cache_creation) = turn.cache_creation {
                usage["cacheCreationTokens"] = serde_json::json!(cache_creation.min(turn.input));
            }
            usage["outputTokens"] = serde_json::json!(turn.output);
            usage["reasoningTokens"] = serde_json::json!(turn.reasoning.min(turn.output));
        }
        if let Some(model) = &self.model {
            usage["models"] = serde_json::json!([model]);
        }
        usage
    }
}
