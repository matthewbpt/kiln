//! Snoozing a thread, after T3's `threadSettled.ts` / `Sidebar.snooze.ts`: the choices the menu
//! offers (durations and times of day, settled by the settings' `snoozePresets`), how long the
//! thread sleeps, and when it wakes early.
//!
//! A snooze hides a thread until its wake time. It ends sooner when the thread needs the user:
//! an approval, a new question, a waiting guest message or a fresh failure. Choosing
//! *Indefinitely* sets a wake time so far out that only waking the thread by hand (or one of
//! those) ends it.

use chrono::{
    DateTime, Datelike as _, Duration, NaiveDate, NaiveTime, TimeZone, Timelike as _, Utc, Weekday,
};

use super::ThreadShell;

/// A wake time so far out it never comes (T3's `INDEFINITE_SNOOZE_UNTIL`).
pub fn indefinite() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59)
        .single()
        .expect("a valid date")
}

pub fn is_indefinite(until: DateTime<Utc>) -> bool {
    until >= indefinite()
}

/// One entry of the *Snooze* submenu.
#[derive(Clone, Debug, PartialEq)]
pub struct SnoozePreset {
    /// Stable id: `after:60`, `at:tomorrow:09:00`, `indefinite`.
    pub id: String,
    /// "In 1 hour", "Tomorrow", "Next week", "Indefinitely".
    pub label: String,
    /// The clock time it wakes ("6:00 PM"), with the weekday when that is not today.
    pub when: String,
    pub until: DateTime<Utc>,
}

/// A day a preset names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresetDay {
    Today,
    Tomorrow,
    On(Weekday),
}

/// One of the settings' `snoozePresets`: a duration, or a time of day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresetSetting {
    After {
        minutes: u32,
    },
    At {
        day: PresetDay,
        hour: u32,
        minute: u32,
    },
}

/// T3's `DEFAULT_SNOOZE_PRESETS`.
pub const DEFAULT_PRESETS: [PresetSetting; 5] = [
    PresetSetting::After { minutes: 60 },
    PresetSetting::After { minutes: 180 },
    PresetSetting::At {
        day: PresetDay::Today,
        hour: 18,
        minute: 0,
    },
    PresetSetting::At {
        day: PresetDay::Tomorrow,
        hour: 9,
        minute: 0,
    },
    PresetSetting::At {
        day: PresetDay::On(Weekday::Mon),
        hour: 9,
        minute: 0,
    },
];

fn weekday_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

fn weekday_short(day: Weekday) -> &'static str {
    &weekday_name(day)[..3]
}

