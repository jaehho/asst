//! Recurrence: where a repeating task goes when it is completed, and when
//! a repeating event falls.

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use rrule::{RRule, RRuleSet, Unvalidated};

use crate::time::{
    When, format_local, format_utc, parse_date, parse_datetime, resolve, resolve_tzid,
};

pub fn validate(rule: &str) -> Result<(), String> {
    rule.trim()
        .parse::<RRule<Unvalidated>>()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The first occurrence strictly after `after`, for a series anchored at
/// `anchor`, in the same form as the anchor. The end of a task's rule is
/// a day, the one its label names, also where another client (or asst
/// before #56) wrote an instant of that day.
pub fn next(
    rule: &str,
    anchor: &When,
    after: DateTime<Utc>,
    local: Tz,
) -> Result<Option<When>, String> {
    let rule = &map_until(rule, |v| until_day(v, Some(anchor), local).map(bare_date));
    // rrule refuses an end before the start, which is what is left when the
    // last occurrence was moved past the end.
    let end = until(rule).and_then(|v| end_of(v, anchor, local));
    if end.is_some_and(|end| end < anchor.instant(local)) {
        return Ok(None);
    }
    let (set, zone) = series(rule, anchor, local)?;
    Ok(set
        .into_iter()
        .take(100_000)
        // A later year could not be written in iCalendar's four digits.
        .take_while(|occurrence| occurrence.year() <= 9999)
        .map(|occurrence| occurrence.with_timezone(&Utc))
        .find(|at| *at > after)
        .map(|at| anchor.with_instant(at, zone)))
}

/// Every occurrence from `from` up to but not including `to`, for a series
/// anchored at `anchor`, in the same form as the anchor. An event's rule ends
/// at the very instant it names: calendars split a series that way.
pub fn between(
    rule: &str,
    anchor: &When,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    local: Tz,
) -> Result<Vec<When>, String> {
    let (set, zone) = series(rule, anchor, local)?;
    Ok(set
        .into_iter()
        .take(100_000)
        .map(|occurrence| occurrence.with_timezone(&Utc))
        .skip_while(|at| *at < from)
        .take_while(|at| *at < to)
        .map(|at| anchor.with_instant(at, zone))
        .collect())
}

/// The rule built on its anchor, and the zone its occurrences keep.
fn series(rule: &str, anchor: &When, local: Tz) -> Result<(RRuleSet, Tz), String> {
    let zone = match anchor {
        When::Utc { .. } => Tz::UTC,
        When::Zoned { tzid, .. } => resolve_tzid(tzid).unwrap_or(local),
        _ => local,
    };
    let start = match anchor {
        When::Date { date } => resolve(zone, date.and_time(NaiveTime::MIN)),
        other => other.instant(local),
    };
    let start = rrule::Tz::Tz(zone).from_utc_datetime(&start.naive_utc());
    // rrule takes only an end in UTC for a start in a named zone.
    let parsed: RRule<Unvalidated> = map_until(rule, |v| {
        end_of(v, anchor, local).map(|end| format_utc(&end))
    })
    .parse()
    .map_err(|e: rrule::RRuleError| e.to_string())?;
    let set = parsed.build(start).map_err(|e| e.to_string())?;
    Ok((set, zone))
}

/// The rule with `n` fewer occurrences left, when it counts them.
pub fn consume_count(rule: &str, n: u32) -> Option<String> {
    let mut changed = false;
    let parts: Vec<String> = rule
        .trim()
        .split(';')
        .map(|part| match part.split_once('=') {
            Some((k, v)) if k.eq_ignore_ascii_case("COUNT") => {
                changed = true;
                let left = v
                    .trim()
                    .parse::<u32>()
                    .unwrap_or(1)
                    .saturating_sub(n)
                    .max(1);
                format!("{k}={left}")
            }
            _ => part.to_string(),
        })
        .collect();
    changed.then(|| parts.join(";"))
}

/// A rule as it is written beside `due`: a bare date as its end becomes the
/// form RFC 5545 asks for there, the end of that day in UTC, or on the wall
/// clock for a floating time. Anything else stays as it is.
pub fn fit_until(rule: &str, due: &When, local: Tz) -> String {
    map_until(rule, |v| {
        let day = parse_date(v).filter(|_| v.len() == "YYYYMMDD".len())?;
        let zone = own_zone(Some(due), local);
        let end = end_of_day(day, zone);
        match due {
            When::Date { .. } => None,
            When::Floating { .. } => Some(format_local(&end.with_timezone(&zone).naive_local())),
            When::Utc { .. } | When::Zoned { .. } => Some(format_utc(&end)),
        }
    })
}

/// The rule of a task whose due date changes from `old` to `new`, with the
/// same last day. With no due date left the end is that day alone, so the
/// zone it was meant in need not be known when a due date is set again. None
/// when its end can stay as it is written.
pub fn refit_until(
    rule: &str,
    old: Option<&When>,
    new: Option<&When>,
    local: Tz,
) -> Option<String> {
    let form = |due: &When| {
        let floating = matches!(due, When::Floating { .. });
        (due.has_time(), floating, own_zone(Some(due), local))
    };
    if old.map(form) == new.map(form) {
        return None;
    }
    let by_day = map_until(rule, |v| until_day(v, old, local).map(bare_date));
    Some(match new {
        Some(due) => fit_until(&by_day, due, local),
        None => by_day,
    })
}

/// The last day an UNTIL allows a task due `due`, as a person would say it.
pub fn until_day(until: &str, due: Option<&When>, local: Tz) -> Option<NaiveDate> {
    let Some((at, true)) = parse_datetime(until) else {
        return parse_date(until);
    };
    // Some clients, asst before #56 among them, write a day's end as that
    // day's last second in UTC wherever they are, and some write a date as
    // its midnight in UTC. An instant would put either on the wrong day.
    let last_second = NaiveTime::from_hms_opt(23, 59, 59);
    let all_day = due.is_none_or(|d| !d.has_time());
    if Some(at.time()) == last_second || (all_day && at.time() == NaiveTime::MIN) {
        return Some(at.date());
    }
    let zone = own_zone(due, local);
    Some(at.and_utc().with_timezone(&zone).date_naive())
}

/// The last instant a rule's UNTIL allows a series anchored at `anchor`.
fn end_of(until: &str, anchor: &When, local: Tz) -> Option<DateTime<Utc>> {
    let zone = own_zone(Some(anchor), local);
    match parse_datetime(until) {
        Some((at, true)) if anchor.has_time() => Some(at.and_utc()),
        Some((at, false)) if anchor.has_time() => Some(resolve(zone, at)),
        _ => until_day(until, Some(anchor), local).map(|day| end_of_day(day, zone)),
    }
}

/// The zone whose days a task's end date means: the one its time is written
/// in, else the machine's.
fn own_zone(due: Option<&When>, local: Tz) -> Tz {
    match due {
        Some(When::Zoned { tzid, .. }) => resolve_tzid(tzid).unwrap_or(local),
        _ => local,
    }
}

fn bare_date(day: NaiveDate) -> String {
    day.format("%Y%m%d").to_string()
}

/// The last second of a day, or in the year 9999, which some rules name for
/// "never", the last one that iCalendar's four-digit years can write.
fn end_of_day(day: NaiveDate, zone: Tz) -> DateTime<Utc> {
    let next = day.succ_opt().unwrap_or(day);
    let end = resolve(zone, next.and_time(NaiveTime::MIN)) - Duration::seconds(1);
    end.min(Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59).unwrap())
}

