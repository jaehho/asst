//! Tasks and events as no client should write them but a server may hold
//! them, for tests: every value parses as a line of iCalendar, and most are
//! at an edge of what a date, a duration or a rule can be. The same seed
//! gives the same file.

const DATES: &[&str] = &[
    ";VALUE=DATE:20260914",
    ";VALUE=DATE:00000101",
    ";VALUE=DATE:99991231",
    ":00000101T000000Z",
    ":99991231T235959Z",
    ":20260914T160000Z",
    ":20260914T160000",
    ";TZID=Pacific/Kiritimati:00000101T000000",
    ";TZID=Pacific/Honolulu:99991231T235959",
    ";TZID=America/New_York:20260308T023000",
    ";TZID=No/Where:20260914T100000",
    ":not a date",
];

const DURATIONS: &[&str] = &[
    "PT0S",
    "-PT15M",
    "P1W",
    "-P3650000D",
    "P3650000D",
    "-P100000000D",
    "P100000000D",
    "-P99999999999W",
    "P99999999999W",
    "-PT9223372036854775807S",
    "PT9223372036854775807S",
    "P9223372036854775807DT9223372036854775807S",
    "P99999999999999999999D",
    "P1DT",
];

const RULES: &[&str] = &[
    "FREQ=DAILY",
    "FREQ=DAILY;COUNT=0",
    "FREQ=DAILY;COUNT=4294967295",
    "FREQ=DAILY;INTERVAL=0",
    "FREQ=DAILY;INTERVAL=65535",
    "FREQ=DAILY;INTERVAL=70000",
    "FREQ=DAILY;UNTIL=00000101",
    "FREQ=DAILY;UNTIL=99991231T235959Z",
    "FREQ=DAILY;UNTIL=never",
    "FREQ=WEEKLY;INTERVAL=65535;BYDAY=MO",
    "FREQ=MONTHLY;INTERVAL=65535;BYMONTHDAY=31",
    "FREQ=MONTHLY;BYDAY=-5MO;BYSETPOS=-1",
    "FREQ=YEARLY",
    "FREQ=YEARLY;INTERVAL=4000",
    "FREQ=YEARLY;INTERVAL=65535",
    "FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=30",
    "FREQ=YEARLY;BYWEEKNO=53",
    "FREQ=YEARLY;BYYEARDAY=-366",
    "FREQ=HOURLY;INTERVAL=65535",
    "every day",
];

const PLACES: &[&str] = &[
    "geo:38.7,-9.1?u=100",
    "geo:nan,nan?u=100",
    "geo:inf,-inf?u=4294967295",
    "geo:1e308,-1e308?u=0",
];

const NUMBERS: &[&str] = &["0", "7", "9223372036854775807", "-9223372036854775808"];

/// Picks from the lists above: a linear congruential generator, with the
/// constants of Knuth's MMIX.
struct Picks(u64);

impl Picks {
    fn below(&mut self, n: usize) -> usize {
        self.0 = (self.0)
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % n
    }

