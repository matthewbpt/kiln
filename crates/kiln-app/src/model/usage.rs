//! Usage and limits, as T3 shows them: a provider's allowance windows (`ServerProviderUsageLimits`,
//! read from the server config), and how full a thread's context window is
//! (`deriveLatestContextWindowSnapshot`). See `docs/reference/usage.md`.

use chrono::{DateTime, Datelike, Utc};
use serde_json::Value;

/// `ServerProviderUsageWindow`.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitWindow {
    pub id: String,
    pub kind: LimitKind,
    pub label: String,
    /// 0–100.
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub window_duration_mins: Option<u64>,
    pub model_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitKind {
    Session,
    Weekly,
    Monthly,
    Other,
}

/// `ServerProviderUsageLimits`.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageLimits {
    pub checked_at: Option<DateTime<Utc>>,
    pub windows: Vec<LimitWindow>,
    /// `unavailable.reason` and message, or `needsUsageAccess`.
    pub unavailable: Option<Unavailable>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Unavailable {
    NeedsUsageAccess,
    Unsupported(Option<String>),
    ProbeFailed(Option<String>),
}

/// How a window's use compares with the time gone (`paceOf`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    Ahead,
    On,
    Under,
}

impl Pace {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ahead => "Ahead of pace",
            Self::On => "On pace",
            Self::Under => "Under pace",
        }
    }
}

const MINUTE_MS: i64 = 60_000;

impl LimitWindow {
    /// `remainingPercent`: room left, rounded.
    pub fn remaining_percent(&self) -> u8 {
        (100.0 - self.used_percent.clamp(0.0, 100.0)).round() as u8
    }

    fn elapsed_share(&self, now: DateTime<Utc>) -> Option<f64> {
        let resets = self.resets_at?;
        let length = self.window_duration_mins? as i64 * MINUTE_MS;
        if length <= 0 {
            return None;
        }
        let left = (resets - now).num_milliseconds();
        Some(((length - left) as f64 / length as f64).clamp(0.0, 1.0))
    }

    /// `paceRemainingPercent`: where an even pace would stand on a bar of room left.
    pub fn pace_remaining_percent(&self, now: DateTime<Utc>) -> Option<u8> {
        self.elapsed_share(now)
            .map(|elapsed| ((1.0 - elapsed) * 100.0).round() as u8)
    }

    pub fn pace(&self, now: DateTime<Utc>) -> Option<Pace> {
        let gap = self.used_percent - self.elapsed_share(now)? * 100.0;
        Some(if gap > 5.0 {
            Pace::Ahead
        } else if gap < -5.0 {
            Pace::Under
        } else {
            Pace::On
        })
    }

    /// Whether the window blocks the thread's model (`windowLimitsModel`): a model-scoped weekly
    /// allowance blocks only its own model.
    fn limits_model(&self, model: Option<&str>) -> bool {
        if !self.model_ids.is_empty() {
            return model.is_some_and(|model| self.model_ids.iter().any(|id| id == model));
        }
        match self.id.strip_prefix("seven_day_") {
            None => true,
            Some(scope) => model.is_some_and(|m| scope_token(m).contains(scope)),
        }
    }
}

fn scope_token(name: &str) -> String {
    let mut token = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            token.push(c);
        } else if !token.ends_with('_') {
            token.push('_');
        }
    }
    token
}

/// When a window resets, as the bar tooltips say it: `Resets in 2h 3m · 5:00 PM`, with the
/// weekday when it is not today (in `offset`, the viewer's local time).
pub fn reset_text(
    resets_at: DateTime<Utc>,
    now: DateTime<Utc>,
    offset: chrono::FixedOffset,
) -> String {
    let (reset, today) = (resets_at.with_timezone(&offset), now.with_timezone(&offset));
    let format = if reset.date_naive() == today.date_naive() {
        "%-I:%M %p"
    } else {
        "%a %-I:%M %p"
    };
    format!(
        "Resets in {} · {}",
        format_duration((resets_at - now).num_milliseconds()),
        reset.format(format)
    )
}