/// The value of a rule's UNTIL.
fn until(rule: &str) -> Option<&str> {
    rule.trim()
        .split(';')
        .filter_map(|part| part.split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case("UNTIL"))
        .map(|(_, v)| v.trim())
}

/// The rule with its UNTIL replaced by what `to` makes of it, if anything.
fn map_until(rule: &str, to: impl Fn(&str) -> Option<String>) -> String {
    let parts: Vec<String> = rule
        .trim()
        .split(';')
        .map(|part| {
            until(part)
                .and_then(&to)
                .map_or_else(|| part.to_string(), |new| format!("UNTIL={new}"))
        })
        .collect();
    parts.join(";")
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    fn ny() -> Tz {
        "America/New_York".parse().unwrap()
    }

    fn zoned(y: i32, m: u32, d: u32, h: u32) -> When {
        When::Zoned {
            at: NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, 0, 0)
                .unwrap(),
            tzid: "America/New_York".into(),
        }
    }

    #[test]
    fn keeps_wall_time_across_dst() {
        let anchor = zoned(2026, 10, 31, 9);
        let after = anchor.instant(ny());
        let n = next("FREQ=DAILY", &anchor, after, ny()).unwrap().unwrap();
        assert_eq!(n, zoned(2026, 11, 1, 9));
    }

    #[test]
    fn monthly_by_setpos() {
        // Last weekday of the month.
        let anchor = zoned(2026, 9, 30, 9);
        let n = next(
            "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1",
            &anchor,
            anchor.instant(ny()),
            ny(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(n, zoned(2026, 10, 30, 9));
    }

    #[test]
    fn until_in_a_date_form_is_accepted() {
        let anchor = zoned(2026, 9, 14, 9);
        let n = next(
            "FREQ=DAILY;UNTIL=20260915",
            &anchor,
            anchor.instant(ny()),
            ny(),
        )
        .unwrap();
        assert_eq!(n.unwrap(), zoned(2026, 9, 15, 9));
        let over = next(
            "FREQ=DAILY;UNTIL=20260914",
            &anchor,
            anchor.instant(ny()),
            ny(),
        )
        .unwrap();
        assert!(over.is_none());
    }

    fn date(m: u32, d: u32) -> When {
        When::Date {
            date: NaiveDate::from_ymd_opt(2026, m, d).unwrap(),
        }
    }

    /// The day of every occurrence, with the rule read in `zone`.
    fn days(rule: &str, anchor: &When, zone: Tz) -> Vec<u32> {
        let from = anchor.instant(zone);
        between(rule, anchor, from, from + chrono::Duration::days(60), zone)
            .unwrap()
            .iter()
            .map(|w| chrono::Datelike::day(&w.local_date(zone)))
            .collect()
    }

    #[test]
    fn an_all_day_series_runs_through_its_last_day_in_every_zone() {
        for zone in ["America/New_York", "Europe/Lisbon", "UTC", "Asia/Seoul"] {
            let zone: Tz = zone.parse().unwrap();
            // The date RFC 5545 asks for, that date as other clients pad it,
            // and the last second of the day where the phone was.
            let last = resolve(
                zone,
                NaiveDate::from_ymd_opt(2026, 9, 18)
                    .unwrap()
                    .and_time(NaiveTime::MIN),
            ) - chrono::Duration::seconds(1);
            for until in [
                "20260917",
                "20260917T000000Z",
                "20260917T235959Z",
                "20260917T000000",
                &crate::time::format_utc(&last),
            ] {
                let rule = format!("FREQ=DAILY;UNTIL={until}");
                assert_eq!(
                    days(&rule, &date(9, 14), zone),
                    [14, 15, 16, 17],
                    "{until} in {zone}"
                );
            }
        }
    }

    #[test]
    fn a_date_ends_a_timed_series_with_that_evening() {
        for tzid in ["America/New_York", "Asia/Seoul"] {
            let zone: Tz = tzid.parse().unwrap();
            // The clocks go back in New York on the 1st, a day of 25 hours.
            let evening = |hour| When::Zoned {
                at: NaiveDate::from_ymd_opt(2026, 10, 30)
                    .unwrap()
                    .and_hms_opt(hour, 30, 0)
                    .unwrap(),
                tzid: tzid.into(),
            };
            for hour in [0, 20, 23] {
                assert_eq!(
                    days("FREQ=DAILY;UNTIL=20261101", &evening(hour), zone),
                    [30, 31, 1],
                    "{hour}:30 in {tzid}"
                );
            }
        }
    }

    #[test]
    fn a_floating_series_ends_on_the_wall_clock() {
        let at = NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        let anchor = When::Floating {
            at: at.and_hms_opt(20, 30, 0).unwrap(),
        };
        for until in ["20260916", "20260916T235959", "20260917T035959Z"] {
            let rule = format!("FREQ=DAILY;UNTIL={until}");
            assert_eq!(days(&rule, &anchor, ny()), [14, 15, 16], "{until}");
        }
    }

    #[test]
    fn an_end_date_is_written_in_the_form_its_due_date_needs() {
        let lisbon: Tz = "Europe/Lisbon".parse().unwrap();
        let floating = When::Floating {
            at: NaiveDate::from_ymd_opt(2026, 9, 14)
                .unwrap()
                .and_hms_opt(9, 0, 0)
                .unwrap(),
        };
        for (due, end) in [
            (date(9, 14), "20260920"),
            (floating, "20260920T235959"),
            // New York's day, also when it is set in Lisbon.
            (zoned(2026, 9, 14, 9), "20260921T035959Z"),
            (
                When::Utc {
                    at: Utc.with_ymd_and_hms(2026, 9, 14, 9, 0, 0).unwrap(),
                },
                "20260920T225959Z",
            ),
        ] {
            let rule = fit_until("FREQ=DAILY;UNTIL=20260920;WKST=SU", &due, lisbon);
            assert_eq!(rule, format!("FREQ=DAILY;UNTIL={end};WKST=SU"));
            assert_eq!(fit_until(&rule, &due, lisbon), rule);
            let day = until_day(end, Some(&due), lisbon);
            assert_eq!(day, NaiveDate::from_ymd_opt(2026, 9, 20), "read back");
        }
        // What asst wrote before, wherever it was.
        let old = until_day("20260920T235959Z", Some(&zoned(2026, 9, 14, 9)), lisbon);
        assert_eq!(old, NaiveDate::from_ymd_opt(2026, 9, 20));
    }

    #[test]
    fn completing_runs_through_the_day_an_instant_falls_on() {
        for (until, tzid, (month, day), (hour, minute)) in [
            // What asst wrote before #56.
            ("20260920T235959Z", "America/New_York", (9, 20), (20, 30)),
            ("20260920T235959Z", "Asia/Seoul", (9, 20), (8, 0)),
            // iOS keeps the time of day at which the end was picked.
            ("20260731T111300Z", "Asia/Tokyo", (7, 31), (21, 10)),
            // Nextcloud Tasks writes the day's first moment.
            ("20260920T040000Z", "America/New_York", (9, 20), (20, 30)),
        ] {
            let zone: Tz = tzid.parse().unwrap();
            let last = NaiveDate::from_ymd_opt(2026, month, day).unwrap();
            let on = |date: NaiveDate| When::Zoned {
                at: date.and_hms_opt(hour, minute, 0).unwrap(),
                tzid: tzid.into(),
            };
            let rule = format!("FREQ=DAILY;UNTIL={until}");
            let after = |due: &When| next(&rule, due, due.instant(zone), zone).unwrap();
            let day_before = on(last.pred_opt().unwrap());
            assert_eq!(after(&day_before), Some(on(last)), "{until} in {tzid}");
            assert_eq!(after(&on(last)), None, "{until} in {tzid}");
            assert_eq!(until_day(until, Some(&day_before), zone), Some(last));
        }
    }

    #[test]
    fn an_event_series_ends_at_the_instant_its_rule_says() {
        // How calendars split a series: this one ends before the evening of
        // the 17th, where the changed one starts.
        let evening = When::local(
            NaiveDate::from_ymd_opt(2026, 9, 14)
                .unwrap()
                .and_hms_opt(20, 30, 0)
                .unwrap(),
            ny(),
        );
        let rule = "FREQ=DAILY;UNTIL=20260918T002959Z";
        assert_eq!(days(rule, &evening, ny()), [14, 15, 16]);
    }

    #[test]
    fn the_last_date_there_is_never_ends_a_series() {
        for anchor in [zoned(2026, 9, 14, 9), date(9, 14)] {
            let from = anchor.instant(ny());
            let tomorrow = anchor.with_instant(from + chrono::Duration::days(1), ny());
            for until in ["99991231", "99991231T235959Z"] {
                let rule = format!("FREQ=DAILY;UNTIL={until}");
                let n = next(&rule, &anchor, from, ny());
                assert_eq!(n, Ok(Some(tomorrow.clone())), "{until}");
            }
        }
        let rule = fit_until("FREQ=DAILY;UNTIL=99991231", &zoned(2026, 9, 14, 9), ny());
        assert_eq!(rule, "FREQ=DAILY;UNTIL=99991231T235959Z");
    }

    #[test]
    fn nothing_follows_an_occurrence_moved_past_the_end() {
        for (rule, anchor) in [
            ("FREQ=DAILY;UNTIL=20260920", date(9, 22)),
            ("FREQ=DAILY;UNTIL=20260921T035959Z", zoned(2026, 9, 22, 9)),
        ] {
            let n = next(rule, &anchor, anchor.instant(ny()), ny());
            assert_eq!(n, Ok(None));
            // `Event::on` shows such an event once, on the day it says.
            let from = anchor.instant(ny());
            let to = from + chrono::Duration::days(1);
            assert!(between(rule, &anchor, from, to, ny()).is_err());
        }
    }

    #[test]
    fn counts() {
        assert_eq!(
            consume_count("FREQ=DAILY;COUNT=5", 2).as_deref(),
            Some("FREQ=DAILY;COUNT=3")
        );
        assert_eq!(consume_count("FREQ=DAILY", 2), None);
        let anchor = zoned(2026, 9, 14, 9);
        assert!(
            next("FREQ=DAILY;COUNT=1", &anchor, anchor.instant(ny()), ny())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(validate("FREQ=SOMETIMES").is_err());
        assert!(validate("FREQ=WEEKLY;BYDAY=MO").is_ok());
    }
}
