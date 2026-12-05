//! When a Codex usage limit lifts (`codexUsageLimits.ts`: `mergeCodexRateLimits`,
//! `codexUsageLimitResetAt`, `codexMessageResetAt`; `CodexAdapterV2.ts`: `failureResetAt`).

use std::sync::LazyLock;

use chrono::{DateTime, Duration, LocalResult, NaiveDate, SecondsFormat, TimeZone, Utc};
use regex::Regex;
use serde_json::{Map, Value};

use super::usage::usage_windows;
use crate::events::ProviderFailure;

/// Rate-limit notifications are partial: omitted fields keep their earlier values. Model-specific
/// snapshots never replace the main allowance.
pub(crate) fn merge_rate_limits(previous: Option<&Value>, update: &Value) -> Option<Value> {
    if let Some(id) = update["limitId"].as_str()
        && id != "codex"
    {
        return previous.cloned();
    }
    let Some(update_map) = update.as_object() else {
        return previous.cloned();
    };
    let Some(previous) = previous else {
        return Some(update.clone());
    };
    let mut merged: Map<String, Value> = previous.as_object().cloned().unwrap_or_default();
    for key in [
        "limitId",
        "planType",
        "rateLimitReachedType",
        "primary",
        "secondary",
        "individualLimit",
    ] {
        // `undefined` in T3 is absent (or null) on the wire.
        if let Some(value) = update_map.get(key).filter(|v| !v.is_null()) {
            merged.insert(key.into(), value.clone());
        }
    }
    Some(Value::Object(merged))
}

/// The snapshot a `account/rateLimits/read` reply carries: the `codex` bucket, else `rateLimits`.
pub(crate) fn snapshot_of_read(reply: &Value) -> &Value {
    if reply["rateLimitsByLimitId"]["codex"].is_object() {
        &reply["rateLimitsByLimitId"]["codex"]
    } else {
        &reply["rateLimits"]
    }
}

/// All exhausted windows must reset before a continuation can run.
pub(crate) fn usage_limit_reset_at(snapshot: Option<&Value>) -> Option<String> {
    let windows: Vec<_> = usage_windows(snapshot?)
        .into_iter()
        .filter(|w| w.used_percent >= 100.0)
        .collect();
    if windows.is_empty() {
        return None;
    }
    let mut latest: Option<i64> = None;
    for window in &windows {
        let at = window.resets_at_epoch_secs?;
        latest = Some(latest.map_or(at, |l| l.max(at)));
    }
    iso(DateTime::from_timestamp(latest?, 0)?)
}

fn iso(at: DateTime<Utc>) -> Option<String> {
    Some(at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// The zone Codex prints reset times in: its own `TZ`, else the server's.
pub(crate) enum Zone {
    Named(chrono_tz::Tz),
    Local,
}

impl Zone {
    pub fn from_env(tz: Option<&str>) -> Self {
        tz.map(|tz| tz.strip_prefix(':').unwrap_or(tz))
            .and_then(|tz| tz.parse().ok())
            .map_or(Zone::Local, Zone::Named)
    }

    fn today(&self, at: DateTime<Utc>) -> NaiveDate {
        match self {
            Zone::Named(tz) => at.with_timezone(tz).date_naive(),
            Zone::Local => at.with_timezone(&chrono::Local).date_naive(),
        }
    }

    /// The later instant of a repeated local time; none for a skipped one.
    fn resolve(&self, local: chrono::NaiveDateTime) -> Option<DateTime<Utc>> {
        fn pick<T: TimeZone>(result: LocalResult<DateTime<T>>) -> Option<DateTime<Utc>> {
            result.latest().map(|at| at.with_timezone(&Utc))
        }
        match self {
            Zone::Named(tz) => pick(tz.from_local_datetime(&local)),
            Zone::Local => pick(chrono::Local.from_local_datetime(&local)),
        }
    }
}

static RESET_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"[Tt]ry again at (?:([A-Z][a-z]{2}) (\d{1,2})(?:st|nd|rd|th), (\d{4}) )?(\d{1,2}):(\d{2}) ([AP]M)\.",
    )
    .expect("reset text pattern")
});
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Codex writes a usage limit's reset into its error text in its own local time: "Try again at
/// 3:37 PM." for today, else "try again at Nov 11th, 2026 3:37 PM.". `failed_at` fixes the date
/// of today's form.
pub(crate) fn message_reset_at(
    message: &str,
    failed_at: DateTime<Utc>,
    zone: &Zone,
) -> Option<String> {
    let caps = RESET_TEXT.captures(message)?;
    let number = |i: usize| caps.get(i).and_then(|m| m.as_str().parse::<u32>().ok());
    let date = match caps.get(1) {
        None => zone.today(failed_at),
        Some(month) => {
            let month = MONTHS.iter().position(|m| *m == month.as_str())? as u32 + 1;
            NaiveDate::from_ymd_opt(caps[3].parse().ok()?, month, number(2)?)?
        }
    };
    let hour = number(4)? % 12 + if &caps[6] == "PM" { 12 } else { 0 };
    let local = date.and_hms_opt(hour, number(5)?, 0)?;
    // Codex drops the seconds, so the next minute is the first one past the reset.
    let reset_at = zone.resolve(local)? + Duration::minutes(1);
    (reset_at > failed_at).then(|| iso(reset_at))?
}

