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
use super::tests::an_hour_passes;
use super::*;
use crate::store::Row;
use crate::task::{Edit, Status};
use crate::time::When;

const INBOX: &str = "/cal/inbox/";
/// A list that some runs have and that can never be read. Nobody uses it.
const BROKEN: &str = "/cal/broken/";
/// How many runs of each kind `cargo test` does. ASST_RUNS sets another
/// number, for a change to sync.rs or store.rs: thousands take a minute.
const RUNS: u64 = 40;

/// What the phone does beside writing titles and notes.
#[derive(Debug, Clone, Copy)]
struct Phone {
    moves: bool,
    /// Tasks, and whole lists.
    deletes: bool,
}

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
struct Since {
    /// What he had here when both sides last had the same, in each row.
    before: Vec<Want>,
    /// What either side gave each field, and the lists it was moved to.
    given: Vec<(Field, String)>,
    /// The titles that nobody replaced after seeing them, and whether the
    /// phone wrote them. Any of them may be the one that stays.
    titles: Vec<(bool, String)>,
    /// The last title he gave it here.
    his: Option<String>,
    /// That title was sent and no answer came. When the phone then replaces
    /// it, nothing here can tell that from a phone that never saw it.
    unanswered: bool,
    /// Here or on the phone, by itself or with its list.
    deleted: bool,
    /// He changed it while a pull that was cut short showed it in the list it
    /// was in and in the one the phone moved it to. Which of two changes to
    /// one field came last is not kept across rows: a text that he typed
    /// earlier can win over a later one, and it is the later one that is lost.
    /// What still holds is that a field he or the phone gave a value has one
    /// of those, not the one it had before.
    twice: bool,
    /// He moved it here. With `twice`, the row he moved and the other one
    /// may both stay.
    moved: bool,
    /// Two rows of it met in one list: the phone took it back to one that it
    /// was in before, or he moved both rows to one. With `twice`, what one of
    /// them was given can be lost, since nothing says that they are one task.
    met: bool,
    /// The lists that the phone moved it to. Where both sides move it, his
    /// list is the right one, but the phone may have moved it on from there.
    phone_lists: Vec<String>,
}

/// A field of `Want`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Field {
    List,
    Title,
    Notes,
    Priority,
    Day,
    Done,
}

impl Field {
    const ALL: [Field; 6] = [
        Field::List,
        Field::Title,
        Field::Notes,
        Field::Priority,
        Field::Day,
        Field::Done,
    ];

    fn of(self, w: &Want) -> String {
        match self {
            Field::List => w.list.clone(),
            Field::Title => w.title.clone(),
            Field::Notes => format!("{:?}", w.notes),
            Field::Priority => w.priority.to_string(),
            Field::Day => w.day.to_string(),
            Field::Done => w.done.to_string(),
        }
    }
}

impl Since {
    fn of(phone: bool, before: Want) -> Since {
        Since {
            titles: vec![(phone, before.title.clone())],
            before: vec![before],
            given: Vec::new(),
            his: None,
            unanswered: false,
            deleted: false,
            twice: false,
            moved: false,
            met: false,
            phone_lists: Vec::new(),
        }
    }

    /// The task went from `old` to `new` in one place.
    fn gave(&mut self, old: &Want, new: &Want) {
        let changed = Field::ALL.into_iter().filter(|f| f.of(old) != f.of(new));
        self.given.extend(changed.map(|f| (f, f.of(new))));
    }

