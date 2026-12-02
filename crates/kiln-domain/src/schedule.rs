//! When a scheduled task next runs (`apps/server/src/scheduledTasks/Schedule.ts`).
//!
//! Pure: the zone fixed-time schedules read their clock in comes in as an argument (the server
//! passes its own local zone, as T3 does), so tests use a fixed offset and a fake `now`.

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use kiln_protocol::scheduled_task::{MIN_INTERVAL_MS, Schedule, parse_time_of_day};

/// A fixed-time run later than this past its time is skipped, not caught up: the server was not
/// running at that time (`MISSED_FIXED_TIME_GRACE_MS`).
pub const MISSED_FIXED_TIME_GRACE: Duration = Duration::minutes(10);

/// The local clock time on `date`. A time a daylight-saving jump skips moves to just after it
/// (`DateTime.setParts` adjusts the same way); a repeated time takes its first occurrence.
fn local_time_on<Tz: TimeZone>(tz: &Tz, date: NaiveDate, time: NaiveTime) -> Option<DateTime<Tz>> {
    let mut naive = date.and_time(time);
    for _ in 0..4 {
        if let Some(at) = tz.from_local_datetime(&naive).earliest() {
            return Some(at);
        }
        naive += Duration::hours(1);
    }
    None
}

/// `nextScheduledRunAt`: the first occurrence strictly after `from`, or `None` when there is
/// none (a webhook, or a one-time task that has passed).
pub fn next_run_at<Tz: TimeZone>(schedule: &Schedule, from: DateTime<Tz>) -> Option<DateTime<Utc>> {
    match schedule {
        Schedule::Webhook { .. } => None,
        Schedule::Once { run_at } => {
            let at = DateTime::parse_from_rfc3339(run_at)
                .ok()?
                .with_timezone(&Utc);
            (at > from.with_timezone(&Utc)).then_some(at)
        }
        // Intervals advance elapsed time, including across daylight-saving changes.
        Schedule::Interval { every_ms } => {
            let every = (*every_ms).max(MIN_INTERVAL_MS);
            from.with_timezone(&Utc)
                .checked_add_signed(Duration::milliseconds(i64::try_from(every).ok()?))
        }
        Schedule::FixedTime {
            time_of_day,
            weekdays,
        } => {
            let (hour, minute) = parse_time_of_day(time_of_day)?;
            let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
            let weekdays = weekdays.as_deref().filter(|days| !days.is_empty());
            let tz = from.timezone();
            for offset in 0..=7 {
                let date = from.date_naive() + Duration::days(offset);
                let Some(candidate) = local_time_on(&tz, date, time) else {
                    continue;
                };
                if candidate <= from {
                    continue;
                }
                let weekday = candidate.weekday().num_days_from_sunday() as u8;
                if weekdays.is_some_and(|days| !days.contains(&weekday)) {
                    continue;
                }
                return Some(candidate.with_timezone(&Utc));
            }
            None
        }
    }
}

fn weekday_key(weekdays: Option<&[u8]>) -> Vec<u8> {
    let mut days: Vec<u8> = weekdays.unwrap_or_default().to_vec();
    days.sort_unstable();
    days.dedup();
    // Every day, spelled either way.
    if days.len() == 7 { Vec::new() } else { days }
}

/// `isSameSchedule`: whether a save left the schedule alone, so a pending run keeps its time.
pub fn is_same_schedule(a: &Schedule, b: &Schedule) -> bool {
    match (a, b) {
        (Schedule::Interval { every_ms: a }, Schedule::Interval { every_ms: b }) => a == b,
        (Schedule::Webhook { .. }, Schedule::Webhook { .. }) => true,
        (Schedule::Once { run_at: a }, Schedule::Once { run_at: b }) => {
            match (
                DateTime::parse_from_rfc3339(a),
                DateTime::parse_from_rfc3339(b),
            ) {
                (Ok(a), Ok(b)) => a == b,
                _ => a == b,
            }
        }
        (
            Schedule::FixedTime {
                time_of_day: a_time,
                weekdays: a_days,
            },
            Schedule::FixedTime {
                time_of_day: b_time,
                weekdays: b_days,
            },
        ) => {
            // Parsed, so a padded-hour edit does not reschedule a pending run.
            matches!((parse_time_of_day(a_time), parse_time_of_day(b_time)), (Some(a), Some(b)) if a == b)
                && weekday_key(a_days.as_deref()) == weekday_key(b_days.as_deref())
        }
        _ => false,
    }
}

