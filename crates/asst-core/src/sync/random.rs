//! Random runs of a phone, this machine and a bad connection, checked
//! against a model of what he should end up with. A sync rule that breaks
//! does so silently, and mostly where two things meet that no other test
//! puts together.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{Datelike, NaiveDate, Utc};
use chrono_tz::Tz;

use super::fake::Server;
use super::*;
use crate::store::Row;
use crate::task::{Edit, Status};
use crate::time::When;

const LISTS: [(&str, &str); 2] = [("/cal/inbox/", "Inbox"), ("/cal/work/", "Work")];

#[derive(Debug, Clone, PartialEq)]
struct Want {
    list: String,
    title: String,
    notes: Option<String>,
    priority: u8,
    /// The day of the month it is due.
    day: u32,
    repeats: bool,
    done: bool,
}

impl Want {
    fn of(list: &str, t: &Task) -> Want {
        Want {
            list: list.into(),
            title: t.summary.clone(),
            notes: t.description.clone(),
            priority: t.priority,
            day: match &t.due {
                Some(When::Date { date }) => date.day(),
                other => panic!("due {other:?}"),
            },
            repeats: t.rrule.is_some(),
            done: t.status == Status::Completed,
        }
    }
}

/// What happened to a task since both sides last had the same.
#[derive(Default)]
struct Since {
    /// The titles that nobody replaced after seeing them, and whether the
    /// phone wrote them. Any of them may be the one that stays.
    titles: Vec<(bool, String)>,
    /// The last title he gave it here.
    his: Option<String>,
    /// That title was sent and no answer came. When the phone then replaces
    /// it, nothing here can tell that from a phone that never saw it.
    unanswered: bool,
    deleted: bool,
    /// The phone moved it, or both sides did at once and left it in two lists.
    /// A move on the phone ends an edit made here at the same time.
    phone_moved: bool,
}

impl Since {
    fn of(phone: bool, title: &str) -> Since {
        Since {
            titles: vec![(phone, title.into())],
            ..Since::default()
        }
    }

    /// He writes a title here while `shown` is the one he sees.
    fn title_here(&mut self, shown: &str, title: &str) {
        self.titles.retain(|(phone, t)| *phone && t != shown);
        self.titles.push((false, title.into()));
        self.his = Some(title.into());
        self.unanswered = false;
    }

    fn title_on_the_phone(&mut self, shown: &str, title: &str) {
        let unanswered = self.unanswered;
        self.titles
            .retain(|(phone, t)| !*phone && (t != shown || unanswered));
        self.titles.push((true, title.into()));
    }

    /// A file with this title was sent, and no answer came.
    fn no_answer(&mut self, title: &str) {
        if self.his.as_deref() == Some(title) {
            self.unanswered = true;
            if self.titles.iter().all(|(phone, _)| *phone) {
                self.titles.push((false, title.into()));
            }
        }
    }
}

/// By list and UID: a task is in a list once.
type Tasks = BTreeMap<(String, String), Want>;

struct World {
    server: Server,
    store: Mutex<Store>,
    random: Mutex<u64>,
    count: Mutex<u32>,
    /// UIDs in the order they were made. They are random, so whatever a run
    /// depends on goes by this order, and a seed repeats its run.
    made: Mutex<Vec<String>>,
    /// What every task should be, by UID.
    model: Mutex<BTreeMap<String, Want>>,
    since: Mutex<BTreeMap<String, Since>>,
    /// While set, requests fail and things happen during them.
    chaos: AtomicBool,
    /// The phone also deletes tasks and moves them. That ends an edit made
    /// here at the same time, so the model no longer says what is right.
    phone_removes: bool,
    log: Mutex<Vec<String>>,
}

fn task(data: &str) -> Task {
    Task::from_ical(&Ical::parse(data)).unwrap()
}

impl World {
    fn new(seed: u64, phone_removes: bool) -> World {
        let server = Server::default();
        for (href, name) in LISTS {
            server.add_list(href, name);
        }
        let zone: Tz = "America/New_York".parse().unwrap();
        World {
            server,
            store: Mutex::new(Store::in_memory(zone).unwrap()),
            random: Mutex::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            count: Mutex::default(),
            made: Mutex::default(),
            model: Mutex::default(),
            since: Mutex::default(),
            chaos: AtomicBool::new(false),
            phone_removes,
            log: Mutex::default(),
        }
    }