    fn from(&mut self, values: &[&'static str]) -> &'static str {
        values[self.below(values.len())]
    }

    /// One time in `n`.
    fn once_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// A resource with one task, its UID `uid`.
pub fn task(uid: &str, seed: u64) -> String {
    let mut p = Picks(seed);
    let mut lines = vec![format!("SUMMARY:Odd {seed}")];
    if !p.once_in(8) {
        lines.push(format!("DUE{}", p.from(DATES)));
    }
    if p.once_in(2) {
        lines.push(format!("RRULE:{}", p.from(RULES)));
    }
    if p.once_in(3) {
        lines.push(format!("X-APPLE-SORT-ORDER:{}", p.from(NUMBERS)));
        lines.push(format!("PRIORITY:{}", p.from(NUMBERS)));
    }
    alarms(&mut p, &mut lines);
    if p.once_in(4) {
        lines.extend([
            "BEGIN:VALARM".into(),
            "X-APPLE-PROXIMITY:ARRIVE".into(),
            format!("X-APPLE-STRUCTURED-LOCATION;VALUE=URI:{}", p.from(PLACES)),
            "END:VALARM".into(),
        ]);
    }
    resource("VTODO", uid, &lines)
}

/// A resource with one event, its UID `uid`.
pub fn event(uid: &str, seed: u64) -> String {
    let mut p = Picks(seed);
    let mut lines = vec![
        format!("SUMMARY:Odd {seed}"),
        format!("DTSTART{}", p.from(DATES)),
    ];
    match p.below(3) {
        0 => lines.push(format!("DTEND{}", p.from(DATES))),
        1 => lines.push(format!("DURATION:{}", p.from(DURATIONS))),
        _ => {}
    }
    if p.once_in(2) {
        lines.push(format!("RRULE:{}", p.from(RULES)));
    }
    alarms(&mut p, &mut lines);
    resource("VEVENT", uid, &lines)
}

fn alarms(p: &mut Picks, lines: &mut Vec<String>) {
    for _ in 0..p.below(3) {
        let trigger = match p.below(4) {
            0 => format!(";VALUE=DATE-TIME{}", p.from(DATES)),
            1 => format!(";RELATED=END:{}", p.from(DURATIONS)),
            _ => format!(":{}", p.from(DURATIONS)),
        };
        lines.extend([
            "BEGIN:VALARM".into(),
            "ACTION:DISPLAY".into(),
            format!("TRIGGER{trigger}"),
            "END:VALARM".into(),
        ]);
    }
}

fn resource(kind: &str, uid: &str, lines: &[String]) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:{kind}\r\nUID:{uid}\r\n{}\r\nEND:{kind}\r\nEND:VCALENDAR\r\n",
        lines.join("\r\n")
    )
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
    use chrono_tz::Tz;

    use crate::caldav::RemoteList;
    use crate::fmt;
    use crate::store::{Query, Store, View};
    use crate::task::Edit;
    use crate::time::{Trigger, When};

    const LIST: &str = "/cal/inbox/";
    const HREF: &str = "/cal/inbox/odd.ics";
    const FILES: u64 = 400;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 14, 16, 0, 0).unwrap()
    }

    fn store() -> Store {
        let mut store = Store::in_memory("America/New_York".parse().unwrap()).unwrap();
        let list = RemoteList {
            href: LIST.into(),
            name: "Inbox".into(),
            color: None,
            order: None,
            sync_token: None,
            ctag: None,
            writable: true,
        };
        store.apply_lists(std::slice::from_ref(&list)).unwrap();
        store.apply_calendars(&[list]).unwrap();
        store
    }

    /// Runs `with` on each file, and names the ones it panics on.
    fn each(file: fn(&str, u64) -> String, mut with: impl FnMut(&str)) {
        let bad: Vec<String> = (0..FILES)
            .map(|seed| file("odd", seed))
            .filter(|file| catch_unwind(AssertUnwindSafe(|| with(file))).is_err())
            .collect();
        assert!(bad.is_empty(), "{} files, as\n{}", bad.len(), bad[0]);
    }

    #[test]
    fn a_task_on_the_server_can_hold_anything_and_be_stored_read_and_changed() {
        let mut store = store();
        let zone: Tz = store.zone();
        let tomorrow = NaiveDate::from_ymd_opt(2026, 9, 15).unwrap();
        let changes = [
            Edit::Rrule(Some("FREQ=DAILY".into())),
            Edit::Due(Some(When::Date { date: tomorrow })),
            Edit::Due(Some(When::Utc { at: now() })),
            Edit::Alarms(vec![Trigger::Relative {
                offset: Duration::minutes(-30),
                from_due: false,
            }]),
        ];
        each(super::task, |file| {
            assert!(store.put_server(LIST, HREF, "1", file, now()).unwrap());
            store.with_alarms().unwrap();
            let open = Query {
                view: View::Open,
                list: None,
                text: None,
                limit: None,
            };
            let rows = store.query(&open, tomorrow).unwrap();
            for task in rows.iter().map(|r| &r.task) {
                let local = now().with_timezone(&zone);
                task.unacknowledged_alarms(zone);
                task.due.as_ref().map(|d| fmt::due_label(d, local));
                let rule = task.rrule.as_deref().unwrap_or_default();
                fmt::repeat_label(rule, task.due.as_ref(), zone);
            }
            for _ in 0..3 {
                let had_due = store.get(HREF).unwrap().unwrap().task.due.is_some();
                // A rule that cannot be followed is refused.
                let Ok(row) = store.complete(HREF, now()) else {
                    break;
                };
                assert_eq!(row.task.due.is_some(), had_due, "{:?}", row.task);
            }
            store.duplicate(HREF, now()).unwrap();
            for change in &changes {
                store
                    .edit(HREF, std::slice::from_ref(change), now())
                    .unwrap();
            }
            store.put_server(LIST, HREF, "2", file, now()).unwrap();
            for row in store.list_tasks(LIST).unwrap() {
                store.forget(&row.href).unwrap();
            }
        });
    }

    #[test]
    fn an_event_on_the_server_can_hold_anything_and_be_drawn_and_rung() {
        let store = store();
        each(super::event, |file| {
            store.put_event(LIST, HREF, "1", file).unwrap();
            for (y, m, d) in [(1, 1, 2), (2026, 9, 14), (9999, 12, 31)] {
                store
                    .events_on(NaiveDate::from_ymd_opt(y, m, d).unwrap())
                    .unwrap();
            }
            store
                .event_alarms(now() - Duration::hours(12), now() + Duration::minutes(1))
                .unwrap();
        });
    }
}