    /// The first field that none of these rows has as somebody gave it.
    fn lost(&self, rows: &[&Want]) -> Option<Field> {
        if self.met || self.before.len() > 1 {
            return None;
        }
        Field::ALL.into_iter().find(|field| {
            let mut given = self.given.iter().filter(|(f, _)| f == field).peekable();
            let has = |value: &str| rows.iter().any(|w| field.of(w) == value);
            match given.peek() {
                None => !has(&field.of(&self.before[0])),
                Some(_) => !given.any(|(_, value)| has(value)),
            }
        })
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
    phone_does: Phone,
    phone_titles: Mutex<PhoneTitles>,
    log: Mutex<Vec<String>>,
}

/// Whether he or the phone can put a task in the list.
fn usable(list: &str) -> bool {
    list != BROKEN
}

/// The titles that the phone wrote since both sides last had the same.
#[derive(Default)]
struct PhoneTitles {
    /// Where the log ended then.
    end: i64,
    /// All of them, with the task's UID.
    all: Vec<(String, String)>,
    /// The ones that he saw here, or that the phone itself replaced.
    seen: BTreeSet<String>,
    /// The tasks that one side deleted, whose titles went with them. In a
    /// list that he moved it to, a task lives on.
    deleted: BTreeSet<String>,
    /// The tasks that he changed while they showed `twice`. When he moves
    /// both rows to one list, one title gives way and the log may not say so,
    /// or has his own.
    twice: BTreeSet<String>,
}

fn task(data: &str) -> Task {
    Task::from_ical(&Ical::parse(data)).unwrap()
}

impl World {
    fn new(seed: u64, phone_does: Phone) -> World {
        let server = Server::with_list(INBOX, "Inbox");
        server.add_list("/cal/work/", "Work");
        server.add_list("/cal/errands/", "Errands");
        if seed.is_multiple_of(3) {
            server.add_list(BROKEN, "Broken");
            *server.unreadable.lock().unwrap() = Some((BROKEN.into(), 503));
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
            phone_does,
            phone_titles: Mutex::default(),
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

    /// Where a file goes in a repeatable order: its name has a random UID in
    /// it, or a number of the phone's.
    fn place(&self, href: &str) -> (Option<usize>, String) {
        let made = self.made.lock().unwrap();
        (made.iter().position(|u| href.contains(u)), href.into())
    }

    /// The tasks he sees, in a repeatable order.
    fn rows(&self, s: &Store) -> Vec<Row> {
        let lists = s.lists().unwrap();
        let mut rows: Vec<Row> = lists
            .iter()
            .flat_map(|l| s.list_tasks(&l.href).unwrap())
            .collect();
        rows.sort_by_key(|r| (self.made(&r.task.uid), self.place(&r.href)));
        rows
    }

    /// The server's files, in a repeatable order.
    fn files(&self) -> Vec<(String, String)> {
        let mut files = self.server.files();
        files.sort_by_cached_key(|(href, data)| (self.made(&task(data).uid), href.clone()));
        files
    }

    /// A text with a number for each UID.
    fn numbered(&self, text: &str) -> String {
        let made = self.made.lock().unwrap();
        made.iter().enumerate().fold(text.into(), |text, (n, uid)| {
            text.replace(uid, &format!("<{n}>"))
        })
    }

    fn want(&self, row: &Row) {
        self.made.lock().unwrap().push(row.task.uid.clone());
        let want = Want::of(&row.list, &row.task);
        self.model
            .lock()
            .unwrap()
            .insert(row.task.uid.clone(), want.clone());
        let since = Since::of(false, want);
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

    fn deleted(&self, uid: &str) {
        self.note(uid, |since| since.deleted = true);
        let mut titles = self.phone_titles.lock().unwrap();
        titles.deleted.insert(uid.into());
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
        let shown = self.rows(&s);
        let titles = shown.iter().map(|r| r.task.summary.clone());
        self.phone_titles.lock().unwrap().seen.extend(titles);
        let mut lists = s.lists().unwrap();
        lists.retain(|l| usable(&l.href));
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
            let row = s.create(&lists[self.roll(lists.len())].href, &edits, now);
            let row = row.unwrap();
            self.say(format!("create {}", row.href));
            return self.want(&row);
        }
        let row = &shown[self.roll(shown.len())];
        let (href, uid) = (&row.href, &row.task.uid);
        if shown.iter().filter(|r| r.task.uid == *uid).count() > 1 {
            self.note(uid, |since| since.twice = true);
            self.phone_titles.lock().unwrap().twice.insert(uid.clone());
        }
        self.say(format!("{what} on {href} {}", row.task.summary));
        let mut at = href.clone();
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
                self.deleted(uid);
            }
            8 | 9 => {
                let to = &lists[self.roll(lists.len())].href;
                self.say(format!("  to {to}"));
                at = s.move_to(href, to).unwrap().href;
                let mut others = shown
                    .iter()
                    .filter(|r| r.task.uid == *uid && r.href != *href);
                let meets = others.any(|r| r.list == *to);
                self.note(uid, |since| {
                    since.moved |= *to != row.list;
                    since.met |= meets;
                });
                self.change(uid, |w| w.list = to.clone());
            }
            10 | 11 => {
                let title = format!("here {}", self.next());
                self.say(format!("  title {title}"));
                s.edit(href, &[Edit::Summary(title.clone())], now).unwrap();
                self.note(uid, |since| since.title_here(&row.task.summary, &title));
            }
            _ => {}
        }
        if let Some(now) = s.get(&at).unwrap() {
            let old = Want::of(&row.list, &row.task);
            let new = Want::of(&now.list, &now.task);
            // Two completions, one on each row, are two days.
            let day = self.model.lock().unwrap().get(uid).map(|w| w.day);
            self.note(uid, |since| {
                since.gave(&old, &new);
                if let Some(day) = day.filter(|_| old.day != new.day) {
                    since.given.push((Field::Day, day.to_string()));
                }
            });
        }
    }