    fn say(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    /// A number below `n` (xorshift).
    fn roll(&self, n: usize) -> usize {
        let mut x = self.random.lock().unwrap();
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        ((*x >> 11) % n as u64) as usize
    }

    fn next(&self) -> u32 {
        let mut n = self.count.lock().unwrap();
        *n += 1;
        *n
    }

    fn made(&self, uid: &str) -> Option<usize> {
        self.made.lock().unwrap().iter().position(|u| u == uid)
    }

    /// The server's files, in a repeatable order.
    fn files(&self) -> Vec<(String, String)> {
        let mut files = self.server.files();
        files.sort_by_cached_key(|(href, data)| (self.made(&task(data).uid), href.clone()));
        files
    }

    /// What happened, with a number for each UID.
    fn log(&self) -> String {
        let made = self.made.lock().unwrap();
        let log = self.log.lock().unwrap().join("\n");
        made.iter()
            .enumerate()
            .fold(log, |log, (n, uid)| log.replace(uid, &format!("<{n}>")))
    }

    fn want(&self, row: &Row) {
        self.made.lock().unwrap().push(row.task.uid.clone());
        let want = Want::of(&row.list, &row.task);
        self.model
            .lock()
            .unwrap()
            .insert(row.task.uid.clone(), want);
        let since = Since::of(false, &row.task.summary);
        self.since
            .lock()
            .unwrap()
            .insert(row.task.uid.clone(), since);
    }

    fn note(&self, uid: &str, note: impl FnOnce(&mut Since)) {
        if let Some(since) = self.since.lock().unwrap().get_mut(uid) {
            note(since);
        }
    }

    fn change(&self, uid: &str, change: impl FnOnce(&mut Want)) {
        if let Some(want) = self.model.lock().unwrap().get_mut(uid) {
            change(want);
        }
    }

    /// Something he does here.
    fn act(&self) {
        let mut s = self.store.lock().unwrap();
        let now = Utc::now();
        let mut shown: Vec<Row> = LISTS
            .iter()
            .flat_map(|(list, _)| s.list_tasks(list).unwrap())
            .collect();
        shown.sort_by_key(|r| (self.made(&r.task.uid), r.list.clone()));
        let what = self.roll(12);
        if what < 3 || shown.is_empty() {
            let date = NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
            let mut edits = vec![
                Edit::Summary(format!("new {}", self.next())),
                Edit::Due(Some(When::Date { date })),
            ];
            if self.roll(2) == 0 {
                edits.push(Edit::Rrule(Some("FREQ=DAILY".into())));
            }
            let row = s.create(LISTS[self.roll(2)].1, &edits, now).unwrap();
            self.say(format!("create {}", row.href));
            return self.want(&row);
        }
        let row = &shown[self.roll(shown.len())];
        let (href, uid) = (&row.href, &row.task.uid);
        self.say(format!("{what} on {href} {}", row.task.summary));
        match what {
            3 | 4 => {
                let priority = (self.next() % 9 + 1) as u8;
                s.edit(href, &[Edit::Priority(priority)], now).unwrap();
                self.change(uid, |w| w.priority = priority);
            }
            5 if !row.task.is_open() => {
                s.edit(href, &[Edit::Reopen], now).unwrap();
                self.change(uid, |w| w.done = false);
            }
            5 | 6 if row.task.is_open() => {
                let before: BTreeSet<String> = s.uids().unwrap().into_iter().collect();
                s.complete(href, now).unwrap();
                self.change(uid, |w| match w.repeats {
                    true => w.day += 1,
                    false => w.done = true,
                });
                for copy in s.uids().unwrap() {
                    if !before.contains(&copy) {
                        self.want(&s.find(&copy).unwrap());
                    }
                }
            }
            7 => {
                s.delete(href).unwrap();
                self.model.lock().unwrap().remove(uid);
                self.note(uid, |since| since.deleted = true);
            }
            8 | 9 => {
                let to = LISTS.iter().find(|(list, _)| *list != row.list).unwrap();
                s.move_to(href, to.1).unwrap();
                self.change(uid, |w| w.list = to.0.into());
            }
            10 | 11 => {
                let title = format!("here {}", self.next());
                self.say(format!("  title {title}"));
                s.edit(href, &[Edit::Summary(title.clone())], now).unwrap();
                self.note(uid, |since| since.title_here(&row.task.summary, &title));
            }
            _ => {}
        }
    }

    /// Something he does on the phone.
    fn phone(&self) {
        let files = self.files();
        if files.is_empty() {
            return;
        }
        let (href, data) = &files[self.roll(files.len())];
        let old = task(data);
        match self.roll(6) {
            0 if self.phone_removes => {
                self.say(format!("phone deletes {href}"));
                self.server.remove_external(href);
                self.note(&old.uid, |since| since.deleted = true);
            }
            1 | 2 if self.phone_removes => {
                let (from, name) = href.rsplit_once('/').unwrap();
                let to = LISTS.iter().find(|(list, _)| !list.starts_with(from));
                let name = match self.roll(2) {
                    0 => name.to_string(),
                    _ => format!("phone-{}.ics", self.next()),
                };
                let to = format!("{}{name}", to.unwrap().0);
                // The server takes a UID once in a list, and no file twice.
                let twin = |(h, d): &(String, String)| {
                    *h == to || (!h.starts_with(from) && task(d).uid == old.uid)
                };
                if !files.iter().any(twin) {
                    self.say(format!("phone moves {href} to {to}"));
                    self.server.remove_external(href);
                    self.server.put_external(&to, data);
                    self.note(&old.uid, |since| since.phone_moved = true);
                }
            }
            3 => {
                let notes = format!("notes {}", self.next());
                self.say(format!("phone writes {notes} on {href}"));
                let mut ical = Ical::parse(data);
                let edit = Edit::Description(Some(notes.clone()));
                let zone = chrono_tz::UTC;
                crate::task::apply(&mut ical, &[edit], Utc::now(), zone).unwrap();
                self.server.put_external(href, &ical.to_string());
                self.change(&old.uid, |w| w.notes = Some(notes));
            }
            _ => {
                let title = format!("phone {}", self.next());
                self.say(format!("phone titles {href} {title}"));
                let line = |title: &str| format!("SUMMARY:{title}\r\n");
                let data = data.replace(&line(&old.summary), &line(&title));
                self.server.put_external(href, &data);
                self.note(&old.uid, |since| {
                    since.title_on_the_phone(&old.summary, &title);
                });
            }
        }
    }

    /// He does something while a request is on its way.
    fn meanwhile(&self) {
        if self.chaos.load(Ordering::SeqCst) {
            match self.roll(16) {
                0..=4 => self.act(),
                5 | 6 => self.phone(),
                _ => {}
            }
        }
    }

    /// One request: it may not arrive, and its answer may not either.
    async fn ask<T>(
        &self,
        request: String,
        answer: impl Future<Output = Result<T, RemoteError>>,
    ) -> Result<T, RemoteError> {
        self.say(format!("> {request}"));
        self.meanwhile();
        let fails = |chance: usize| self.chaos.load(Ordering::SeqCst) && self.roll(chance) == 0;
        let failure = |status: u16| match self.roll(2) {
            0 => RemoteError::Network("cut".into()),
            _ => RemoteError::Status(status),
        };
        if fails(8) {
            self.say("  did not arrive".into());
            return Err(failure(503));
        }
        let answer = answer.await;
        self.meanwhile();
        if answer.is_ok() && fails(8) {
            self.say("  arrived, no answer".into());
            return Err(failure(502));
        }
        if let Err(e) = &answer {
            self.say(format!("  {e}"));
        }
        answer
    }

    /// Fail unless both sides have the same, and what they should.
    fn check(&self) -> Result<(), String> {
        let mut here = Tasks::new();
        for (list, _) in LISTS {
            for row in self.store.lock().unwrap().list_tasks(list).unwrap() {
                let key = (list.to_string(), row.task.uid.clone());
                if let Some(twin) = here.insert(key, Want::of(list, &row.task)) {
                    return Err(format!("twice here: {twin:?}"));
                }
            }
        }
        let mut there = Tasks::new();
        for (href, data) in self.server.files() {
            let list = LISTS.iter().find(|(l, _)| href.starts_with(l)).unwrap().0;
            let t = task(&data);
            there.insert((list.into(), t.uid.clone()), Want::of(list, &t));
        }
        // What a task is called here, as long as that is one of the titles
        // it may have.
        let mut titles = BTreeMap::new();
        for (uid, since) in self.since.lock().unwrap().iter() {
            if since.deleted {
                continue;
            }
            let Some((_, shown)) = here.iter().find(|((_, u), _)| u == uid) else {
                return Err(format!("nobody deleted {uid}, and it is gone"));
            };
            let right = since.titles.iter().any(|(_, t)| *t == shown.title);
            if !right && !since.phone_moved {
                return Err(format!("{uid} {shown:?}, not one of {:?}", since.titles));
            }
            titles.insert(uid.clone(), shown.title.clone());
        }
        let model = self.model.lock().unwrap();
        let right = model
            .iter()
            .map(|(uid, w)| {
                let title = titles.get(uid).unwrap_or(&w.title).clone();
                let want = Want { title, ..w.clone() };
                ((w.list.clone(), uid.clone()), want)
            })
            .collect();
        let differ = |name: &str, a: &Tasks, b: &Tasks| {
            let key = a.keys().chain(b.keys()).find(|k| a.get(k) != b.get(k));
            key.map_or(Ok(()), |k| {
                Err(format!("{name} {k:?}: {:?} and {:?}", a.get(k), b.get(k)))
            })
        };
        differ("here and on the server", &here, &there)?;
        match self.phone_removes {
            true => Ok(()),
            false => differ("here and as it should be", &here, &right),
        }
    }

    /// Both sides have the same and have seen it.
    fn settled(&self) {
        let store = self.store.lock().unwrap();
        let rows = LISTS.iter().flat_map(|(l, _)| store.list_tasks(l).unwrap());
        let mut since = BTreeMap::new();
        for row in rows {
            let twice = since.contains_key(&row.task.uid);
            let mut of = Since::of(true, &row.task.summary);
            of.phone_moved = twice;
            since.insert(row.task.uid, of);
        }
        *self.since.lock().unwrap() = since;
    }

    /// A file was sent; note it when nobody knows whether it arrived.
    fn sent<T>(&self, ics: &str, answer: Result<T, RemoteError>) -> Result<T, RemoteError> {
        if let Err(RemoteError::Network(_) | RemoteError::Status(502 | 503)) = answer {
            let sent = task(ics);
            self.note(&sent.uid, |since| since.no_answer(&sent.summary));
        }
        answer
    }
}

impl Remote for World {
    async fn collections(&self) -> Result<Home, RemoteError> {
        let request = "PROPFIND".to_string();
        self.ask(request, async { self.server.collections().await })
            .await
    }
    async fn changes(&self, list: &str, token: Option<&str>) -> Result<Changes, RemoteError> {
        let request = format!("REPORT {list}");
        let answer = async {
            let mut changes = self.server.changes(list, token).await?;
            let files = self.files();
            let place = |href: &String| files.iter().position(|(h, _)| h == href);
            changes.changed.sort_by_key(|(href, _)| place(href));
            Ok(changes)
        };
        self.ask(request, answer).await
    }
    async fn fetch(&self, list: &str, hrefs: &[String]) -> Result<Vec<Fetched>, RemoteError> {
        let request = format!("GET {hrefs:?}");
        self.ask(request, async { self.server.fetch(list, hrefs).await })
            .await
    }
    async fn create(&self, href: &str, ics: &str) -> Result<Option<String>, RemoteError> {
        let request = format!("PUT new {href}");
        let answer = async { self.server.create(href, ics).await };
        self.sent(ics, self.ask(request, answer).await)
    }
    async fn update(
        &self,
        href: &str,
        ics: &str,
        etag: &str,
    ) -> Result<Option<String>, RemoteError> {
        let request = format!("PUT {href}");
        let answer = async { self.server.update(href, ics, etag).await };
        self.sent(ics, self.ask(request, answer).await)
    }
    async fn delete(&self, href: &str, etag: &str) -> Result<(), RemoteError> {
        let request = format!("DELETE {href}");
        self.ask(request, async { self.server.delete(href, etag).await })
            .await
    }
}

/// Several rounds of chaos, each followed by a quiet time in which both
/// sides have to come to the same.
async fn run(w: &World) -> Result<(), String> {
    sync(&w.store, w).await.unwrap();
    for _ in 0..4 {
        w.chaos.store(true, Ordering::SeqCst);
        for _ in 0..12 {
            match w.roll(5) {
                0..=2 => w.act(),
                3 => w.phone(),
                _ => {
                    let _ = sync(&w.store, w).await;
                }
            }
        }
        w.chaos.store(false, Ordering::SeqCst);
        w.say("quiet".into());
        for _ in 0..4 {
            sync(&w.store, w).await.unwrap();
        }
        let last = sync(&w.store, w).await.unwrap();
        if last != Report::default() || !w.store.lock().unwrap().pending().unwrap().is_empty() {
            return Err(format!("never settles: {last:?}"));
        }
        w.check()?;
        w.settled();
    }
    Ok(())
}

async fn runs(phone_removes: bool) {
    const RUNS: u64 = 40;
    for seed in 1..=RUNS {
        let w = World::new(seed, phone_removes);
        if let Err(e) = run(&w).await {
            let log = w.log();
            panic!("seed {seed}, phone_removes {phone_removes}: {e}\n{log}");
        }
    }
}

#[tokio::test]
async fn nothing_either_side_did_is_lost_or_done_twice() {
    runs(false).await;
}

#[tokio::test]
async fn both_sides_come_to_the_same_when_the_phone_deletes_and_moves() {
    runs(true).await;
}