/// The line under `Usage limit reached` (`resetDescription`): when the limit lifts, or that the
/// provider did not say.
pub fn limit_reached_detail(
    reset_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    offset: chrono::FixedOffset,
) -> String {
    match reset_at {
        Some(at) if at > now => reset_text(at, now, offset),
        Some(at) => format!("Reset {}", at.with_timezone(&offset).format("%-I:%M %p")),
        None => "Reset time unavailable; retry manually".to_owned(),
    }
}

/// The line under `Usage limit reached` once the server will resume the thread by itself
/// (`Resumes {time}`, with T3's `formatUpcomingTimestamp`); before `resumes_at` only.
pub fn resume_detail(
    resumes_at: DateTime<Utc>,
    now: DateTime<Utc>,
    offset: chrono::FixedOffset,
) -> Option<String> {
    (resumes_at > now).then(|| format!("Resumes {}", upcoming_time(resumes_at, now, offset)))
}

/// T3's `formatUpcomingTimestamp`: `12:50 PM`, `tomorrow at 8:05 AM`, `12/9 6:20 AM`, or with the
/// year once it differs. An earlier day shows its date.
fn upcoming_time(at: DateTime<Utc>, now: DateTime<Utc>, offset: chrono::FixedOffset) -> String {
    let (at, today) = (at.with_timezone(&offset), now.with_timezone(&offset));
    let time = at.format("%-I:%M %p");
    match (at.date_naive() - today.date_naive()).num_days() {
        0 => time.to_string(),
        1 => format!("tomorrow at {time}"),
        _ if at.year() == today.year() => format!("{} {time}", at.format("%-m/%-d")),
        _ => format!("{} {time}", at.format("%-m/%-d/%Y")),
    }
}

/// A usage-limit failure row in the conversation (`TimelineWorkEntryRow`): the reset in the
/// viewer's time, with the zone named so it is unambiguous.
pub fn usage_limit_row_label(
    reset_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    offset: chrono::FixedOffset,
    zone: &str,
) -> String {
    match reset_at {
        Some(at) => format!(
            "Usage limit reached. Retry after {} ({zone}).",
            upcoming_time(at, now, offset)
        ),
        None => "Usage limit reached.".to_owned(),
    }
}

/// `formatDuration`: `2d 3h`, `4h 5m` or `7m`.
pub fn format_duration(ms: i64) -> String {
    let ms = ms.max(0);
    let (days, hours, minutes) = (
        ms / 86_400_000,
        ms % 86_400_000 / 3_600_000,
        ms % 3_600_000 / MINUTE_MS,
    );
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

impl UsageLimits {
    /// Reads a provider's `usageLimits`; `None` when it has none.
    pub fn from_wire(provider: &Value) -> Option<Self> {
        let limits = provider.get("usageLimits").filter(|v| v.is_object())?;
        let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
        let time = |v: &Value, key: &str| {
            v.get(key)
                .and_then(Value::as_str)
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc))
        };
        let windows = limits
            .get("windows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|w| {
                Some(LimitWindow {
                    id: text(w, "id")?,
                    kind: match w["kind"].as_str()? {
                        "session" => LimitKind::Session,
                        "weekly" => LimitKind::Weekly,
                        "monthly" => LimitKind::Monthly,
                        _ => LimitKind::Other,
                    },
                    label: text(w, "label")?,
                    used_percent: w["usedPercent"].as_f64()?,
                    resets_at: time(w, "resetsAt"),
                    window_duration_mins: w["windowDurationMins"].as_u64(),
                    model_ids: w["modelIds"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                })
            })
            .collect();
        let message = limits.get("unavailable").and_then(|u| text(u, "message"));
        let unavailable = if limits["needsUsageAccess"] == true {
            Some(Unavailable::NeedsUsageAccess)
        } else {
            match limits["unavailable"]["reason"].as_str() {
                Some("unsupported") => Some(Unavailable::Unsupported(message)),
                Some("probeFailed") => Some(Unavailable::ProbeFailed(message)),
                _ => None,
            }
        };
        Some(Self {
            checked_at: time(limits, "checkedAt"),
            windows,
            unavailable,
        })
    }

    /// `limitsNotice`: why there is nothing to draw bars for.
    pub fn notice(&self) -> Option<String> {
        match &self.unavailable {
            Some(Unavailable::NeedsUsageAccess) => {
                Some("Allow usage access to show this agent's limits.".into())
            }
            Some(Unavailable::Unsupported(message)) => Some(
                message
                    .clone()
                    .unwrap_or_else(|| "This account has no subscription limits.".into()),
            ),
            Some(Unavailable::ProbeFailed(message)) => Some(
                message
                    .clone()
                    .unwrap_or_else(|| "Could not read limits.".into()),
            ),
            None if self.windows.is_empty() => Some("No limits reported.".into()),
            None => None,
        }
    }

    /// The windows that apply to the thread's model, as the bars list them.
    pub fn windows_for(&self, model: Option<&str>) -> Vec<&LimitWindow> {
        self.windows
            .iter()
            .filter(|w| w.limits_model(model))
            .collect()
    }
}