const SHARING_CAPS: [&str; 2] = [
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_workplace_individual_usage_limit_exceeded",
];

/// The ChatGPT sharing cap an error reports (`classifyCodexManagedError(..).usageLimit`): its
/// allowance has no reset timestamp in the ordinary Codex snapshot.
pub(crate) fn sharing_cap_code(error: &Value, message: &str) -> Option<&'static str> {
    let texts = [
        error["message"].as_str(),
        error["additionalDetails"].as_str(),
        Some(message),
    ];
    texts.into_iter().flatten().find_map(|text| {
        SHARING_CAPS
            .into_iter()
            .find(|code| text.contains(code))
            // Codex can stream ChatGPT's sharing-limit prose without its code.
            .or_else(|| {
                text.contains("has reached their Subscription Sharing usage limit")
                    .then_some(SHARING_CAPS[0])
            })
    })
}

/// `failureResetAt`: the snapshot's reset, else the one the failure text names.
pub(crate) fn failure_reset_at(
    failure: &ProviderFailure,
    snapshot: Option<&Value>,
    text: Option<(DateTime<Utc>, &Zone)>,
) -> Option<String> {
    if failure
        .code
        .as_deref()
        .is_some_and(|code| SHARING_CAPS.contains(&code))
    {
        return None;
    }
    usage_limit_reset_at(snapshot).or_else(|| {
        let (failed_at, zone) = text?;
        message_reset_at(&failure.message, failed_at, zone)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(iso: &str) -> DateTime<Utc> {
        iso.parse().unwrap()
    }
    fn zone(name: &str) -> Zone {
        Zone::Named(name.parse().unwrap())
    }

    #[test]
    fn waits_for_every_exhausted_window_and_never_invents_a_reset() {
        let both = json!({
            "primary": {"usedPercent": 100, "resetsAt": 2000000000},
            "secondary": {"usedPercent": 100, "resetsAt": 2000100000},
        });
        assert_eq!(
            usage_limit_reset_at(Some(&both)).as_deref(),
            Some("2033-05-19T07:20:00.000Z")
        );
        assert_eq!(
            usage_limit_reset_at(Some(&json!({"primary": {"usedPercent": 100}}))),
            None
        );
        assert_eq!(
            usage_limit_reset_at(Some(
                &json!({"primary": {"usedPercent": 50, "resetsAt": 2000000000}})
            )),
            None
        );
        assert_eq!(usage_limit_reset_at(None), None);
    }

    #[test]
    fn partial_updates_keep_earlier_fields_and_model_limits_are_ignored() {
        let first = json!({"limitId": "codex", "primary": {"usedPercent": 100, "resetsAt": 5}});
        let merged = merge_rate_limits(
            Some(&first),
            &json!({"secondary": {"usedPercent": 1}, "planType": "plus"}),
        )
        .unwrap();
        assert_eq!(merged["primary"]["resetsAt"], 5);
        assert_eq!(merged["secondary"]["usedPercent"], 1);
        assert_eq!(merged["planType"], "plus");
        let kept = merge_rate_limits(Some(&first), &json!({"limitId": "gpt-5-spark"})).unwrap();
        assert_eq!(kept, first);
        assert_eq!(merge_rate_limits(None, &json!({"limitId": "x"})), None);
        // A notification with no snapshot never wipes the stored one.
        assert_eq!(merge_rate_limits(Some(&first), &Value::Null), Some(first));
    }

    #[test]
    fn reads_same_day_and_dated_reset_text_in_codexs_zone() {
        let dhaka = zone("Asia/Dhaka");
        let failed = at("2026-11-07T03:00:00Z");
        let read = |m: &str| message_reset_at(m, failed, &dhaka);
        assert_eq!(
            read("You’ve hit your usage limit. Try again at 3:37 PM.").as_deref(),
            Some("2026-11-07T09:38:00.000Z")
        );
        assert_eq!(
            read("Upgrade, or try again at Dec 1st, 2026 12:05 AM.").as_deref(),
            Some("2026-11-30T18:06:00.000Z")
        );
        assert_eq!(
            read("Try again at 12:30 PM.").as_deref(),
            Some("2026-11-07T06:31:00.000Z")
        );
    }

    #[test]
    fn dates_todays_form_by_when_codex_failed_across_local_midnight() {
        assert_eq!(
            message_reset_at(
                "Try again at 11:59 PM.",
                at("2026-11-07T17:59:59Z"),
                &zone("Asia/Dhaka")
            )
            .as_deref(),
            Some("2026-11-07T18:00:00.000Z")
        );
    }

    #[test]
    fn takes_the_later_instant_of_a_repeated_dst_hour() {
        let new_york = zone("America/New_York");
        for failed in ["2026-11-01T05:15:00Z", "2026-11-01T06:15:00Z"] {
            assert_eq!(
                message_reset_at("Try again at 1:30 AM.", at(failed), &new_york).as_deref(),
                Some("2026-11-01T06:31:00.000Z")
            );
        }
    }

    #[test]
    fn leaves_the_reset_unknown_without_text_or_once_passed() {
        let dhaka = zone("Asia/Dhaka");
        let failed = at("2026-11-07T03:00:00Z");
        for message in [
            "You’ve hit your usage limit. Try again later.",
            "exceeded retry limit, last status: 429 Too Many Requests",
            "Try again at 8:15 AM.",
        ] {
            assert_eq!(message_reset_at(message, failed, &dhaka), None, "{message}");
        }
    }

    #[test]
    fn zone_uses_tz_and_falls_back_to_local() {
        assert!(matches!(
            Zone::from_env(Some(":Asia/Dhaka")),
            Zone::Named(_)
        ));
        assert!(matches!(Zone::from_env(Some("not/a-zone")), Zone::Local));
        assert!(matches!(Zone::from_env(None), Zone::Local));
    }

    #[test]
    fn sharing_caps_have_no_reset() {
        let failure = ProviderFailure {
            class: crate::events::FailureClass::UsageLimit,
            message: "Try again at 3:37 PM.".into(),
            code: Some("subscription_sharing_usage_limit_exceeded".into()),
            retryable: None,
            reset_at: None,
        };
        let snapshot = json!({"primary": {"usedPercent": 100, "resetsAt": 2000000000}});
        let text = Some((at("2026-11-07T03:00:00Z"), &zone("Asia/Dhaka")));
        assert_eq!(failure_reset_at(&failure, Some(&snapshot), text), None);
        let plain = ProviderFailure {
            code: Some("usageLimitExceeded".into()),
            ..failure
        };
        assert_eq!(
            failure_reset_at(&plain, Some(&snapshot), None).as_deref(),
            Some("2033-05-18T03:33:20.000Z")
        );
    }
}