/// `isMissedFixedTimeRun`.
pub fn is_missed_fixed_time_run(
    schedule: &Schedule,
    due_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> bool {
    matches!(schedule, Schedule::FixedTime { .. }) && now - due_at > MISSED_FIXED_TIME_GRACE
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn fixed(time: &str, weekdays: Option<Vec<u8>>) -> Schedule {
        Schedule::FixedTime {
            time_of_day: time.into(),
            weekdays,
        }
    }

    #[test]
    fn interval_adds_elapsed_time_and_never_less_than_a_minute() {
        let from = at("2030-01-01T10:00:00Z");
        let next = next_run_at(&Schedule::Interval { every_ms: 900_000 }, from);
        assert_eq!(next, Some(at("2030-01-01T10:15:00Z")));
        // A legacy sub-minute schedule is stretched to the minimum.
        assert_eq!(
            next_run_at(&Schedule::Interval { every_ms: 1_000 }, from),
            Some(at("2030-01-01T10:01:00Z"))
        );
    }

    #[test]
    fn one_time_runs_only_while_in_the_future() {
        let schedule = Schedule::Once {
            run_at: "2030-01-01T12:00:00.000Z".into(),
        };
        assert_eq!(
            next_run_at(&schedule, at("2030-01-01T11:59:59Z")),
            Some(at("2030-01-01T12:00:00Z"))
        );
        assert_eq!(next_run_at(&schedule, at("2030-01-01T12:00:00Z")), None);
    }

    #[test]
    fn webhooks_have_no_next_run() {
        let webhook = Schedule::Webhook {
            signature: None,
            max_delivery_age_minutes: None,
            dedupe: None,
            filters: None,
        };
        assert_eq!(next_run_at(&webhook, at("2030-01-01T00:00:00Z")), None);
    }

    #[test]
    fn fixed_time_reads_the_clock_in_the_given_zone() {
        // 09:30 in UTC+2 is 07:30 UTC.
        let zone = FixedOffset::east_opt(2 * 3600).unwrap();
        let before = at("2030-01-01T06:00:00Z").with_timezone(&zone);
        assert_eq!(
            next_run_at(&fixed("09:30", None), before),
            Some(at("2030-01-01T07:30:00Z"))
        );
        // At the time itself the next one is tomorrow's.
        let on_time = at("2030-01-01T07:30:00Z").with_timezone(&zone);
        assert_eq!(
            next_run_at(&fixed("09:30", None), on_time),
            Some(at("2030-01-02T07:30:00Z"))
        );
    }

    #[test]
    fn fixed_time_honours_weekdays_with_sunday_as_zero() {
        // 2030-01-01 is a Tuesday. Mondays and Sundays only.
        let schedule = fixed("09:00", Some(vec![1, 0]));
        assert_eq!(
            next_run_at(&schedule, at("2030-01-01T10:00:00Z")),
            Some(at("2030-01-06T09:00:00Z")),
            "Sunday the 6th comes before Monday the 7th"
        );
        // An empty list means every day.
        assert_eq!(
            next_run_at(&fixed("09:00", Some(vec![])), at("2030-01-01T10:00:00Z")),
            Some(at("2030-01-02T09:00:00Z"))
        );
    }

    #[test]
    fn an_unparseable_time_never_runs() {
        assert_eq!(
            next_run_at(&fixed("25:00", None), at("2030-01-01T00:00:00Z")),
            None
        );
    }

    #[test]
    fn same_schedule_ignores_padding_order_and_spelling_of_every_day() {
        assert!(is_same_schedule(
            &fixed("9:05", None),
            &fixed("09:05", None)
        ));
        assert!(is_same_schedule(
            &fixed("09:05", Some(vec![5, 1])),
            &fixed("09:05", Some(vec![1, 5, 5]))
        ));
        assert!(is_same_schedule(
            &fixed("09:05", None),
            &fixed("09:05", Some((0..7).collect()))
        ));
        assert!(!is_same_schedule(
            &fixed("09:05", None),
            &fixed("09:06", None)
        ));
        assert!(!is_same_schedule(
            &Schedule::Interval { every_ms: 60_000 },
            &Schedule::Interval { every_ms: 120_000 }
        ));
        assert!(is_same_schedule(
            &Schedule::Once {
                run_at: "2030-01-01T12:00:00Z".into()
            },
            &Schedule::Once {
                run_at: "2030-01-01T14:00:00+02:00".into()
            }
        ));
    }

    #[test]
    fn only_fixed_time_runs_are_missed_after_ten_minutes() {
        let due = at("2030-01-01T09:00:00Z");
        let schedule = fixed("09:00", None);
        assert!(!is_missed_fixed_time_run(
            &schedule,
            due,
            at("2030-01-01T09:10:00Z")
        ));
        assert!(is_missed_fixed_time_run(
            &schedule,
            due,
            at("2030-01-01T09:10:01Z")
        ));
        // An interval catches up however late it is.
        assert!(!is_missed_fixed_time_run(
            &Schedule::Interval { every_ms: 60_000 },
            due,
            at("2030-01-02T09:00:00Z")
        ));
    }

    #[test]
    fn a_time_the_clocks_skip_runs_just_after_the_jump_and_a_repeated_time_runs_first() {
        use chrono_tz::Europe::Berlin;
        // Berlin springs forward on 2030-03-31: 02:30 does not exist that day.
        let from = at("2030-03-30T12:00:00Z").with_timezone(&Berlin);
        assert_eq!(
            next_run_at(&fixed("02:30", None), from),
            Some(at("2030-03-31T01:30:00Z")),
            "the day before: 02:30 CET"
        );
        let from = at("2030-03-31T00:30:00Z").with_timezone(&Berlin);
        assert_eq!(
            next_run_at(&fixed("02:30", None), from),
            Some(at("2030-03-31T01:30:00Z")),
            "03:30 CEST, an hour after the skipped time"
        );
        // It falls back on 2030-10-27: 02:30 happens twice, and the first one counts.
        let from = at("2030-10-26T12:00:00Z").with_timezone(&Berlin);
        assert_eq!(
            next_run_at(&fixed("02:30", None), from),
            Some(at("2030-10-27T00:30:00Z"))
        );
    }
}