/// How full a thread's context window is (`ContextWindowSnapshot`, the parts shown).
#[derive(Clone, Debug, PartialEq)]
pub struct ContextWindow {
    pub used_tokens: u64,
    pub max_tokens: Option<u64>,
    /// Where the provider compacts by itself, below `max_tokens`.
    pub auto_compact_threshold: Option<u64>,
    pub updated_at: Option<DateTime<Utc>>,
}

impl ContextWindow {
    /// Percent of the window used, capped at 100.
    pub fn used_percent(&self) -> Option<f64> {
        let max = self.max_tokens.filter(|m| *m > 0)?;
        Some((self.used_tokens as f64 / max as f64 * 100.0).min(100.0))
    }

    /// Where the compaction tick sits on the bar, 0–100.
    pub fn compact_tick(&self) -> Option<f64> {
        let (max, at) = (self.max_tokens?, self.auto_compact_threshold?);
        (at > 0 && at < max).then_some(at as f64 / max as f64 * 100.0)
    }
}

/// `formatContextWindowTokens`: `800`, `1.5k`, `12k`, `1.2m`.
pub fn format_tokens(value: u64) -> String {
    let n = value as f64;
    let trim = |x: f64| format!("{x:.1}").trim_end_matches(".0").to_owned();
    if value < 1_000 {
        value.to_string()
    } else if value < 10_000 {
        format!("{}k", trim(n / 1_000.0))
    } else if value < 999_500 {
        format!("{}k", (n / 1_000.0).round())
    } else {
        format!("{}m", trim(n / 1_000_000.0))
    }
}

// ---- app state -------------------------------------------------------------------------------

use super::{AppState, ThreadId};

/// A thread's provider allowance, ready to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadLimits {
    /// The provider instance's name ("Claude").
    pub provider: String,
    pub model: String,
    antigravity_model: Option<String>,
    pub limits: UsageLimits,
}

impl ThreadLimits {
    pub fn windows(&self) -> impl Iterator<Item = &LimitWindow> {
        self.limits
            .windows_for(Some(&self.model))
            .into_iter()
            .filter(|window| {
                self.antigravity_model.as_deref().is_none_or(|model| {
                    kiln_protocol::usage::antigravity_window_applies(&window.id, model)
                })
            })
    }
}

impl AppState {
    pub(super) fn set_context(&mut self, thread: ThreadId, context: Option<ContextWindow>) {
        match context {
            Some(context) => self.contexts.insert(thread, context),
            None => self.contexts.remove(&thread),
        };
    }