    /// He deletes a list on the phone and makes another.
    fn phone_deletes_a_list(&self) {
        let mut lists = self.server.list_hrefs();
        lists.retain(|l| l != INBOX && usable(l));
        let list = &lists[self.roll(lists.len())];
        for (href, data) in self.files() {
            if href.starts_with(list) {
                self.deleted(&task(&data).uid);
            }
        }
        let purged = self.roll(2) == 0;
        self.say(format!("phone deletes the list {list}, purged: {purged}"));
        match purged {
            true => self.server.purge_list(list),
            false => self.server.trash_list(list),
        }
        let n = self.next();
        self.server
            .add_list(&format!("/cal/{n}/"), &format!("List {n}"));
    }

    /// Something he does on the phone.
    fn phone(&self) {
        if self.phone_does.deletes && self.roll(15) == 0 {
            self.phone_deletes_a_list();
        }
        let files = self.files();
        if files.is_empty() {
            return;
        }
        let (href, data) = &files[self.roll(files.len())];
        let old = task(data);
        match self.roll(6) {
            0 if self.phone_does.deletes => {
                self.say(format!("phone deletes {href}"));
                self.server.remove_external(href);
                self.deleted(&old.uid);
            }
            1 | 2 if self.phone_does.moves => {
                let (_, name) = href.rsplit_once('/').unwrap();
                let mut lists = self.server.list_hrefs();
                lists.retain(|l| !href.starts_with(l.as_str()) && usable(l));
                let list = &lists[self.roll(lists.len())];
                let to = match self.roll(2) {
                    0 => format!("{list}{name}"),
                    _ => format!("{list}phone-{}.ics", self.next()),
                };
                // The server takes a UID once in a list, and no file twice.
                let twin = |(h, d): &(String, String)| {
                    *h == to || (h.starts_with(list) && task(d).uid == old.uid)
                };
                if !files.iter().any(twin) {
                    self.say(format!("phone moves {href} to {to}"));
                    self.server.remove_external(href);
                    self.server.put_external(&to, data);
                    self.note(&old.uid, |since| {
                        let been = since.given.iter().any(|(_, value)| value == list);
                        since.met |= been || since.before.iter().any(|w| w.list == *list);
                        since.phone_lists.push(list.clone());
                        since.given.push((Field::List, list.clone()));
                    });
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
                let given = (Field::Notes, format!("{:?}", Some(&notes)));
                self.note(&old.uid, |since| since.given.push(given));
                self.change(&old.uid, |w| w.notes = Some(notes));
            }
            _ => {
                let title = format!("phone {}", self.next());
                self.say(format!("phone titles {href} {title}"));
                let line = |title: &str| format!("SUMMARY:{title}\r\n");
                let data = data.replace(&line(&old.summary), &line(&title));
                self.server.put_external(href, &data);
                {
                    let mut titles = self.phone_titles.lock().unwrap();
                    titles.seen.insert(old.summary.clone());
                    titles.all.push((old.uid.clone(), title.clone()));
                }
                self.note(&old.uid, |since| {
                    since.title_on_the_phone(&old.summary, &title);
                    since.given.push((Field::Title, title));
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
        let rows = self.rows(&self.store.lock().unwrap());
        let mut here = Tasks::new();
        for row in &rows {
            let key = (row.list.clone(), row.task.uid.clone());
            if let Some(twin) = here.insert(key, Want::of(&row.list, &row.task)) {
                return Err(format!("twice in a list: {twin:?}"));
            }
        }
        let mut there = Tasks::new();
        for (href, data) in self.server.files() {
            let list = &href[..=href.rfind('/').unwrap()];
            let t = task(&data);
            there.insert((list.into(), t.uid.clone()), Want::of(list, &t));
        }
        let mut keys = here.keys().chain(there.keys());
        if let Some(k) = keys.find(|k| here.get(k) != there.get(k)) {
            let (a, b) = (here.get(k), there.get(k));
            return Err(format!("here and on the server {k:?}: {a:?} and {b:?}"));
        }
        self.check_log(&here)?;
        let model = self.model.lock().unwrap();
        for (uid, since) in self.since.lock().unwrap().iter() {
            let of_it = here.iter().filter(|(key, _)| key.1 == *uid);
            let places: Vec<&Want> = of_it.map(|(_, want)| want).collect();
            if since.deleted {
                let only_here = !self.phone_does.moves && !self.phone_does.deletes;
                match places.is_empty() || !only_here {
                    true => continue,
                    false => return Err(format!("he deleted {uid}, and it is back")),
                }
            }
            let shown = match places.as_slice() {
                [] => return Err(format!("nobody deleted {uid}, and it is gone")),
                more if since.twice => {
                    if more.len() > 1 && !since.moved {
                        return Err(format!("in several lists: {more:?}"));
                    }
                    match since.lost(more) {
                        Some(Field::List) if self.phone_does.deletes => continue,
                        None => continue,
                        Some(field) => {
                            let given = &since.given;
                            return Err(format!("{uid} lost its {field:?}: {more:?} {given:?}"));
                        }
                    }
                }
                [one] => *one,
                more => return Err(format!("in several lists: {more:?}")),
            };
            if !since.titles.iter().any(|(_, t)| *t == shown.title) {
                return Err(format!("{uid} {shown:?}, not one of {:?}", since.titles));
            }
            let mut want = model[uid].clone();
            want.title = shown.title.clone();
            if since.phone_lists.contains(&shown.list) || self.phone_does.deletes {
                want.list = shown.list.clone();
            }
            if *shown != want {
                return Err(format!("{uid} is {shown:?}, and should be {want:?}"));
            }
        }
        Ok(())
    }

    /// The log has the phone's titles that he typed over without having seen
    /// them, and no text that is not the phone's.
    fn check_log(&self, here: &Tasks) -> Result<(), String> {
        let titles = self.phone_titles.lock().unwrap();
        let rows = self
            .store
            .lock()
            .unwrap()
            .replaced_since(titles.end)
            .unwrap();
        let mut kept = BTreeSet::new();
        for (_, old) in rows {
            let phones = titles.all.iter().any(|(_, title)| *title == old.text);
            if !phones && !titles.twice.contains(&old.uid) {
                return Err(format!("{old:?} is in the log, and not the phone's"));
            }
            kept.insert(old.text);
        }
        let told = |(uid, _): &&(String, String)| {
            !titles.deleted.contains(uid) && !titles.twice.contains(uid)
        };
        for (uid, title) in titles.all.iter().filter(told) {
            let mut tasks = here.iter().filter(|((_, u), _)| u == uid).peekable();
            let there = tasks.peek().is_none() || tasks.any(|(_, want)| want.title == *title);
            if !there && !titles.seen.contains(title) && !kept.contains(title) {
                return Err(format!("{title:?} of {uid} is not in the log"));
            }
        }
        Ok(())
    }

    /// Both sides have the same and have seen it.
    fn settled(&self) {
        let mut since = BTreeMap::new();
        let mut model = BTreeMap::new();
        for row in self.rows(&self.store.lock().unwrap()) {
            let uid = row.task.uid.clone();
            let want = Want::of(&row.list, &row.task);
            model.insert(uid.clone(), want.clone());
            let now = Since::of(true, want);
            if let Some(other) = since.insert(uid.clone(), now) {
                let two: &mut Since = since.get_mut(&uid).unwrap();
                (two.twice, two.moved) = (true, true);
                two.before.extend(other.before);
            }
        }
        *self.since.lock().unwrap() = since;
        *self.model.lock().unwrap() = model;
        *self.phone_titles.lock().unwrap() = PhoneTitles {
            end: self.store.lock().unwrap().log_end().unwrap(),
            ..PhoneTitles::default()
        };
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
            changes.changed.sort_by_key(|(href, _)| self.place(href));
            changes.removed.sort_by_key(|href| self.place(href));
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
            an_hour_passes(&w.store);
        }
        let mut last = sync(&w.store, w).await.unwrap();
        last.problems.retain(|p| !p.starts_with("reading Broken"));
        if last != Report::default() || !w.store.lock().unwrap().pending().unwrap().is_empty() {
            return Err(format!("never settles: {last:?}"));
        }
        w.check()?;
        w.settled();
    }
    Ok(())
}

/// Every run that fails is told, the one with the least to read last.
async fn runs(phone_does: Phone) {
    let runs = std::env::var("ASST_RUNS").map_or(RUNS, |n| n.parse().unwrap());
    let mut failed = Vec::new();
    for seed in 1..=runs {
        let w = World::new(seed, phone_does);
        if let Err(e) = run(&w).await {
            let log = w.log.lock().unwrap().join("\n");
            failed.push(w.numbered(&format!("seed {seed}: {e}\n{log}\n")));
        }
    }
    failed.sort_by_key(|log| std::cmp::Reverse(log.len()));
    let all = failed.join("\n");
    assert!(
        all.is_empty(),
        "{all}\n{} of {runs} runs failed, {phone_does:?}",
        failed.len()
    );
}

#[tokio::test]
async fn nothing_either_side_did_is_lost_or_done_twice() {
    runs(Phone {
        moves: false,
        deletes: false,
    })
    .await;
}

#[tokio::test]
async fn nothing_is_lost_or_done_twice_when_the_phone_moves_tasks() {
    runs(Phone {
        moves: true,
        deletes: false,
    })
    .await;
}

#[tokio::test]
async fn only_what_was_deleted_goes_when_the_phone_deletes_tasks_and_lists() {
    runs(Phone {
        moves: true,
        deletes: true,
    })
    .await;
}
