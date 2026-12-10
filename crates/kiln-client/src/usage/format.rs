//! How usage figures and periods read (a port of T3's `usageFormat.ts`, in English).

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Timelike as _, Utc};
use chrono_tz::Tz;
use kiln_protocol::usage::{UsageProviderKind, UsageSource, UsageSourceStatus};

use super::merge::{ContractMismatch, SourceIdentity};

fn grouped(digits: &str) -> String {
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `$1,234.50`.
pub fn usd(value: f64) -> String {
    let cents = format!("{:.2}", value.abs());
    let (whole, fraction) = cents.split_once('.').unwrap_or((&cents, "00"));
    let sign = if value < 0.0 && cents != "0.00" {
        "-"
    } else {
        ""
    };
    format!("{sign}${}.{fraction}", grouped(whole))
}

/// `1,234`.
pub fn count(value: u64) -> String {
    grouped(&value.to_string())
}

fn trimmed(value: f64) -> String {
    let digits = match value.abs() {
        a if a >= 100.0 => 0,
        a if a >= 10.0 => 1,
        _ => 2,
    };
    let fixed = format!("{value:.digits$}");
    match fixed.split_once('.') {
        Some((whole, fraction)) if fraction.bytes().all(|b| b == b'0') => whole.to_owned(),
        _ => fixed,
    }
}

/// `1.25M`.
pub fn tokens(value: f64) -> String {
    if value.round().abs() < 1e3 {
        return format!("{}", value.round() as i64);
    }
    let mut scaled = value / 1e3;
    let mut unit = 0;
    // The unit is chosen after rounding, so 999,999 reads 1M rather than 1000K.
    while trimmed(scaled).parse::<f64>().unwrap_or(0.0).abs() >= 1e3 && unit < 3 {
        scaled /= 1e3;
        unit += 1;
    }
    format!("{}{}", trimmed(scaled), ["K", "M", "B", "T"][unit])
}

/// A share (0–1) as `12.5%`. A nonzero share never reads 0%, nor a partial one 100%.
pub fn percent(share: f64) -> String {
    let percent = share * 100.0;
    if percent > 0.0 && percent < 0.1 {
        "<0.1%".into()
    } else if percent < 100.0 && percent > 99.9 {
        ">99.9%".into()
    } else {
        format!("{percent:.1}%")
    }
}

/// `Aug 7`.
pub fn day_short(day: &str) -> String {
    NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .map_or_else(|_| day.to_owned(), |d| d.format("%b %-d").to_string())
}

/// Every day from `since` to `until`, inclusive.
pub fn enumerate_days(since: &str, until: &str) -> Vec<String> {
    let parse = |day: &str| NaiveDate::parse_from_str(day, "%Y-%m-%d").ok();
    let (Some(mut day), Some(until)) = (parse(since), parse(until)) else {
        return Vec::new();
    };
    let mut days = Vec::new();
    while day <= until {
        days.push(day.format("%Y-%m-%d").to_string());
        let Some(next) = day.succ_opt() else { break };
        day = next;
    }
    days
}

fn instant(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

pub(super) fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The `hourStart` of each hour from `since` up to `until`: what the server's buckets are keyed by.
pub fn enumerate_hour_starts(since: &str, until: &str) -> Vec<String> {
    let (Some(mut at), Some(until)) = (instant(since), instant(until)) else {
        return Vec::new();
    };
    let mut starts = Vec::new();
    while at < until {
        starts.push(iso(at));
        at += Duration::hours(1);
    }
    starts
}

fn zone(name: &str) -> Tz {
    name.parse().unwrap_or(chrono_tz::UTC)
}

/// `3 PM`, with the zone when the clock shows that hour twice (a fall-back night).
pub fn hour_short(hour_start: &str, time_zone: &str) -> String {
    let Some(at) = instant(hour_start) else {
        return hour_start.to_owned();
    };
    let zone = zone(time_zone);
    let wall = |at: DateTime<Utc>| {
        let local = at.with_timezone(&zone);
        (local.date_naive(), local.hour())
    };
    let repeated = [-1, 1]
        .into_iter()
        .any(|h| wall(at + Duration::hours(h)) == wall(at));
    let format = if repeated { "%-I %p %Z" } else { "%-I %p" };
    at.with_timezone(&zone).format(format).to_string()
}

/// `Aug 10, 3 PM`.
pub fn date_time_short(at: &str, time_zone: &str) -> String {
    instant(at).map_or_else(
        || at.to_owned(),
        |t| {
            t.with_timezone(&zone(time_zone))
                .format("%b %-d, %-I %p")
                .to_string()
        },
    )
}

/// `3 PM today`, `3 PM yesterday`, else the date and hour.
pub fn relative_hour(hour_start: &str, relative_to: &str, time_zone: &str) -> String {
    let (Some(at), Some(reference)) = (instant(hour_start), instant(relative_to)) else {
        return date_time_short(hour_start, time_zone);
    };
    let day = |t: DateTime<Utc>| t.with_timezone(&zone(time_zone)).date_naive();
    match (day(reference) - day(at)).num_days() {
        0 => format!("{} today", hour_short(hour_start, time_zone)),
        1 => format!("{} yesterday", hour_short(hour_start, time_zone)),
        _ => date_time_short(hour_start, time_zone),
    }
}

/// An hour's row in the breakdown. A 24-hour window across spring-forward opens and closes on the
/// same wall hour; those two rows are dated.
pub fn breakdown_hour(hour_start: &str, hours: &[String], time_zone: &str) -> String {
    let (first, last) = (hours.first(), hours.last());
    let collide = matches!((first, last), (Some(a), Some(b))
        if a != b && hour_short(a, time_zone) == hour_short(b, time_zone));
    if collide
        && [first, last]
            .iter()
            .any(|h| h.is_some_and(|h| h == hour_start))
    {
        date_time_short(hour_start, time_zone)
    } else {
        hour_short(hour_start, time_zone)
    }
}

pub fn malformed_warning(count: u64) -> String {
    format!(
        "{count} malformed or inconsistent usage record(s) were skipped; usage may be incomplete."
    )
}

/// What to say about folders that were only partly read, each message once.
pub fn source_messages<'a>(sources: impl IntoIterator<Item = &'a UsageSource>) -> Vec<String> {
    let sources: Vec<&UsageSource> = sources.into_iter().collect();
    let identity = SourceIdentity::of(sources.iter().map(|s| &s.fingerprint));
    let mut messages: Vec<String> = Vec::new();
    let mut malformed = HashMap::new();
    for source in sources {
        let shown = matches!(
            source.status,
            UsageSourceStatus::Partial | UsageSourceStatus::Failed
        ) || source.fingerprint.provider == UsageProviderKind::Cursor
            || (source.status == UsageSourceStatus::Missing && source.malformed_records > 0);
        if !shown {
            continue;
        }
        let mut message = source.message.clone();
        if source.malformed_records > 0 {
            let held: &mut u64 = malformed
                .entry(identity.key(&source.fingerprint))
                .or_default();
            *held = (*held).max(source.malformed_records);
            // Servers append this warning to the message; a read failure before it stays.
            let warning = malformed_warning(source.malformed_records);
            message = message.map(|m| match m.strip_suffix(&warning) {
                Some(rest) => rest.trim().to_owned(),
                None => m,
            });
        }
        if let Some(message) = message.filter(|m| !m.is_empty())
            && !messages.contains(&message)
        {
            messages.push(message);
        }
    }
    let total: u64 = malformed.values().sum();
    if total > 0 {
        messages.push(malformed_warning(total));
    }
    messages
}

pub fn contract_mismatch(environment: &str, mismatch: ContractMismatch) -> String {
    match mismatch {
        ContractMismatch::ServerBehind => {
            format!("{environment} runs an older server version and is excluded from totals.")
        }
        ContractMismatch::ClientBehind => format!(
            "This client is older than the server on {environment}; its usage is excluded from totals."
        ),
    }
}