    /// How full the thread's context window is, when its provider has measured it.
    pub fn context_window(&self, thread: &ThreadId) -> Option<&ContextWindow> {
        self.contexts.get(thread)
    }

    /// Account status survives even if the provider failed to load its model catalog.
    pub fn providers_reporting_status(
        &self,
        environment: &super::EnvironmentId,
    ) -> &[super::catalog::ProviderInstance] {
        self.catalogs
            .get(environment)
            .map_or(&[], super::catalog::Catalog::instances)
    }

    /// The allowance windows of the provider the thread runs on, when the server reports any.
    pub fn thread_limits(&self, thread: &ThreadId) -> Option<ThreadLimits> {
        let shell = self.threads.get(thread)?;
        let (selection, _) = self.composer_selection(thread)?;
        let environment = &self.project(&shell.project_id)?.environment_id;
        let instance = self
            .providers_reporting_status(environment)
            .iter()
            .find(|provider| provider.instance_id == selection.instance_id)?;
        Some(ThreadLimits {
            provider: instance.name.clone(),
            antigravity_model: matches!(instance.driver.as_str(), "antigravity" | "antigravityCli")
                .then(|| {
                    instance
                        .models
                        .iter()
                        .find(|model| {
                            model.aliases.contains(&selection.model)
                                || (selection.model == "default" && model.is_default)
                        })
                        .map_or_else(|| selection.model.clone(), |model| model.slug.clone())
                }),
            model: selection.model,
            limits: instance.usage_limits.clone()?,
        })
    }

    /// Opens or closes the limits strip above the composer (`/usage-limits`).
    pub fn toggle_usage_strip(&mut self) {
        self.usage_strip = match (&self.usage_strip, self.selected()) {
            (Some(open), Some(selected)) if open == selected => None,
            (_, selected) => selected.cloned(),
        };
    }

    /// `/usage-limits` typed alone in a thread whose provider has limits to show opens the
    /// strip instead of being sent (T3 intercepts it the same way). Whether it did.
    pub fn take_usage_command(&mut self) -> bool {
        let Some(thread) = self.selected().cloned() else {
            return false;
        };
        let asked = self.draft().trim().eq_ignore_ascii_case("/usage-limits");
        if !asked || self.thread_limits(&thread).is_none() {
            return false;
        }
        self.set_draft(String::new());
        self.usage_strip = Some(thread);
        true
    }

    pub fn usage_strip_open(&self) -> bool {
        self.usage_strip.is_some() && self.usage_strip.as_ref() == self.selected()
    }

    /// What to ask the server once the strip has opened: a fresh reading of the thread's
    /// provider when the one shown is older than [`STRIP_REFRESH_AFTER`] (or undated). Kiln's
    /// server reads limits only at startup and on request, so the strip asks.
    pub fn usage_strip_refresh(&self, now: DateTime<Utc>) -> Option<super::Command> {
        if !self.usage_strip_open() {
            return None;
        }
        let thread = self.selected().cloned()?;
        let checked_at = self.thread_limits(&thread)?.limits.checked_at;
        if checked_at.is_some_and(|at| now - at < STRIP_REFRESH_AFTER) {
            return None;
        }
        let instance_id = self.composer_selection(&thread)?.0.instance_id;
        Some(super::Command::RefreshUsageLimits {
            thread_id: thread,
            instance_id,
        })
    }
}