fn plural(count: u32, unit: &str) -> String {
    format!("In {count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// "In 3 hours", "In 90 minutes", "In 2 days": the largest unit that divides evenly.
fn duration_label(minutes: u32) -> String {
    if minutes % (24 * 60) == 0 {
        plural(minutes / (24 * 60), "day")
    } else if minutes % 60 == 0 {
        plural(minutes / 60, "hour")
    } else {
        plural(minutes, "minute")
    }
}

/// "6:00 PM".
fn clock_label<Tz: TimeZone>(at: &DateTime<Tz>) -> String {
    let (pm, hour) = at.hour12();
    format!("{hour}:{:02} {}", at.minute(), if pm { "PM" } else { "AM" })
}

fn days_ahead<Tz: TimeZone>(day: PresetDay, now: &DateTime<Tz>) -> i64 {
    match day {
        PresetDay::Today => 0,
        PresetDay::Tomorrow => 1,
        PresetDay::On(weekday) => {
            let ahead = (i64::from(weekday.num_days_from_sunday())
                - i64::from(now.weekday().num_days_from_sunday())
                + 7)
                % 7;
            if ahead == 0 { 7 } else { ahead }
        }
    }
}

/// The local time `days` calendar days on at `hour:minute` (a calendar-day advance, not 24 h
/// steps, so a daylight-saving change does not skip a day).
fn local_at<Tz: TimeZone>(
    now: &DateTime<Tz>,
    days: i64,
    hour: u32,
    minute: u32,
) -> Option<DateTime<Tz>> {
    let date = now.date_naive().checked_add_signed(Duration::days(days))?;
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    now.timezone()
        .from_local_datetime(&date.and_time(time))
        .earliest()
}

/// Labels follow the real day gap, so a Monday option on a Sunday reads "Tomorrow".
fn preset_label(setting: PresetSetting, ahead: i64) -> String {
    match setting {
        PresetSetting::After { minutes } => duration_label(minutes),
        PresetSetting::At { day, hour, .. } => {
            if ahead == 0 {
                match hour {
                    0..12 => "This morning",
                    12..17 => "This afternoon",
                    _ => "This evening",
                }
                .to_owned()
            } else if ahead == 1 {
                "Tomorrow".to_owned()
            } else {
                match day {
                    PresetDay::On(Weekday::Mon) => "Next week".to_owned(),
                    PresetDay::On(weekday) if ahead == 7 => {
                        format!("Next {}", weekday_name(weekday))
                    }
                    PresetDay::On(weekday) => weekday_name(weekday).to_owned(),
                    _ => String::new(),
                }
            }
        }
    }
}

fn preset_id(setting: PresetSetting) -> String {
    match setting {
        PresetSetting::After { minutes } => format!("after:{minutes}"),
        PresetSetting::At { day, hour, minute } => {
            let day = match day {
                PresetDay::Today => "today".to_owned(),
                PresetDay::Tomorrow => "tomorrow".to_owned(),
                PresetDay::On(weekday) => weekday_name(weekday).to_lowercase(),
            };
            format!("at:{day}:{hour:02}:{minute:02}")
        }
    }
}

/// One setting as a menu entry; `None` for a time of day that has already passed today.
pub fn resolve_preset<Tz: TimeZone>(
    setting: PresetSetting,
    now: &DateTime<Tz>,
) -> Option<SnoozePreset> {
    let (wake, ahead) = match setting {
        PresetSetting::After { minutes } => {
            (now.clone() + Duration::minutes(i64::from(minutes)), 0)
        }
        PresetSetting::At { day, hour, minute } => {
            let ahead = days_ahead(day, now);
            let wake = local_at(now, ahead, hour, minute)?;
            if wake <= *now {
                return None;
            }
            (wake, ahead)
        }
    };
    // A label that names its day ("Tomorrow", "This evening") needs only the time; durations
    // and "Next week" show the day when it is not today.
    let names_day = matches!(setting, PresetSetting::At { day, .. }
        if !(ahead > 1 && day == PresetDay::On(Weekday::Mon)));
    let time = clock_label(&wake);
    let when = if names_day || wake.date_naive() == now.date_naive() {
        time
    } else {
        format!("{} {time}", weekday_short(wake.weekday()))
    };
    Some(SnoozePreset {
        id: preset_id(setting),
        label: preset_label(setting, ahead),
        when,
        until: wake.with_timezone(&Utc),
    })
}

/// The *Snooze* submenu: soonest first, one row per wake minute, *Indefinitely* last.
pub fn resolve_presets<Tz: TimeZone>(
    settings: &[PresetSetting],
    now: &DateTime<Tz>,
) -> Vec<SnoozePreset> {
    let minute = |preset: &SnoozePreset| preset.until.timestamp().div_euclid(60);
    let mut presets: Vec<SnoozePreset> = settings
        .iter()
        .filter_map(|setting| resolve_preset(*setting, now))
        .collect();
    presets.sort_by_key(minute);
    let mut seen = std::collections::HashSet::new();
    presets.retain(|preset| seen.insert(minute(preset)));
    presets.push(SnoozePreset {
        id: "indefinite".into(),
        label: "Indefinitely".into(),
        when: String::new(),
        until: indefinite(),
    });
    presets
}

/// How long until the thread wakes, as the sidebar shows it: `45m`, `3h`, `2d`, `∞`, `now`.
pub fn wake_label(until: DateTime<Utc>, now: DateTime<Utc>) -> String {
    if is_indefinite(until) {
        return "∞".into();
    }
    if until <= now {
        return "now".into();
    }
    // Clock minutes, so the label does not flicker as seconds pass.
    let minutes = (until.timestamp().div_euclid(60) - now.timestamp().div_euclid(60)).max(1);
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        format!("{}h", (minutes + 59) / 60)
    } else {
        format!("{}d", (minutes + 24 * 60 - 1) / (24 * 60))
    }
}

/// The *Custom…* snooze: how long, or until when.
///
/// Accepts a duration (`90`, `45m`, `3h`, `2d`, `1h30m`; a bare number is minutes) or a local
/// date and time (`2026-12-25 09:00`, or just `18:30` for today, or tomorrow if it has passed).
/// `None` when it is not understood or not in the future.
pub fn parse_custom<Tz: TimeZone>(text: &str, now: &DateTime<Tz>) -> Option<DateTime<Utc>> {
    let text = text.trim();
    let wake = parse_duration(text)
        .map(|minutes| now.clone() + Duration::minutes(minutes))
        .or_else(|| parse_clock(text, now))?;
    (wake > *now).then(|| wake.with_timezone(&Utc))
}

fn parse_duration(text: &str) -> Option<i64> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    let mut total = 0i64;
    let mut digits = String::new();
    let mut any_unit = false;
    for c in compact.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let amount: i64 = digits.parse().ok()?;
        digits.clear();
        total += amount
            * match c.to_ascii_lowercase() {
                'm' => 1,
                'h' => 60,
                'd' => 24 * 60,
                _ => return None,
            };
        any_unit = true;
    }
    if !digits.is_empty() {
        // A trailing bare number: minutes (the whole text, when no unit came before it).
        if any_unit {
            return None;
        }
        total += digits.parse::<i64>().ok()?;
    }
    (total > 0).then_some(total)
}