/// How old a limits reading may be before opening the strip asks for a new one.
pub const STRIP_REFRESH_AFTER: chrono::TimeDelta = chrono::TimeDelta::minutes(1);

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn weekly(used: f64) -> LimitWindow {
        LimitWindow {
            id: "seven_day".into(),
            kind: LimitKind::Weekly,
            label: "Weekly".into(),
            used_percent: used,
            resets_at: Some(at("2026-12-09T00:00:00Z")),
            window_duration_mins: Some(7 * 24 * 60),
            model_ids: Vec::new(),
        }
    }

    #[test]
    fn a_window_reads_as_room_left_with_a_pace_marker() {
        let window = weekly(10.4);
        assert_eq!(window.remaining_percent(), 90);
        // Half the week gone: an even pace leaves half, and 10% used is under pace.
        let now = at("2026-12-05T12:00:00Z");
        assert_eq!(window.pace_remaining_percent(now), Some(50));
        assert_eq!(window.pace(now), Some(Pace::Under));
        assert_eq!(weekly(52.0).pace(now), Some(Pace::On));
        assert_eq!(weekly(80.0).pace(now), Some(Pace::Ahead));
        let no_reset = LimitWindow {
            resets_at: None,
            ..weekly(1.0)
        };
        assert_eq!(no_reset.pace(now), None);
        assert_eq!(weekly(150.0).remaining_percent(), 0);
    }

    #[test]
    fn a_reset_names_the_wait_and_the_local_time() {
        let utc = chrono::FixedOffset::east_opt(0).unwrap();
        let now = at("2026-12-02T10:00:00Z");
        assert_eq!(
            reset_text(at("2026-12-02T12:05:00Z"), now, utc),
            "Resets in 2h 5m · 12:05 PM"
        );
        assert_eq!(
            reset_text(at("2026-12-09T07:00:00Z"), now, utc),
            "Resets in 6d 21h · Wed 7:00 AM"
        );
        let plus_two = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(
            reset_text(at("2026-12-02T12:05:00Z"), now, plus_two),
            "Resets in 2h 5m · 2:05 PM"
        );
    }

    #[test]
    fn the_usage_limit_banner_says_when_the_limit_lifts() {
        let utc = chrono::FixedOffset::east_opt(0).unwrap();
        let now = at("2026-12-02T10:00:00Z");
        assert_eq!(
            limit_reached_detail(Some(at("2026-12-02T12:00:00Z")), now, utc),
            "Resets in 2h 0m · 12:00 PM"
        );
        assert_eq!(
            limit_reached_detail(Some(at("2026-12-02T09:30:00Z")), now, utc),
            "Reset 9:30 AM"
        );
        assert_eq!(
            limit_reached_detail(None, now, utc),
            "Reset time unavailable; retry manually"
        );
    }

    /// T3's usage-limit failure row (`TimelineWorkEntryRow`): the reset in the viewer's zone,
    /// named, and no provider message under it.
    #[test]
    fn a_usage_limit_failure_row_says_when_to_retry() {
        let plus_one = chrono::FixedOffset::east_opt(3600).unwrap();
        let now = at("2026-12-02T10:00:00Z");
        let row = |reset: Option<&str>| {
            usage_limit_row_label(reset.map(at), now, plus_one, "Europe/Berlin")
        };
        assert_eq!(
            row(Some("2026-12-02T12:20:00Z")),
            "Usage limit reached. Retry after 1:20 PM (Europe/Berlin)."
        );
        assert_eq!(
            row(Some("2026-12-03T05:20:00Z")),
            "Usage limit reached. Retry after tomorrow at 6:20 AM (Europe/Berlin)."
        );
        assert_eq!(
            row(Some("2026-12-09T05:20:00Z")),
            "Usage limit reached. Retry after 12/9 6:20 AM (Europe/Berlin)."
        );
        assert_eq!(row(None), "Usage limit reached.");
    }

    #[test]
    fn an_armed_resume_says_when_it_resumes() {
        let utc = chrono::FixedOffset::east_opt(0).unwrap();
        let now = at("2026-12-02T10:00:00Z");
        let resume = |s: &str| resume_detail(at(s), now, utc);
        assert_eq!(
            resume("2026-12-02T12:50:00Z").as_deref(),
            Some("Resumes 12:50 PM")
        );
        assert_eq!(
            resume("2026-12-03T08:05:00Z").as_deref(),
            Some("Resumes tomorrow at 8:05 AM")
        );
        assert_eq!(
            resume("2026-12-05T08:05:00Z").as_deref(),
            Some("Resumes 12/5 8:05 AM")
        );
        assert_eq!(
            resume("2027-01-05T08:05:00Z").as_deref(),
            Some("Resumes 1/5/2027 8:05 AM")
        );
        // Once the time passed the banner falls back to the reset line.
        assert_eq!(resume("2026-12-02T10:00:00Z"), None);
    }

    #[test]
    fn durations_read_like_t3s() {
        assert_eq!(format_duration(2 * 86_400_000 + 3 * 3_600_000), "2d 3h");
        assert_eq!(format_duration(4 * 3_600_000 + 5 * 60_000), "4h 5m");
        assert_eq!(format_duration(7 * 60_000 + 59_000), "7m");
        assert_eq!(format_duration(-5), "0m");
    }

    #[test]
    fn token_counts_are_abbreviated_like_the_context_meter() {
        let shown: Vec<_> = [0, 800, 1_000, 1_500, 9_999, 12_400, 999_000, 1_200_000]
            .map(format_tokens)
            .into();
        assert_eq!(
            shown,
            ["0", "800", "1k", "1.5k", "10k", "12k", "999k", "1.2m"]
        );
    }

    #[test]
    fn limits_are_read_from_a_provider_and_scoped_windows_follow_their_model() {
        let provider = json!({"usageLimits": {
            "checkedAt": "2026-12-02T08:00:00.000Z",
            "windows": [
                {"id": "five_hour", "kind": "session", "label": "Session", "usedPercent": 71.0,
                 "resetsAt": "2026-12-02T12:00:00.000Z", "windowDurationMins": 300},
                {"id": "seven_day_fable_5", "kind": "weekly", "label": "Weekly · Fable 5",
                 "usedPercent": 3.0}]}});
        let limits = UsageLimits::from_wire(&provider).unwrap();
        assert_eq!(limits.windows.len(), 2);
        assert_eq!(limits.notice(), None);
        assert_eq!(limits.windows_for(Some("claude-fable-5-2")).len(), 2);
        assert_eq!(limits.windows_for(Some("claude-opus-5-5")).len(), 1);
        assert_eq!(limits.windows_for(None).len(), 1);
        assert_eq!(UsageLimits::from_wire(&json!({"usageLimits": null})), None);
    }

    #[test]
    fn an_account_without_bars_says_why() {
        let notice = |limits: Value| {
            UsageLimits::from_wire(&json!({"usageLimits": limits}))
                .unwrap()
                .notice()
        };
        assert_eq!(
            notice(
                json!({"checkedAt": "t", "windows": [], "unavailable": {"reason": "unsupported"}})
            ),
            Some("This account has no subscription limits.".into())
        );
        assert_eq!(
            notice(
                json!({"windows": [], "unavailable": {"reason": "probeFailed", "message": "Timed out"}})
            ),
            Some("Timed out".into())
        );
        assert_eq!(
            notice(json!({"windows": []})),
            Some("No limits reported.".into())
        );
        assert_eq!(
            notice(json!({"windows": [], "needsUsageAccess": true})),
            Some("Allow usage access to show this agent's limits.".into())
        );
    }

    #[test]
    fn the_context_window_has_a_percentage_and_a_compaction_tick() {
        let window = ContextWindow {
            used_tokens: 50_000,
            max_tokens: Some(200_000),
            auto_compact_threshold: Some(167_000),
            updated_at: None,
        };
        assert_eq!(window.used_percent(), Some(25.0));
        assert_eq!(window.compact_tick(), Some(83.5));
        let unknown = ContextWindow {
            max_tokens: None,
            ..window.clone()
        };
        assert_eq!(
            (unknown.used_percent(), unknown.compact_tick()),
            (None, None)
        );
        let over = ContextWindow {
            used_tokens: 300_000,
            ..window
        };
        assert_eq!(over.used_percent(), Some(100.0));
    }
}