fn parse_clock<Tz: TimeZone>(text: &str, now: &DateTime<Tz>) -> Option<DateTime<Tz>> {
    let (date, time) = match text.split_once(char::is_whitespace) {
        Some((date, time)) => (Some(date.parse::<NaiveDate>().ok()?), time.trim()),
        None => (None, text),
    };
    let time = NaiveTime::parse_from_str(time, "%H:%M").ok()?;
    let at = |date: NaiveDate| {
        now.timezone()
            .from_local_datetime(&date.and_time(time))
            .earliest()
    };
    match date {
        Some(date) => at(date),
        None => {
            let today = at(now.date_naive())?;
            if today > *now {
                Some(today)
            } else {
                at(now.date_naive().checked_add_signed(Duration::days(1))?)
            }
        }
    }
}

// ---- when a snooze holds ----------------------------------------------------------------

/// How long after its message a thread counts as about to start a run (T3's
/// `QUEUED_TURN_START_GRACE_MS`).
const QUEUED_TURN_GRACE: Duration = Duration::minutes(2);

impl ThreadShell {
    /// A message was sent a moment ago and its run has not shown up yet, so a snooze or settle
    /// now would be premature (T3's `hasQueuedTurnStart`).
    pub fn has_queued_turn_start(&self, now: DateTime<Utc>) -> bool {
        use super::SessionStatus;
        if self.session == Some(SessionStatus::Starting) {
            return true;
        }
        let a = &self.activity;
        let Some(message) = a.last_user_message_at else {
            return false;
        };
        if self.session == Some(SessionStatus::Error) || (now - message).abs() > QUEUED_TURN_GRACE {
            return false;
        }
        [a.run_requested_at, a.run_started_at, a.run_completed_at]
            .into_iter()
            .flatten()
            .all(|at| at < message)
    }

    /// The thread needs the user while snoozed (T3's `threadRaisedHandWhileSnoozed`): that ends
    /// the snooze early. A finished run does not; a question that was already open when the
    /// snooze began means "ask me later" and does not either.
    fn raised_hand_while_snoozed(&self) -> bool {
        use super::SessionStatus;
        let a = &self.activity;
        let snoozed_at = a.snoozed_at;
        if let Some(request) = &a.pending_request {
            if !request.is_question {
                return true;
            }
            if snoozed_at.is_none_or(|at| request.created_at > at) {
                return true;
            }
        }
        if a.pending_guest_messages > 0 {
            return true;
        }
        if self.session == Some(SessionStatus::Error) {
            let failed_at = a.run_completed_at;
            return snoozed_at.is_none() || failed_at.zip(snoozed_at).is_some_and(|(f, s)| f > s);
        }
        false
    }

    /// Whether the thread is hidden by a snooze right now (T3's `effectiveSnoozed`).
    pub fn is_snoozed(&self, now: DateTime<Utc>) -> bool {
        self.activity
            .snoozed_until
            .is_some_and(|until| until > now && !self.raised_hand_while_snoozed())
    }

    /// Whether *Snooze* is offered (T3's `canSnooze`): not while the agent waits on an approval
    /// or a guest, nor with a message about to start a run.
    pub fn can_snooze(&self, now: DateTime<Utc>) -> bool {
        let a = &self.activity;
        !a.pending_request.as_ref().is_some_and(|r| !r.is_question)
            && a.pending_guest_messages == 0
            && !self.has_queued_turn_start(now)
    }

    /// When the thread's snooze ends on its own: `None` when it is not snoozed or never ends.
    pub fn wake_time(&self) -> Option<DateTime<Utc>> {
        self.activity
            .snoozed_until
            .filter(|until| !is_indefinite(*until))
    }
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;

    use super::*;

    fn local(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<FixedOffset> {
        FixedOffset::west_opt(5 * 3600)
            .unwrap()
            .with_ymd_and_hms(y, m, d, h, min, 0)
            .unwrap()
    }

    fn menu(now: &DateTime<FixedOffset>) -> Vec<(String, String, String)> {
        resolve_presets(&DEFAULT_PRESETS, now)
            .into_iter()
            .map(|p| (p.id, p.label, p.when))
            .collect()
    }

    fn row(id: &str, label: &str, when: &str) -> (String, String, String) {
        (id.into(), label.into(), when.into())
    }

    #[test]
    fn the_default_menu_on_a_wednesday_afternoon() {
        // Wednesday 2 December 2026, 2 PM.
        let now = local(2026, 12, 2, 14, 0);
        assert_eq!(
            menu(&now),
            [
                row("after:60", "In 1 hour", "3:00 PM"),
                row("after:180", "In 3 hours", "5:00 PM"),
                row("at:today:18:00", "This evening", "6:00 PM"),
                row("at:tomorrow:09:00", "Tomorrow", "9:00 AM"),
                row("at:monday:09:00", "Next week", "Mon 9:00 AM"),
                row("indefinite", "Indefinitely", ""),
            ]
        );
    }

    #[test]
    fn a_time_of_day_that_has_passed_is_left_out_and_a_monday_on_a_sunday_reads_tomorrow() {
        // Wednesday 8 PM: "today 6 PM" is gone.
        let late = menu(&local(2026, 12, 2, 20, 0));
        assert!(
            late.iter().all(|(id, ..)| id != "at:today:18:00"),
            "{late:?}"
        );
        // Sunday: Monday is the next day.
        let sunday = menu(&local(2026, 12, 6, 10, 0));
        // "Tomorrow" and Monday 9 AM are the same minute: one row.
        assert_eq!(
            sunday
                .iter()
                .filter(|(_, label, _)| label == "Tomorrow")
                .count(),
            1,
            "{sunday:?}"
        );
        assert!(sunday.iter().all(|(_, label, _)| label != "Next week"));
    }

    #[test]
    fn the_resolved_wake_time_is_a_real_instant() {
        let now = local(2026, 12, 2, 14, 0);
        let presets = resolve_presets(&DEFAULT_PRESETS, &now);
        let by_id = |id: &str| presets.iter().find(|p| p.id == id).unwrap().until;
        assert_eq!(
            by_id("after:60"),
            (now.clone() + Duration::hours(1)).with_timezone(&Utc)
        );
        assert_eq!(
            by_id("at:tomorrow:09:00"),
            local(2026, 12, 3, 9, 0).with_timezone(&Utc)
        );
        assert_eq!(by_id("indefinite"), indefinite());
    }

    #[test]
    fn durations_are_named_by_their_largest_even_unit() {
        let now = local(2026, 12, 2, 14, 0);
        let label = |minutes| {
            resolve_preset(PresetSetting::After { minutes }, &now)
                .unwrap()
                .label
        };
        assert_eq!(label(45), "In 45 minutes");
        assert_eq!(label(1), "In 1 minute");
        assert_eq!(label(120), "In 2 hours");
        assert_eq!(label(2 * 24 * 60), "In 2 days");
        assert_eq!(label(90), "In 90 minutes");
    }

    #[test]
    fn the_wake_label_counts_down_and_marks_indefinite_snoozes() {
        let now = Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 30).unwrap();
        let after = |d: Duration| wake_label(now + d, now);
        assert_eq!(after(Duration::minutes(5)), "5m");
        assert_eq!(after(Duration::seconds(10)), "1m");
        assert_eq!(after(Duration::minutes(61)), "2h");
        assert_eq!(after(Duration::hours(30)), "2d");
        assert_eq!(wake_label(now, now), "now");
        assert_eq!(wake_label(indefinite(), now), "∞");
    }

    #[test]
    fn custom_snoozes_take_a_duration_or_a_local_time() {
        let now = local(2026, 12, 2, 14, 0);
        let utc = |d: DateTime<FixedOffset>| Some(d.with_timezone(&Utc));
        assert_eq!(
            parse_custom("90", &now),
            utc(now.clone() + Duration::minutes(90))
        );
        assert_eq!(
            parse_custom("45m", &now),
            utc(now.clone() + Duration::minutes(45))
        );
        assert_eq!(
            parse_custom("3h", &now),
            utc(now.clone() + Duration::hours(3))
        );
        assert_eq!(
            parse_custom("2 d", &now),
            utc(now.clone() + Duration::days(2))
        );
        assert_eq!(
            parse_custom("1h30m", &now),
            utc(now.clone() + Duration::minutes(90))
        );
        assert_eq!(
            parse_custom("2026-12-25 09:00", &now),
            utc(local(2026, 12, 25, 9, 0))
        );
        assert_eq!(parse_custom("18:30", &now), utc(local(2026, 12, 2, 18, 30)));
        assert_eq!(
            parse_custom("08:00", &now),
            utc(local(2026, 12, 3, 8, 0)),
            "a time that has passed means tomorrow"
        );
        for bad in ["", "soon", "0", "-5m", "1h30", "2026-12-01 09:00", "25:00"] {
            assert_eq!(parse_custom(bad, &now), None, "{bad:?}");
        }
    }
}
