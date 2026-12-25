//! One sync round: send what changed here, then take what changed there.

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::sync::{Mutex, MutexGuard};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::caldav::{CalDav, Changes, Fetched, Home, RemoteError};
use crate::ical::Ical;
use crate::store::{ListRow, Op, Pending, Store, StoreError};
use crate::task::Task;

/// The server operations sync needs; `CalDav` in the app, a fake in tests.
pub trait Remote: Send + Sync {
    fn collections(&self) -> impl Future<Output = Result<Home, RemoteError>> + Send;
    fn changes(
        &self,
        list: &str,
        token: Option<&str>,
    ) -> impl Future<Output = Result<Changes, RemoteError>> + Send;
    fn fetch(
        &self,
        list: &str,
        hrefs: &[String],
    ) -> impl Future<Output = Result<Vec<Fetched>, RemoteError>> + Send;
    fn create(
        &self,
        href: &str,
        ics: &str,
    ) -> impl Future<Output = Result<Option<String>, RemoteError>> + Send;
    fn update(
        &self,
        href: &str,
        ics: &str,
        etag: &str,
    ) -> impl Future<Output = Result<Option<String>, RemoteError>> + Send;
    fn delete(
        &self,
        href: &str,
        etag: &str,
    ) -> impl Future<Output = Result<(), RemoteError>> + Send;
}

impl Remote for CalDav {
    fn collections(&self) -> impl Future<Output = Result<Home, RemoteError>> + Send {
        CalDav::collections(self)
    }
    fn changes(
        &self,
        list: &str,
        token: Option<&str>,
    ) -> impl Future<Output = Result<Changes, RemoteError>> + Send {
        CalDav::changes(self, list, token)
    }
    fn fetch(
        &self,
        list: &str,
        hrefs: &[String],
    ) -> impl Future<Output = Result<Vec<Fetched>, RemoteError>> + Send {
        CalDav::fetch(self, list, hrefs)
    }
    fn create(
        &self,
        href: &str,
        ics: &str,
    ) -> impl Future<Output = Result<Option<String>, RemoteError>> + Send {
        CalDav::create(self, href, ics)
    }
    fn update(
        &self,
        href: &str,
        ics: &str,
        etag: &str,
    ) -> impl Future<Output = Result<Option<String>, RemoteError>> + Send {
        CalDav::update(self, href, ics, etag)
    }
    fn delete(
        &self,
        href: &str,
        etag: &str,
    ) -> impl Future<Output = Result<(), RemoteError>> + Send {
        CalDav::delete(self, href, etag)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub pushed: usize,
    pub fetched: usize,
    pub removed: usize,
    pub lists_changed: bool,
    /// Items that failed without stopping the round; they are retried next time.
    pub problems: Vec<String>,
    /// The rows whose file the push did not find, until the pull has read
    /// where their tasks are now.
    #[serde(skip)]
    gone: BTreeSet<String>,
}

impl Report {
    pub fn changed(&self) -> bool {
        self.pushed + self.fetched + self.removed > 0 || self.lists_changed
    }
}

fn lock(store: &Mutex<Store>) -> MutexGuard<'_, Store> {
    store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub async fn sync<R: Remote>(store: &Mutex<Store>, remote: &R) -> Result<Report, SyncError> {
    let mut report = Report::default();
    push(store, remote, &mut report).await?;
    let held = !report.gone.is_empty();
    pull(store, remote, &mut report).await?;
    if held {
        push(store, remote, &mut report).await?;
        report.gone.clear();
    }
    Ok(report)
}

/// Only send local changes (right after an edit, when a full pull can wait).
pub async fn push<R: Remote>(
    store: &Mutex<Store>,
    remote: &R,
    report: &mut Report,
) -> Result<(), SyncError> {
    let queue = lock(store).pending()?;
    let mut held = HashSet::new();
    for Pending { href, .. } in queue {
        // Read again: he may have edited it since, and sending another row
        // may have changed this one.
        let Some(p) = lock(store).pending_at(&href)? else {
            continue;
        };
        if p.op != Op::Delete && held.contains(&p.uid) {
            continue;
        }
        match push_one(store, remote, &p, true).await {
            Ok(Pushed::Sent) => report.pushed += 1,
            Ok(Pushed::Gone(href)) => {
                report.gone.insert(href);
                held.insert(p.uid);
            }
            Err(SyncError::Remote(e)) if e.is_fatal() => return Err(e.into()),
            Err(e) => {
                report.problems.push(format!("sending {}: {e}", p.href));
                // A moved task waits until its old file is gone, since what
                // the phone changes there can only be taken along until it is
                // sent. An edit waits for an earlier one to the same task,
                // whose file may turn out to have moved. When the request
                // will never pass, they would wait for ever.
                if !refused_for_good(&e) {
                    held.insert(p.uid);
                }
            }
        }
    }
    Ok(())
}

/// Whether the server would answer the same request the same way again, as it
/// does when a list takes no deletes. Of the client errors, a timeout, a lock,
/// "too early" and "too many requests" pass.
fn refused_for_good(e: &SyncError) -> bool {
    match e {
        SyncError::Remote(RemoteError::Status(status)) => {
            (400..500).contains(status) && !matches!(status, 408 | 423 | 425 | 429)
        }
        SyncError::Remote(RemoteError::NotFound) => true,
        _ => false,
    }
}

/// A file as it is on the server, if it and its list are there.
async fn fetch_one<R: Remote>(
    remote: &R,
    list: &str,
    href: &String,
) -> Result<Option<Fetched>, RemoteError> {
    match remote.fetch(list, std::slice::from_ref(href)).await {
        Ok(files) => Ok(files.into_iter().next()),
        Err(RemoteError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What came of sending one row.
enum Pushed {
    Sent,
    /// Nothing went, since the file of this row is not on the server.
    /// Whether the task was deleted there or moved, the pull finds out.
    Gone(String),
}

/// Whether a file holds the task `uid`, not another one under its name.
fn is_task(f: &Fetched, uid: &str) -> bool {
    Task::from_ical(&Ical::parse(&f.data)).is_some_and(|t| t.uid == uid)
}

async fn push_one<R: Remote>(
    store: &Mutex<Store>,
    remote: &R,
    p: &Pending,
    retry: bool,
) -> Result<Pushed, SyncError> {
    match p.op {
        Op::Delete => {
            // The rest of a move, and the task was sent to its new list since.
            // When it is gone from there, the phone may have moved it back,
            // and this file is the only one.
            let elsewhere = lock(store).sent_elsewhere(p)?;
            if let Some((list, href)) = elsewhere
                && fetch_one(remote, &list, &href).await?.is_none()
            {
                return Ok(Pushed::Gone(href));
            }
            let mut sent = match &p.etag {
                Some(etag) => remote.delete(&p.href, etag).await,
                // Nobody knows whether its upload arrived: look, as for one
                // that changed.
                None => Err(RemoteError::Conflict),
            };
            if matches!(sent, Err(RemoteError::Conflict)) {
                sent = match fetch_one(remote, &p.list, &p.href).await {
                    Ok(None) => Err(RemoteError::NotFound),
                    Ok(Some(f)) => {
                        lock(store).put_server(&p.list, &f.href, &f.etag, &f.data, Utc::now())?;
                        if !is_task(&f, &p.uid) {
                            return Ok(Pushed::Sent);
                        }
                        // Changed elsewhere since it was read; the delete still stands.
                        remote.delete(&p.href, &f.etag).await
                    }
                    Err(e) => Err(e),
                };
            }
            let stored = p.etag.is_some() || lock(store).may_have_arrived(p)?;
            let moved_on = stored && lock(store).was_moved(p)?;
            match sent {
                Err(RemoteError::NotFound) if moved_on => {
                    return Ok(Pushed::Gone(p.href.clone()));
                }
                Ok(()) | Err(RemoteError::NotFound) => lock(store).forget(&p.href)?,
                Err(e) => return Err(e.into()),
            }
        }
        Op::Create | Op::Update => {
            let sent = match (&p.op, &p.etag) {
                (Op::Update, Some(etag)) => remote.update(&p.href, &p.body, etag).await,
                // Sent before, and not answered. If it arrived, the phone may
                // have moved it since, and a second file would be another task.
                _ if lock(store).may_have_arrived(p)? => {
                    match fetch_one(remote, &p.list, &p.href).await? {
                        Some(_) => Err(RemoteError::Conflict),
                        None => return Ok(Pushed::Gone(p.href.clone())),
                    }
                }
                _ => {
                    lock(store).uploading(&p.href)?;
                    remote.create(&p.href, &p.body).await
                }
            };
            match sent {
                Ok(Some(etag)) => lock(store).pushed(p, &etag, &p.body, Utc::now())?,
                // Stored, but not byte for byte: the server's version is the base.
                Ok(None) => match fetch_one(remote, &p.list, &p.href).await? {
                    Some(f) => lock(store).pushed(p, &f.etag, &f.data, Utc::now())?,
                    None => return Err(RemoteError::NotFound.into()),
                },
                Err(RemoteError::Conflict) => {
                    // Written elsewhere first: rebase the edits on that copy.
                    let Some(f) = fetch_one(remote, &p.list, &p.href).await? else {
                        return match p.op {
                            Op::Update => Ok(Pushed::Gone(p.href.clone())),
                            _ => Err(RemoteError::NotFound.into()),
                        };
                    };
                    lock(store).put_server(&p.list, &f.href, &f.etag, &f.data, Utc::now())?;
                    let again = lock(store).pending_at(&p.href)?;
                    if let (true, Some(q)) = (retry, again) {
                        return Box::pin(push_one(store, remote, &q, false)).await;
                    }
                }
                Err(RemoteError::NotFound) if p.op == Op::Update => {
                    return Ok(Pushed::Gone(p.href.clone()));
                }
                Err(e) => {
                    // A list takes a UID once. When another client moved the
                    // task here too, the pull finds that file or has already.
                    let refused = p.op == Op::Create && matches!(e, RemoteError::Status(_));
                    if !(refused && lock(store).join_twin(p, Utc::now())?) {
                        let e = e.into();
                        if refused_for_good(&e) {
                            lock(store).not_uploaded(&p.href)?;
                        }
                        return Err(e);
                    }
                }
            }
        }
    }
    Ok(Pushed::Sent)
}

pub async fn pull<R: Remote>(
    store: &Mutex<Store>,
    remote: &R,
    report: &mut Report,
) -> Result<(), SyncError> {
    let known = lock(store).list_hrefs()?;
    let home = remote.collections().await?;
    lock(store).reached(Utc::now())?;
    let (stale, changed) = lock(store).take_lists(&home.lists)?;
    report.lists_changed |= changed;
    let mut as_listed: HashSet<&str> = home.lists.iter().map(|l| l.href.as_str()).collect();
    let mut all_read = true;
    let mut left = Vec::new();
    for list in stale {
        let blocks = match pull_list(store, remote, &list, report).await {
            Ok(read) => {
                left.extend(read.left.into_iter().map(|href| (list.href.clone(), href)));
                let listed = home.lists.iter().find(|l| l.href == list.href);
                let listed = listed.and_then(|l| l.sync_token.as_ref());
                // A task that left a list after the listing may be in one that
                // was read before, or was not due to be read.
                !read.whole || (read.token.is_some() && read.token.as_ref() != listed)
            }
            // The server listed this one, so once that has been so for an hour
            // of answers, the trouble is its own.
            Err(SyncError::Remote(e)) if e.is_fatal() && !lock(store).unread(&list.href)? => {
                return Err(e.into());
            }
            Err(e) => {
                report.problems.push(format!("reading {}: {e}", list.name));
                as_listed.remove(list.href.as_str());
                // One that went since the listing is no refusal.
                let went = matches!(e, SyncError::Remote(RemoteError::NotFound));
                !refused_for_good(&e) || went
            }
        };
        if blocks {
            as_listed.remove(list.href.as_str());
            all_read &= lock(store).unread(&list.href)?;
        }
    }
    // The rows that the push missed the file of, before the lists were read.
    // The one that cannot be read may be the one that has the task.
    for href in std::mem::take(&mut report.gone) {
        let gone = lock(store).settle_gone(&href, all_read, Utc::now())?;
        report.removed += usize::from(gone);
    }
    // This pull found these, and a list read before may have the task by now:
    // when it is found nowhere, the next round looks again.
    for (list, href) in left {
        let mut s = lock(store);
        if s.has_row(&href)? {
            match s.settle_gone(&href, false, Utc::now())? {
                true => report.removed += 1,
                false => drop(as_listed.remove(list.as_str())),
            }
        }
    }
    // Only now, since a task may have been moved out of a list before that
    // was deleted.
    report.lists_changed |= lock(store).drop_lists(&home.lists, &known, all_read, Utc::now())?;
    lock(store).read_as_listed(&as_listed)?;
    let (stale, changed) = lock(store).apply_calendars(&home.calendars)?;
    report.lists_changed |= changed;
    for calendar in stale {
        match pull_calendar(store, remote, &calendar, report).await {
            Ok(()) => {}
            Err(SyncError::Remote(e)) if e.is_fatal() => return Err(e.into()),
            Err(e) => report
                .problems
                .push(format!("reading {}: {e}", calendar.name)),
        }
    }
    Ok(())
}

/// How long a list goes on sync-token deltas before a full comparison.
/// Nextcloud prunes old change history without invalidating the tokens that
/// point into it, so a long-stale token yields a delta with holes.
const FULL_EVERY: chrono::Duration = chrono::Duration::hours(24);

/// What came of reading a list.
struct ListRead {
    /// The rows whose files are gone and in which something waits for their
    /// tasks, which may be in another list.
    left: Vec<String>,
    token: Option<String>,
    /// Every file that the list was said to have was there to fetch.
    whole: bool,
}

async fn pull_list<R: Remote>(
    store: &Mutex<Store>,
    remote: &R,
    list: &ListRow,
    report: &mut Report,
) -> Result<ListRead, SyncError> {
    let full_key = format!("full-sync:{}", list.href);
    let changes = read_changes(store, remote, list, &full_key).await?;
    let known = lock(store).etags(&list.href)?;
    let wanted: Vec<String> = changes
        .changed
        .iter()
        .filter(|(href, etag)| known.get(href) != Some(etag))
        .map(|(href, _)| href.clone())
        .collect();
    let mut whole = true;
    if !wanted.is_empty() {
        let fetched = remote.fetch(&list.href, &wanted).await?;
        whole = fetched.len() == wanted.len();
        let now = Utc::now();
        let mut s = lock(store);
        for f in &fetched {
            if s.put_server(&list.href, &f.href, &f.etag, &f.data, now)? {
                report.fetched += 1;
            }
        }
    }
    let mut s = lock(store);
    let present: HashSet<&String> = changes.changed.iter().map(|(h, _)| h).collect();
    // A file that the push did not find may be back.
    report.gone.retain(|href| !present.contains(href));
    let mut gone: Vec<&String> = changes.removed.iter().collect();
    if changes.complete {
        gone.extend(known.keys().filter(|h| !present.contains(h)));
    }
    let mut left = Vec::new();
    for href in gone.into_iter().filter(|h| known.contains_key(*h)) {
        if report.gone.contains(href) || !s.settle_gone(href, false, Utc::now())? {
            left.push(href.clone());
        } else {
            report.removed += 1;
        }
    }
    // With the token kept, the next round hears of these files again.
    if left.is_empty() {
        s.set_token(&list.href, changes.token.as_deref())?;
        if changes.complete {
            s.set_meta(&full_key, &Utc::now().timestamp().to_string())?;
        }
    }
    Ok(ListRead {
        left,
        token: changes.token,
        whole,
    })
}

/// What changed in a collection since its token, or all of it when the last
/// full listing (kept under `full_key`) is too old or the token is refused.
async fn read_changes<R: Remote>(
    store: &Mutex<Store>,
    remote: &R,
    list: &ListRow,
    full_key: &str,
) -> Result<Changes, SyncError> {
    let last_full = lock(store)
        .meta(full_key)?
        .and_then(|t| t.parse::<i64>().ok())
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0));
    let token = list
        .sync_token
        .as_ref()
        .filter(|_| last_full.is_some_and(|t| Utc::now() - t < FULL_EVERY));
    Ok(match token {
        Some(token) => match remote.changes(&list.href, Some(token)).await {
            Err(RemoteError::InvalidToken) => {
                log::info!(
                    "sync token for {} expired; reading the whole list",
                    list.name
                );
                remote.changes(&list.href, None).await?
            }
            other => other?,
        },
        None => remote.changes(&list.href, None).await?,
    })
}

/// `pull_list` for events. Read-only: what the server holds is stored as it
/// is, there are no edits to rebase, and nothing here writes back.
async fn pull_calendar<R: Remote>(
    store: &Mutex<Store>,
    remote: &R,
    calendar: &ListRow,
    report: &mut Report,
) -> Result<(), SyncError> {
    let full_key = format!("full-sync-events:{}", calendar.href);
    let changes = read_changes(store, remote, calendar, &full_key).await?;
    let known = lock(store).event_etags(&calendar.href)?;
    let wanted: Vec<String> = changes
        .changed
        .iter()
        .filter(|(href, etag)| known.get(href) != Some(etag))
        .map(|(href, _)| href.clone())
        .collect();
    if !wanted.is_empty() {
        let fetched = remote.fetch(&calendar.href, &wanted).await?;
        let s = lock(store);
        for f in &fetched {
            if s.put_event(&calendar.href, &f.href, &f.etag, &f.data)? {
                report.fetched += 1;
            }
        }
    }
    let s = lock(store);
    for href in &changes.removed {
        if known.contains_key(href) {
            s.forget_event(href)?;
            report.removed += 1;
        }
    }
    if changes.complete {
        let present: HashSet<&String> = changes.changed.iter().map(|(h, _)| h).collect();
        for href in known.keys().filter(|h| !present.contains(h)) {
            s.forget_event(href)?;
            report.removed += 1;
        }
    }
    s.set_calendar_token(&calendar.href, changes.token.as_deref())?;
    if changes.complete {
        s.set_meta(&full_key, &Utc::now().timestamp().to_string())?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod fake {
    //! A CalDAV server in memory that answers as Nextcloud 35 does (asked on
    //! 2026-12-25): a file's ETag is a hash of what is in it, so one that was
    //! moved away and back has the ETag it had, and a list in the trash bin
    //! is not in the home but still takes and gives files.

    use std::collections::BTreeMap;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::sync::Mutex;

    use super::*;
    use crate::caldav::RemoteList;

    #[derive(Default)]
    struct Collection {
        name: String,
        token: u64,
        objects: BTreeMap<String, (String, String)>,
        /// (token, href) for every change, deletions included.
        log: Vec<(u64, String)>,
        in_trash: bool,
    }

    type During = Box<dyn FnOnce(&str) + Send>;
    type Happens = Box<dyn FnOnce() + Send>;

    /// In place of a status: no answer at all.
    pub const TIMES_OUT: u16 = 0;

    #[derive(Default)]
    pub struct Server {
        lists: Mutex<BTreeMap<String, Collection>>,
        /// Hrefs of the collections that hold events, not tasks.
        calendars: Mutex<Vec<String>>,
        /// Apply the next write but report a network failure.
        pub lose_next_response: Mutex<bool>,
        /// What happens on this side once the next file is stored and before
        /// the answer arrives. It is given the file's href.
        pub during_next_write: Mutex<Option<During>>,
        /// The status that answers a delete, in place of doing it.
        pub refuse_deletes: Mutex<Option<u16>>,
        /// The list that cannot be read for now, and the status that says so,
        /// or `TIMES_OUT`.
        pub unreadable: Mutex<Option<(String, u16)>>,
        /// What happens on this side while the answer to a request, named as
        /// in `requests`, is on its way.
        pub during_answer: Mutex<Option<(&'static str, Happens)>>,
        pub requests: Mutex<Vec<String>>,
    }

    impl Server {
        pub fn with_list(href: &str, name: &str) -> Server {
            let s = Server::default();
            s.add_list(href, name);
            s
        }

        pub fn add_list(&self, href: &str, name: &str) {
            self.lists.lock().unwrap().insert(
                href.into(),
                Collection {
                    name: name.into(),
                    token: 1,
                    ..Default::default()
                },
            );
        }

        /// A calendar beside the lists: it holds events, so no list shows it.
        pub fn add_calendar(&self, href: &str, name: &str) {
            self.add_list(href, name);
            self.calendars.lock().unwrap().push(href.into());
        }

        /// The phone deletes a list, which goes to the trash bin.
        pub fn trash_list(&self, href: &str) {
            self.lists.lock().unwrap().get_mut(href).unwrap().in_trash = true;
        }

        /// The same where the trash bin is turned off.
        pub fn purge_list(&self, href: &str) {
            self.lists.lock().unwrap().remove(href).unwrap();
        }

        /// The calendar is gone from the home, as a delete elsewhere leaves it.
        pub fn remove_calendar(&self, href: &str) {
            self.lists.lock().unwrap().remove(href);
            self.calendars.lock().unwrap().retain(|c| c != href);
        }

        fn list_of(href: &str) -> String {
            format!("{}/", href.rsplit_once('/').map_or("", |(l, _)| l))
        }

        /// A write from another client (the phone).
        pub fn put_external(&self, href: &str, data: &str) {
            let mut hash = DefaultHasher::new();
            data.hash(&mut hash);
            let etag = format!("\"{:x}\"", hash.finish());
            let mut lists = self.lists.lock().unwrap();
            let c = lists.get_mut(&Server::list_of(href)).unwrap();
            c.token += 1;
            c.objects.insert(href.into(), (etag, data.into()));
            c.log.push((c.token, href.into()));
        }

        pub fn remove_external(&self, href: &str) {
            let mut lists = self.lists.lock().unwrap();
            let c = lists.get_mut(&Server::list_of(href)).unwrap();
            c.token += 1;
            c.objects.remove(href);
            c.log.push((c.token, href.into()));
        }

        pub fn data(&self, href: &str) -> Option<String> {
            let lists = self.lists.lock().unwrap();
            lists
                .get(&Server::list_of(href))?
                .objects
                .get(href)
                .map(|(_, d)| d.clone())
        }

        pub fn etag(&self, href: &str) -> String {
            self.found(href).unwrap()
        }

        /// The ETag of a file that is there.
        fn found(&self, href: &str) -> Result<String, RemoteError> {
            let lists = self.lists.lock().unwrap();
            let c = lists.get(&Server::list_of(href));
            let file = c.and_then(|c| c.objects.get(href));
            file.map(|(etag, _)| etag.clone())
                .ok_or(RemoteError::NotFound)
        }

        fn has_list(&self, list: &str) -> Result<(), RemoteError> {
            match self.lists.lock().unwrap().contains_key(list) {
                true => Ok(()),
                false => Err(RemoteError::NotFound),
            }
        }

        /// What a request with `If-Match` meets.
        fn matches(&self, href: &str, etag: &str) -> Result<(), RemoteError> {
            self.has_list(&Server::list_of(href))?;
            match self.found(href) {
                Ok(e) if e == etag => Ok(()),
                _ => Err(RemoteError::Conflict),
            }
        }

        /// The hrefs of the lists that are not in the trash bin.
        pub fn list_hrefs(&self) -> Vec<String> {
            let lists = self.lists.lock().unwrap();
            let shown = lists.iter().filter(|(_, c)| !c.in_trash);
            shown.map(|(href, _)| href.clone()).collect()
        }

        /// Every file of every list in the home: its href and what is in it.
        pub fn files(&self) -> Vec<(String, String)> {
            let lists = self.lists.lock().unwrap();
            let shown = lists.values().filter(|c| !c.in_trash);
            let objects = shown.flat_map(|c| &c.objects);
            objects.map(|(h, (_, d))| (h.clone(), d.clone())).collect()
        }

        /// Whether the list has a task of the same UID under another name.
        fn holds_uid_of(&self, href: &str, ics: &str) -> bool {
            let uid = |data: &str| Task::from_ical(&Ical::parse(data)).map(|t| t.uid);
            let wanted = uid(ics);
            self.lists.lock().unwrap()[&Server::list_of(href)]
                .objects
                .iter()
                .any(|(name, (_, data))| name != href && uid(data) == wanted)
        }

        fn log(&self, what: String) {
            self.requests.lock().unwrap().push(what);
        }

        fn happens(&self, href: &str) {
            let during = self.during_next_write.lock().unwrap().take();
            if let Some(during) = during {
                during(href);
            }
        }

        fn answers(&self, request: &str) {
            let mut during = self.during_answer.lock().unwrap();
            if let Some((_, happens)) = during.take_if(|(to, _)| request.starts_with(*to)) {
                drop(during);
                happens();
            }
        }

        fn readable(&self, list: &str) -> Result<(), RemoteError> {
            match &*self.unreadable.lock().unwrap() {
                Some((l, 404)) if l == list => Err(RemoteError::NotFound),
                Some((l, TIMES_OUT)) if l == list => Err(RemoteError::Network("timed out".into())),
                Some((l, status)) if l == list => Err(RemoteError::Status(*status)),
                _ => Ok(()),
            }
        }

        fn lose(&self) -> bool {
            std::mem::take(&mut *self.lose_next_response.lock().unwrap())
        }
    }

    impl Remote for Server {
        fn collections(&self) -> impl Future<Output = Result<Home, RemoteError>> + Send {
            self.log("PROPFIND home".into());
            let calendars = self.calendars.lock().unwrap().clone();
            let (events, tasks): (Vec<RemoteList>, Vec<RemoteList>) = self
                .lists
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, c)| !c.in_trash)
                .map(|(href, c)| RemoteList {
                    href: href.clone(),
                    name: c.name.clone(),
                    color: None,
                    order: None,
                    sync_token: Some(format!("sync/{}", c.token)),
                    ctag: None,
                    writable: true,
                })
                .partition(|l| calendars.contains(&l.href));
            self.answers("PROPFIND home");
            async move {
                Ok(Home {
                    lists: tasks,
                    calendars: events,
                })
            }
        }

        fn changes(
            &self,
            list: &str,
            token: Option<&str>,
        ) -> impl Future<Output = Result<Changes, RemoteError>> + Send {
            let request = format!("REPORT {list} {token:?}");
            self.log(request.clone());
            let lists = self.lists.lock().unwrap();
            let since = token.map(|t| t.strip_prefix("sync/").and_then(|n| n.parse::<u64>().ok()));
            let result = match (lists.get(list), since) {
                _ if self.readable(list).is_err() => {
                    self.readable(list).map(|()| Changes::default())
                }
                (None, _) => Err(RemoteError::NotFound),
                (_, Some(None)) => Err(RemoteError::InvalidToken),
                (Some(c), Some(Some(since))) => {
                    let mut changes = Changes {
                        token: Some(format!("sync/{}", c.token)),
                        ..Default::default()
                    };
                    let touched: std::collections::BTreeSet<&String> = c
                        .log
                        .iter()
                        .filter(|(t, _)| *t > since)
                        .map(|(_, h)| h)
                        .collect();
                    for href in touched {
                        match c.objects.get(href) {
                            Some((etag, _)) => changes.changed.push((href.clone(), etag.clone())),
                            None => changes.removed.push(href.clone()),
                        }
                    }
                    Ok(changes)
                }
                (Some(c), None) => Ok(Changes {
                    token: Some(format!("sync/{}", c.token)),
                    changed: c
                        .objects
                        .iter()
                        .map(|(h, (e, _))| (h.clone(), e.clone()))
                        .collect(),
                    removed: Vec::new(),
                    complete: true,
                }),
            };
            drop(lists);
            self.answers(&request);
            async move { result }
        }

        fn fetch(
            &self,
            list: &str,
            hrefs: &[String],
        ) -> impl Future<Output = Result<Vec<Fetched>, RemoteError>> + Send {
            self.log(format!("MULTIGET {}", hrefs.len()));
            let lists = self.lists.lock().unwrap();
            let there = lists.get(list).ok_or(RemoteError::NotFound);
            let out = self.readable(list).and(there).map(|c| {
                hrefs
                    .iter()
                    .filter_map(|h| {
                        c.objects.get(h).map(|(e, d)| Fetched {
                            href: h.clone(),
                            etag: e.clone(),
                            data: d.clone(),
                        })
                    })
                    .collect()
            });
            async move { out }
        }

        fn create(
            &self,
            href: &str,
            ics: &str,
        ) -> impl Future<Output = Result<Option<String>, RemoteError>> + Send {
            self.log(format!("PUT create {href}"));
            let result = if let Err(e) = self.has_list(&Server::list_of(href)) {
                Err(e)
            } else if self.data(href).is_some() {
                Err(RemoteError::Conflict)
            } else if self.holds_uid_of(href, ics) {
                // RFC 4791's no-uid-conflict, which Nextcloud enforces.
                Err(RemoteError::Status(409))
            } else {
                self.put_external(href, ics);
                let etag = self.etag(href);
                self.happens(href);
                if self.lose() {
                    Err(RemoteError::Network("connection reset".into()))
                } else {
                    Ok(Some(etag))
                }
            };
            async move { result }
        }

        fn update(
            &self,
            href: &str,
            ics: &str,
            etag: &str,
        ) -> impl Future<Output = Result<Option<String>, RemoteError>> + Send {
            self.log(format!("PUT update {href}"));
            let result = self.matches(href, etag).and_then(|()| {
                self.put_external(href, ics);
                let etag = self.etag(href);
                self.happens(href);
                match self.lose() {
                    true => Err(RemoteError::Network("connection reset".into())),
                    false => Ok(Some(etag)),
                }
            });
            async move { result }
        }

        fn delete(
            &self,
            href: &str,
            etag: &str,
        ) -> impl Future<Output = Result<(), RemoteError>> + Send {
            self.log(format!("DELETE {href}"));
            let result = self.matches(href, etag).and_then(|()| {
                match *self.refuse_deletes.lock().unwrap() {
                    Some(status) => Err(RemoteError::Status(status)),
                    None => {
                        self.remove_external(href);
                        Ok(())
                    }
                }
            });
            async move { result }
        }
    }
}

#[cfg(test)]
mod random;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::NaiveDate;
    use chrono_tz::Tz;

    use super::fake::{Server, TIMES_OUT};
    use super::*;
    use crate::caldav::RemoteList;
    use crate::store::{SERVER_TIME, TextField};
    use crate::task::{Edit, Status};
    use crate::time::{Trigger, When};

    const LIST: &str = "/cal/inbox/";

    fn phone_task(uid: &str, summary: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//iOS 18.6//EN\r\nBEGIN:VTODO\r\nUID:{uid}\r\n\
SUMMARY:{summary}\r\nDUE;VALUE=DATE:20260914\r\nX-APPLE-SORT-ORDER:7\r\nEND:VTODO\r\nEND:VCALENDAR\r\n"
        )
    }

    fn setup() -> (Mutex<Store>, Server) {
        let server = Server::with_list(LIST, "Inbox");
        server.put_external("/cal/inbox/A.ics", &phone_task("A", "From the phone"));
        (
            Mutex::new(Store::in_memory("America/New_York".parse::<Tz>().unwrap()).unwrap()),
            server,
        )
    }

    fn row(store: &Mutex<Store>, href: &str) -> crate::store::Row {
        store.lock().unwrap().get(href).unwrap().unwrap()
    }

    #[tokio::test]
    async fn first_sync_reads_everything_and_the_next_one_reads_nothing() {
        let (store, server) = setup();
        let r = sync(&store, &server).await.unwrap();
        assert_eq!((r.fetched, r.pushed), (1, 0));
        assert_eq!(
            row(&store, "/cal/inbox/A.ics").task.summary,
            "From the phone"
        );

        server.requests.lock().unwrap().clear();
        let r = sync(&store, &server).await.unwrap();
        assert!(!r.changed());
        assert_eq!(
            *server.requests.lock().unwrap(),
            vec!["PROPFIND home".to_string()],
            "one request when idle"
        );
    }

    /// #84: one file the server let through stopped every later round.
    #[tokio::test]
    async fn odd_files_on_the_server_do_not_stop_a_round() {
        const EVENTS: &str = "/cal/events/";
        let (store, server) = setup();
        server.add_calendar(EVENTS, "Personal");
        for seed in 0..100 {
            let name = format!("odd-{seed}");
            server.put_external(
                &format!("{LIST}{name}.ics"),
                &crate::odd_files::task(&name, seed),
            );
            server.put_external(
                &format!("{EVENTS}{name}.ics"),
                &crate::odd_files::event(&name, seed),
            );
        }
        let r = sync(&store, &server).await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        let new = store
            .lock()
            .unwrap()
            .create("Inbox", &[Edit::Summary("Made here".into())], Utc::now())
            .unwrap();
        sync(&store, &server).await.unwrap();
        assert!(server.data(&new.href).is_some());
    }

    #[tokio::test]
    async fn edits_on_both_sides_merge() {
        let (store, server) = setup();
        sync(&store, &server).await.unwrap();
        // Here: priority. There (first): the title.
        store
            .lock()
            .unwrap()
            .edit("/cal/inbox/A.ics", &[Edit::Priority(1)], Utc::now())
            .unwrap();
        server.put_external("/cal/inbox/A.ics", &phone_task("A", "Renamed on the phone"));

        let r = sync(&store, &server).await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        let on_server =
            Task::from_ical(&Ical::parse(&server.data("/cal/inbox/A.ics").unwrap())).unwrap();
        assert_eq!(on_server.summary, "Renamed on the phone");
        assert_eq!(on_server.priority, 1);
        assert!(
            server
                .data("/cal/inbox/A.ics")
                .unwrap()
                .contains("X-APPLE-SORT-ORDER:7")
        );
        let local = row(&store, "/cal/inbox/A.ics");
        assert!(!local.pending);
        assert_eq!(local.task, on_server);
    }

    #[tokio::test]
    async fn creates_and_deletes_travel_both_ways() {
        let (store, server) = setup();
        sync(&store, &server).await.unwrap();
        let new = store
            .lock()
            .unwrap()
            .create("Inbox", &[Edit::Summary("Made here".into())], Utc::now())
            .unwrap();
        sync(&store, &server).await.unwrap();
        assert!(
            server
                .data(&new.href)
                .unwrap()
                .contains("SUMMARY:Made here")
        );
        assert!(!row(&store, &new.href).pending);

        server.remove_external("/cal/inbox/A.ics");
        store.lock().unwrap().delete(&new.href).unwrap();
        let r = sync(&store, &server).await.unwrap();
        assert_eq!((r.pushed, r.removed), (1, 1));
        assert!(server.data(&new.href).is_none());
        assert!(
            store
                .lock()
                .unwrap()
                .get("/cal/inbox/A.ics")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_edit_to_a_task_deleted_elsewhere_is_dropped() {
        let (store, server) = setup();
        sync(&store, &server).await.unwrap();
        store
            .lock()
            .unwrap()
            .edit(
                "/cal/inbox/A.ics",
                &[Edit::Summary("too late".into())],
                Utc::now(),
            )
            .unwrap();
        server.remove_external("/cal/inbox/A.ics");
        let r = sync(&store, &server).await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        assert!(
            store
                .lock()
                .unwrap()
                .get("/cal/inbox/A.ics")
                .unwrap()
                .is_none()
        );
        assert!(store.lock().unwrap().pending().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_lost_response_is_not_applied_twice() {
        let (store, server) = setup();
        let daily = phone_task("A", "Stretch").replace(
            "X-APPLE-SORT-ORDER:7\r\n",
            "X-APPLE-SORT-ORDER:7\r\nRRULE:FREQ=DAILY\r\n",
        );
        server.put_external("/cal/inbox/A.ics", &daily);
        sync(&store, &server).await.unwrap();

        let done_at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 9, 14, 16, 0, 0).unwrap();
        store
            .lock()
            .unwrap()
            .edit("/cal/inbox/A.ics", &[Edit::Complete(done_at)], done_at)
            .unwrap();
        *server.lose_next_response.lock().unwrap() = true;
        assert!(matches!(
            sync(&store, &server).await,
            Err(SyncError::Remote(RemoteError::Network(_)))
        ));

        let r = sync(&store, &server).await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        let task = row(&store, "/cal/inbox/A.ics").task;
        assert_eq!(
            task.due,
            Some(When::Date {
                date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap()
            })
        );
        assert!(!row(&store, "/cal/inbox/A.ics").pending);
    }

    #[tokio::test]
    async fn an_expired_token_falls_back_to_a_full_read() {
        let (store, server) = setup();
        sync(&store, &server).await.unwrap();
        store
            .lock()
            .unwrap()
            .set_token(LIST, Some("garbage"))
            .unwrap();
        server.put_external("/cal/inbox/B.ics", &phone_task("B", "Second"));
        let r = sync(&store, &server).await.unwrap();
        assert_eq!(r.fetched, 1);
        assert!(
            store
                .lock()
                .unwrap()
                .get("/cal/inbox/B.ics")
                .unwrap()
                .is_some()
        );
    }

    const WORK: &str = "/cal/work/";

    /// `setup` with a second list, synced once, and a store that what
    /// happens during an upload can hold too.
    async fn two_lists() -> (Arc<Mutex<Store>>, Server) {
        let (store, server) = setup();
        server.add_list(WORK, "Work");
        sync(&store, &server).await.unwrap();
        (Arc::new(store), server)
    }

    /// Sync twice: once for what is waiting, once for what the first round
    /// left to do.
    async fn settle(store: &Mutex<Store>, server: &Server) {
        for _ in 0..2 {
            let r = sync(store, server).await.unwrap();
            assert!(r.problems.is_empty(), "{:?}", r.problems);
        }
        assert!(store.lock().unwrap().pending().unwrap().is_empty());
    }

    fn add(store: &Mutex<Store>, edits: &[Edit]) -> crate::store::Row {
        let mut s = store.lock().unwrap();
        s.create("Inbox", edits, Utc::now()).unwrap()
    }

    fn known(store: &Mutex<Store>, uid: &str) -> bool {
        store.lock().unwrap().find(uid).is_ok()
    }

    #[tokio::test]
    async fn a_task_deleted_during_its_first_upload_stays_deleted() {
        let summary = Edit::Summary("Never mind".into());
        type Deletes = fn(&mut Store, &str);
        let ways: [(&str, Vec<Edit>, Deletes); 2] = [
            ("delete", vec![summary.clone()], |s, href| {
                s.delete(href).unwrap()
            }),
            (
                "delete_completed",
                vec![summary, Edit::Complete(Utc::now())],
                |s, _| assert_eq!(s.delete_completed(None).unwrap(), 1),
            ),
        ];
        for (way, edits, deletes) in ways {
            let (store, server) = two_lists().await;
            let new = add(&store, &edits);
            let here = store.clone();
            *server.during_next_write.lock().unwrap() = Some(Box::new(move |href| {
                deletes(&mut here.lock().unwrap(), href)
            }));
            settle(&store, &server).await;
            assert!(server.data(&new.href).is_none(), "{way}");
            assert!(!known(&store, &new.task.uid), "{way}");
        }
    }

    #[tokio::test]
    async fn a_task_moved_during_its_first_upload_is_in_one_list() {
        let (store, server) = two_lists().await;
        let new = add(&store, &[Edit::Summary("Over there".into())]);
        let here = store.clone();
        *server.during_next_write.lock().unwrap() = Some(Box::new(move |href| {
            here.lock().unwrap().move_to(href, "Work").unwrap();
        }));
        settle(&store, &server).await;
        assert!(server.data(&new.href).is_none());
        let moved = store.lock().unwrap().find(&new.task.uid).unwrap();
        assert_eq!(moved.list, WORK);
        assert!(server.data(&moved.href).is_some());
    }

    #[tokio::test]
    async fn a_delete_after_an_unanswered_upload_stands() {
        for edited_on_the_phone in [false, true] {
            let (store, server) = two_lists().await;
            let new = add(&store, &[Edit::Summary("Never mind".into())]);
            *server.lose_next_response.lock().unwrap() = true;
            assert!(sync(&store, &server).await.is_err());
            if edited_on_the_phone {
                let data = server.data(&new.href).unwrap();
                server.put_external(&new.href, &data.replace("Never mind", "Do mind"));
            }
            store.lock().unwrap().delete(&new.href).unwrap();
            settle(&store, &server).await;
            assert!(server.data(&new.href).is_none());
            assert!(!known(&store, &new.task.uid));
        }
    }

    #[tokio::test]
    async fn a_task_deleted_before_it_was_sent_changes_nothing_on_the_server() {
        let (store, server) = two_lists().await;
        let new = add(&store, &[Edit::Summary("Never mind".into())]);
        store.lock().unwrap().delete(&new.href).unwrap();
        assert!(!known(&store, &new.task.uid));
        server.requests.lock().unwrap().clear();
        settle(&store, &server).await;
        let requests = server.requests.lock().unwrap();
        let writes = |r: &&String| r.starts_with("PUT") || r.starts_with("DELETE");
        assert_eq!(requests.iter().find(writes), None);
    }

    #[tokio::test]
    async fn a_delete_leaves_a_file_that_is_another_task_by_now() {
        for on_the_server in [true, false] {
            let (store, server) = two_lists().await;
            let href = match on_the_server {
                true => "/cal/inbox/A.ics".to_string(),
                false => add(&store, &[Edit::Summary("Mine".into())]).href,
            };
            server.put_external(&href, &phone_task("OTHER", "Not mine"));
            store.lock().unwrap().delete(&href).unwrap();
            settle(&store, &server).await;
            assert!(server.data(&href).unwrap().contains("Not mine"));
            assert_eq!(row(&store, &href).task.uid, "OTHER");
        }
    }

    #[tokio::test]
    async fn a_new_task_whose_file_name_is_taken_is_sent_under_another() {
        let (store, server) = two_lists().await;
        let new = add(&store, &[Edit::Summary("Mine".into())]);
        server.put_external(&new.href, &phone_task("OTHER", "Not mine"));
        settle(&store, &server).await;
        assert_eq!(row(&store, &new.href).task.uid, "OTHER");
        assert!(server.data(&new.href).unwrap().contains("Not mine"));
        let mine = store.lock().unwrap().find(&new.task.uid).unwrap();
        assert!(server.data(&mine.href).unwrap().contains("Mine"));
    }

    /// The one file the server has of task A, and the one row here.
    fn only_a(store: &Mutex<Store>, server: &Server) -> (String, Task) {
        let of_a = |data: &str| {
            let task = Task::from_ical(&Ical::parse(data)).unwrap();
            (task.uid == "A").then_some(task)
        };
        let mut there = server
            .files()
            .into_iter()
            .filter_map(|(href, data)| Some((href, of_a(&data)?)));
        let (href, task) = there.next().unwrap();
        assert_eq!(there.next(), None, "twice on the server");
        let s = store.lock().unwrap();
        let lists = s.lists().unwrap();
        let rows = lists.iter().flat_map(|l| s.list_tasks(&l.href).unwrap());
        let here: Vec<_> = rows.filter(|r| r.task.uid == "A").collect();
        assert_eq!(here.len(), 1, "once here");
        assert_eq!((&here[0].href, &here[0].task), (&href, &task));
        (href, task)
    }

    #[tokio::test]
    async fn a_move_takes_along_what_the_phone_changed() {
        let daily = |summary| {
            phone_task("A", summary).replace("END:VTODO", "RRULE:FREQ=DAILY\r\nEND:VTODO")
        };
        for route in [vec!["Work"], vec!["Work", "Inbox"]] {
            let (store, server) = two_lists().await;
            server.put_external(A, &daily("From the phone"));
            settle(&store, &server).await;
            {
                let mut s = store.lock().unwrap();
                s.complete(A, Utc::now()).unwrap();
                let mut at = A.to_string();
                for list in &route {
                    at = s.move_to(&at, list).unwrap().href;
                }
                s.edit(&at, &[Edit::Priority(1)], Utc::now()).unwrap();
            }
            server.put_external(A, &daily("Renamed on the phone"));
            settle(&store, &server).await;
            let (href, task) = only_a(&store, &server);
            assert_eq!(href.starts_with(WORK), route.len() == 1);
            assert_eq!(task.summary, "Renamed on the phone");
            // What was done here stays too, and is done once.
            assert_eq!(task.priority, 1);
            let next = NaiveDate::from_ymd_opt(2026, 9, 15).unwrap();
            assert_eq!(task.due, Some(When::Date { date: next }));
        }
    }

    #[tokio::test]
    async fn an_edit_on_its_way_when_the_task_is_moved_is_made_once() {
        let (store, server) = two_lists().await;
        let daily = phone_task("A", "Daily").replace("END:VTODO", "RRULE:FREQ=DAILY\r\nEND:VTODO");
        server.put_external(A, &daily);
        settle(&store, &server).await;
        store.lock().unwrap().complete(A, Utc::now()).unwrap();
        let here = store.clone();
        *server.during_next_write.lock().unwrap() = Some(Box::new(move |href| {
            here.lock().unwrap().move_to(href, "Work").unwrap();
        }));
        sync(&store, &server).await.unwrap();
        // The phone has seen the completion, and puts the next day off.
        let completed = server.data(A).unwrap();
        server.put_external(A, &completed.replace("20260915", "20260920"));
        settle(&store, &server).await;
        let (href, task) = only_a(&store, &server);
        assert!(href.starts_with(WORK));
        let put_off = NaiveDate::from_ymd_opt(2026, 9, 20).unwrap();
        assert_eq!(task.due, Some(When::Date { date: put_off }));
    }

    #[tokio::test]
    async fn a_moved_task_waits_only_for_a_delete_that_may_still_pass() {
        let answers = [
            (403, false),
            (405, false),
            (408, true),
            (423, true),
            (425, true),
            (429, true),
            (503, true),
        ];
        for (status, waits) in answers {
            let (store, server) = two_lists().await;
            *server.refuse_deletes.lock().unwrap() = Some(status);
            let moved = {
                let mut s = store.lock().unwrap();
                s.move_to("/cal/inbox/A.ics", "Work").unwrap().href
            };
            let r = sync(&store, &server).await.unwrap();
            assert_eq!(r.problems.len(), 1, "{:?}", r.problems);
            assert_eq!(server.data(&moved).is_none(), waits, "{status}");
            *server.refuse_deletes.lock().unwrap() = None;
            settle(&store, &server).await;
            assert_eq!(only_a(&store, &server).0, moved);
        }
    }

    #[tokio::test]
    async fn a_completion_that_arrived_unanswered_is_not_done_again() {
        let (store, server) = two_lists().await;
        let daily = phone_task("A", "Daily").replace("END:VTODO", "RRULE:FREQ=DAILY\r\nEND:VTODO");
        server.put_external(A, &daily);
        settle(&store, &server).await;
        {
            let mut s = store.lock().unwrap();
            s.edit(A, &[Edit::Summary("Titled here".into())], Utc::now())
                .unwrap();
            s.complete(A, Utc::now()).unwrap();
        }
        *server.lose_next_response.lock().unwrap() = true;
        assert!(sync(&store, &server).await.is_err());
        let arrived = server.data(A).unwrap();
        server.put_external(A, &arrived.replace("Titled here", "Titled on the phone"));
        settle(&store, &server).await;
        let next = NaiveDate::from_ymd_opt(2026, 9, 15).unwrap();
        let due = only_a(&store, &server).1.due;
        assert_eq!(due, Some(When::Date { date: next }));
    }

    /// "No date" clears the rule with the date, so one part of an edit can
    /// match a server copy that never got the edit.
    #[tokio::test]
    async fn a_schedule_that_never_arrived_is_sent_whatever_else_the_phone_changed() {
        let day = |d| When::Date {
            date: NaiveDate::from_ymd_opt(2026, 9, d).unwrap(),
        };
        let daily = "FREQ=DAILY";
        for (rule, edits, due, status) in [
            (
                None,
                vec![Edit::Due(None), Edit::Rrule(None)],
                None,
                Status::NeedsAction,
            ),
            (
                Some(daily),
                vec![Edit::Due(Some(day(20))), Edit::Rrule(Some(daily.into()))],
                Some(day(20)),
                Status::NeedsAction,
            ),
            (
                None,
                vec![Edit::Complete(Utc::now()), Edit::Due(Some(day(14)))],
                Some(day(14)),
                Status::Completed,
            ),
        ] {
            let on_phone = |summary| match rule {
                Some(r) => phone_task("A", summary)
                    .replace("END:VTODO", &format!("RRULE:{r}\r\nEND:VTODO")),
                None => phone_task("A", summary),
            };
            let (store, server) = two_lists().await;
            server.put_external(A, &on_phone("Phone"));
            settle(&store, &server).await;
            store.lock().unwrap().edit(A, &edits, Utc::now()).unwrap();
            server.put_external(A, &on_phone("Renamed on the phone"));
            settle(&store, &server).await;
            let sent = Task::from_ical(&Ical::parse(&server.data(A).unwrap())).unwrap();
            assert_eq!(sent.summary, "Renamed on the phone");
            assert_eq!((sent.due, sent.status), (due, status), "{edits:?}");
        }
    }

    #[tokio::test]
    async fn a_reminder_that_arrived_unanswered_is_not_set_back() {
        let at = |h| When::Floating {
            at: NaiveDate::from_ymd_opt(2030, 9, 14)
                .unwrap()
                .and_hms_opt(h, 0, 0)
                .unwrap(),
        };
        for completed in [false, true] {
            let (store, server) = two_lists().await;
            let daily =
                phone_task("A", "Daily").replace("END:VTODO", "RRULE:FREQ=DAILY\r\nEND:VTODO");
            server.put_external(A, &daily);
            settle(&store, &server).await;
            let left = {
                let mut s = store.lock().unwrap();
                let nine = Trigger::Absolute {
                    at: at(9).instant(s.zone()),
                };
                let set = [Edit::Due(Some(at(9))), Edit::Alarms(vec![nine])];
                s.edit(A, &set, Utc::now()).unwrap();
                if completed {
                    s.complete(A, Utc::now()).unwrap();
                } else {
                    s.edit(A, &[Edit::Due(Some(at(10)))], Utc::now()).unwrap();
                }
                s.get(A).unwrap().unwrap().task
            };
            *server.lose_next_response.lock().unwrap() = true;
            assert!(sync(&store, &server).await.is_err());
            settle(&store, &server).await;
            let sent = Task::from_ical(&Ical::parse(&server.data(A).unwrap())).unwrap();
            let rings = |t: &Task| {
                t.alarms
                    .iter()
                    .map(|a| a.trigger.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                (sent.due.clone(), rings(&sent)),
                (left.due.clone(), rings(&left))
            );
        }
    }

    #[tokio::test]
    async fn a_move_wins_over_a_delete_on_the_phone() {
        let (store, server) = two_lists().await;
        {
            let mut s = store.lock().unwrap();
            s.move_to("/cal/inbox/A.ics", "Work").unwrap();
        }
        server.remove_external("/cal/inbox/A.ics");
        settle(&store, &server).await;
        assert!(only_a(&store, &server).0.starts_with(WORK));
    }

    #[tokio::test]
    async fn a_task_both_sides_moved_to_one_list_is_there_once() {
        // The phone keeps the file's name, or gives it one of its own.
        for name in ["/cal/work/A.ics", "/cal/work/phone.ics"] {
            for known in [false, true] {
                let (store, server) = two_lists().await;
                server.put_external(name, &phone_task("A", "Renamed on the phone"));
                if known {
                    // Its new place was read before its old one was gone.
                    let data = server.data(name).unwrap();
                    let etag = server.etag(name);
                    let mut s = store.lock().unwrap();
                    s.put_server(WORK, name, &etag, &data, Utc::now()).unwrap();
                }
                server.remove_external("/cal/inbox/A.ics");
                {
                    let mut s = store.lock().unwrap();
                    let moved = s.move_to("/cal/inbox/A.ics", "Work").unwrap();
                    s.edit(&moved.href, &[Edit::Priority(1)], Utc::now())
                        .unwrap();
                    s.snooze(&moved.href, Utc::now()).unwrap();
                }
                sync(&store, &server).await.unwrap();
                settle(&store, &server).await;
                let (href, task) = only_a(&store, &server);
                assert_eq!(href, name);
                assert_eq!(task.summary, "Renamed on the phone");
                assert_eq!(task.priority, 1);
                assert_eq!(store.lock().unwrap().snoozed().unwrap()[0].0, name);
            }
        }
    }

    #[tokio::test]
    async fn a_new_task_keeps_what_the_phone_changed_after_an_unanswered_upload() {
        let (store, server) = two_lists().await;
        let new = add(&store, &[Edit::Summary("As typed".into())]);
        *server.lose_next_response.lock().unwrap() = true;
        assert!(sync(&store, &server).await.is_err());
        let data = server.data(&new.href).unwrap();
        server.put_external(&new.href, &data.replace("As typed", "Renamed on the phone"));
        {
            let mut s = store.lock().unwrap();
            s.edit(&new.href, &[Edit::Priority(1)], Utc::now()).unwrap();
        }
        settle(&store, &server).await;
        let task = row(&store, &new.href).task;
        assert_eq!(task.summary, "Renamed on the phone");
        assert_eq!(task.priority, 1);
    }

    #[tokio::test]
    async fn a_move_is_taken_back_before_it_was_sent() {
        for on_the_server in [true, false] {
            let (store, server) = two_lists().await;
            let href = match on_the_server {
                true => "/cal/inbox/A.ics".to_string(),
                false => add(&store, &[Edit::Summary("Made here".into())]).href,
            };
            let task = row(&store, &href).task;
            let mut at = href.clone();
            for list in ["Work", "Inbox", "Work", "Inbox"] {
                let mut s = store.lock().unwrap();
                at = s.move_to(&at, list).unwrap().href;
            }
            assert_eq!(row(&store, &at).task, task);
            settle(&store, &server).await;
            assert_eq!(row(&store, &at).list, LIST);
            assert!(server.data(&at).is_some());
            let copies = |list: &str| {
                let s = store.lock().unwrap();
                let rows = s.list_tasks(list).unwrap();
                rows.iter().filter(|r| r.task.uid == task.uid).count()
            };
            assert_eq!((copies(LIST), copies(WORK)), (1, 0));
            assert!(server.data(&href).is_none(), "the first file went");
        }
    }

    const A: &str = "/cal/inbox/A.ics";

    /// #82. What happens to the list on the server, after what.
    #[tokio::test]
    async fn a_task_that_waits_for_a_list_the_phone_deleted_goes_to_the_inbox() {
        type Deletes = fn(&Server, &str);
        let ways: [(&str, Deletes); 2] =
            [("trash", Server::trash_list), ("purge", Server::purge_list)];
        for (way, delete) in ways {
            for answered in [true, false] {
                let (store, server) = two_lists().await;
                let part = Edit::Parent(Some("GONE".into()));
                let new = {
                    let mut s = store.lock().unwrap();
                    s.edit(A, &[Edit::Priority(1)], Utc::now()).unwrap();
                    s.move_to(A, "Work").unwrap();
                    let edits = [Edit::Summary("Made here".into()), part];
                    s.create("Work", &edits, Utc::now()).unwrap().task.uid
                };
                if !answered {
                    // The delete of the old file and the first upload arrive.
                    *server.lose_next_response.lock().unwrap() = true;
                    assert!(sync(&store, &server).await.is_err());
                }
                delete(&server, WORK);
                sync(&store, &server).await.unwrap();
                settle(&store, &server).await;
                let (href, task) = only_a(&store, &server);
                assert!(href.starts_with(LIST), "{way}");
                assert_eq!((&*task.summary, task.priority), ("From the phone", 1));
                let new = store.lock().unwrap().find(&new).unwrap();
                assert_eq!(new.list, LIST, "{way}");
                assert_eq!(new.task.parent.as_deref(), Some("GONE"));
                assert!(server.data(&new.href).unwrap().contains("Made here"));
            }
        }
    }

    /// The stamp that keeps such a task off a public repo is an edit, and
    /// stays when the other edits give way to what the phone wrote.
    #[tokio::test]
    async fn a_task_that_was_put_in_the_inbox_keeps_its_stamp() {
        let (store, server) = two_lists().await;
        let repeats = |rule: &str| {
            let due = "DUE;VALUE=DATE:20260914\r\n";
            phone_task("A", "Repeats").replace(due, &format!("{due}RRULE:FREQ={rule}\r\n"))
        };
        server.put_external(A, &repeats("DAILY"));
        settle(&store, &server).await;
        {
            let mut s = store.lock().unwrap();
            s.edit(A, &[Edit::Complete(Utc::now())], Utc::now())
                .unwrap();
            s.move_to(A, "Work").unwrap();
        }
        *server.refuse_deletes.lock().unwrap() = Some(503);
        server.trash_list(WORK);
        sync(&store, &server).await.unwrap();
        *server.refuse_deletes.lock().unwrap() = None;
        server.put_external(A, &repeats("NONSENSE"));
        settle(&store, &server).await;
        let task = only_a(&store, &server).1;
        assert_eq!(task.rrule.as_deref(), Some("FREQ=NONSENSE"));
        assert_eq!(task.status, Status::NeedsAction);
        assert!(task.source.unwrap().starts_with("rescued:"));
    }

    #[tokio::test]
    async fn a_task_that_was_in_a_list_the_phone_deleted_is_gone() {
        let (store, server) = two_lists().await;
        let moved = {
            let mut s = store.lock().unwrap();
            s.move_to(A, "Work").unwrap().href
        };
        settle(&store, &server).await;
        let edit = [Edit::Priority(1)];
        let edited = store.lock().unwrap().edit(&moved, &edit, Utc::now());
        edited.unwrap();
        server.trash_list(WORK);
        sync(&store, &server).await.unwrap();
        settle(&store, &server).await;
        assert!(!known(&store, "A"));
        assert_eq!(server.files(), []);
    }

    /// A list that he makes here while a round is under way is not in what
    /// the server said its lists are.
    #[tokio::test]
    async fn a_list_made_here_during_a_round_stays_with_its_tasks_and_link() {
        const NEW: &str = "/cal/new/";
        for during in ["PROPFIND home", "REPORT /cal/inbox/"] {
            let (store, server) = two_lists().await;
            let server = Arc::new(server);
            server.put_external("/cal/inbox/B.ics", &phone_task("B", "So that it is read"));
            let (here, there) = (store.clone(), server.clone());
            let makes = move || {
                there.add_list(NEW, "New");
                let list = |href: &str, name: &str| RemoteList {
                    href: href.into(),
                    name: name.into(),
                    color: None,
                    order: None,
                    sync_token: None,
                    ctag: None,
                    writable: true,
                };
                let mut s = here.lock().unwrap();
                s.apply_lists(&[list(LIST, "Inbox"), list(WORK, "Work"), list(NEW, "New")])
                    .unwrap();
                s.gh_link("jaehho/demo", NEW).unwrap();
                let edits = [Edit::Summary("In the new list".into())];
                s.create("New", &edits, Utc::now()).unwrap();
            };
            *server.during_answer.lock().unwrap() = Some((during, Box::new(makes)));
            for _ in 0..3 {
                sync(&store, &*server).await.unwrap();
                let s = store.lock().unwrap();
                assert_eq!(s.list_tasks(NEW).unwrap().len(), 1, "{during}");
                let link = ("jaehho/demo".to_string(), NEW.to_string());
                assert_eq!(s.gh_links().unwrap(), [link], "{during}");
            }
            assert!(server.files().iter().any(|(href, _)| href.starts_with(NEW)));
        }
    }

    /// What the log keeps, oldest first.
    fn replaced(store: &Mutex<Store>) -> Vec<(TextField, String)> {
        let rows = store.lock().unwrap().replaced_since(0).unwrap();
        rows.into_iter().map(|(_, r)| (r.field, r.text)).collect()
    }

    /// #83.
    #[tokio::test]
    async fn a_text_from_the_phone_that_he_typed_over_unseen_is_in_the_log() {
        let phone = || {
            let notes = "SUMMARY:Phone\r\nDESCRIPTION:Two\\nlines\r\n";
            phone_task("A", "Phone").replace("SUMMARY:Phone\r\n", notes)
        };
        let typed = [
            Edit::Summary("Here".into()),
            Edit::Description(Some("Mine".into())),
        ];
        // Where the phone has the task, and whether he moved it.
        for (at, moved) in [(A, false), (A, true), ("/cal/work/phone.ics", false)] {
            let (store, server) = two_lists().await;
            {
                let mut s = store.lock().unwrap();
                s.edit(A, &typed, Utc::now()).unwrap();
                if moved {
                    s.move_to(A, "Work").unwrap();
                }
            }
            server.remove_external(A);
            server.put_external(at, &phone());
            settle(&store, &server).await;
            let task = only_a(&store, &server).1;
            assert_eq!(task.summary, "Here");
            assert_eq!(task.description.as_deref(), Some("Mine"));
            let kept = [
                (TextField::Title, "Phone".to_string()),
                (TextField::Notes, "Two\nlines".to_string()),
            ];
            assert_eq!(replaced(&store), kept, "{at} {moved}");
        }
    }

    #[tokio::test]
    async fn a_text_that_nobody_lost_is_not_in_the_log() {
        let typed = |text: &str| [Edit::Description(Some(text.into()))];
        let file = |notes: &str| {
            let line = format!("SUMMARY:A\r\nDESCRIPTION:{notes}\r\n");
            phone_task("A", "A").replace("SUMMARY:A\r\n", &line)
        };
        // Seen before he typed.
        let (store, server) = two_lists().await;
        server.put_external(A, &file("Phone"));
        settle(&store, &server).await;
        let edited = store.lock().unwrap().edit(A, &typed("One"), Utc::now());
        edited.unwrap();
        settle(&store, &server).await;
        // His own, whose answer was lost.
        for text in ["Two", "Three"] {
            let edited = store.lock().unwrap().edit(A, &typed(text), Utc::now());
            edited.unwrap();
            *server.lose_next_response.lock().unwrap() = true;
            assert!(sync(&store, &server).await.is_err());
        }
        // What a server makes of the notes it had, no notes, and the same.
        for theirs in ["Three  ", "", "Four"] {
            let edited = store.lock().unwrap().edit(A, &typed("Four"), Utc::now());
            edited.unwrap();
            server.put_external(A, &file(theirs));
            settle(&store, &server).await;
            let there = server.data(A).unwrap();
            assert!(there.contains("DESCRIPTION:Four\r\n"), "{there}");
            server.put_external(A, &file("Three"));
            settle(&store, &server).await;
        }
        assert_eq!(replaced(&store), []);
    }

    /// The phone moves a file: gone here, there under a name of its own.
    fn phone_moves(server: &Server, from: &str, to: &str, data: &str) {
        server.remove_external(from);
        server.put_external(to, data);
    }

    /// #80.
    #[tokio::test]
    async fn an_edit_finds_the_task_that_the_phone_moved() {
        // The list read after the old one, and the one read before it.
        for to in ["/cal/work/phone.ics", "/cal/errands/A.ics"] {
            let (store, server) = two_lists().await;
            server.add_list("/cal/errands/", "Errands");
            settle(&store, &server).await;
            {
                let mut s = store.lock().unwrap();
                let edits = [Edit::Priority(1), Edit::Complete(Utc::now())];
                s.edit(A, &edits, Utc::now()).unwrap();
                s.snooze(A, Utc::now()).unwrap();
            }
            phone_moves(&server, A, to, &phone_task("A", "Renamed on the phone"));
            settle(&store, &server).await;
            let moved = row(&store, to).task;
            assert_eq!(moved.summary, "Renamed on the phone");
            assert_eq!((moved.priority, moved.status), (1, Status::Completed));
            let files = server.files();
            assert_eq!(files.len(), 1);
            assert_eq!(Task::from_ical(&Ical::parse(&files[0].1)).unwrap(), moved);
            let s = store.lock().unwrap();
            assert!(s.get(A).unwrap().is_none());
            assert_eq!(s.snoozed().unwrap()[0].0, to);
        }
    }

    #[tokio::test]
    async fn an_edit_finds_the_task_that_the_phone_saved_from_a_list_it_deleted() {
        for purged in [true, false] {
            let (store, server) = two_lists().await;
            let (old, new) = ("/cal/work/B.ics", "/cal/inbox/B.ics");
            server.put_external(old, &phone_task("B", "Saved"));
            settle(&store, &server).await;
            let edit = [Edit::Priority(1)];
            let edited = store.lock().unwrap().edit(old, &edit, Utc::now());
            edited.unwrap();
            phone_moves(&server, old, new, &phone_task("B", "Saved"));
            match purged {
                true => server.purge_list(WORK),
                false => server.trash_list(WORK),
            }
            settle(&store, &server).await;
            assert_eq!(row(&store, new).task.priority, 1);
            assert!(server.data(new).unwrap().contains("PRIORITY:1"));
            assert_eq!(store.lock().unwrap().lists().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn an_edit_waits_while_the_task_may_be_in_a_list_that_cannot_be_read() {
        let (store, server) = two_lists().await;
        store
            .lock()
            .unwrap()
            .edit(A, &[Edit::Priority(1)], Utc::now())
            .unwrap();
        let moved = "/cal/work/A.ics";
        phone_moves(&server, A, moved, &phone_task("A", "From the phone"));
        *server.unreadable.lock().unwrap() = Some((WORK.into(), 503));
        for _ in 0..3 {
            let r = sync(&store, &server).await.unwrap();
            assert_eq!(r.problems.len(), 1, "{:?}", r.problems);
            assert_eq!(row(&store, A).task.priority, 1);
        }
        *server.unreadable.lock().unwrap() = None;
        settle(&store, &server).await;
        assert_eq!(only_a(&store, &server).1.priority, 1);
    }

    /// The server answers for another hour.
    pub fn an_hour_passes(store: &Mutex<Store>) {
        let s = store.lock().unwrap();
        let now: i64 = s
            .meta(SERVER_TIME)
            .unwrap()
            .map_or(0, |t| t.parse().unwrap());
        s.set_meta(SERVER_TIME, &(now + 3600).to_string()).unwrap();
    }

    const BAD: &str = "/cal/bad/";
    const COPY: &str = "/cal/errands/copy.ics";

    /// Three lists, and one that answers with this status when it is read.
    async fn a_bad_list(status: u16) -> (Arc<Mutex<Store>>, Server) {
        let (store, server) = two_lists().await;
        server.add_list("/cal/errands/", "Errands");
        server.add_list(BAD, "Bad");
        *server.unreadable.lock().unwrap() = Some((BAD.into(), status));
        assert_eq!(sync(&store, &server).await.is_err(), status == TIMES_OUT);
        (store, server)
    }

    #[tokio::test]
    async fn what_waits_goes_on_when_a_list_could_not_be_read_for_an_hour() {
        for status in [503, 404, TIMES_OUT] {
            let (store, server) = a_bad_list(status).await;
            // Moved here, deleted on the phone; and an upload that was lost.
            store.lock().unwrap().move_to(A, "Work").unwrap();
            server.remove_external(A);
            let new = add(&store, &[Edit::Summary("Made here".into())]);
            *server.lose_next_response.lock().unwrap() = true;
            assert!(sync(&store, &server).await.is_err());
            server.remove_external(&new.href);
            for _ in 0..3 {
                let round = sync(&store, &server).await;
                assert_eq!(round.is_err(), status == TIMES_OUT);
            }
            assert_eq!(
                store.lock().unwrap().pending().unwrap().len(),
                3,
                "{status}"
            );

            an_hour_passes(&store);
            for _ in 0..2 {
                sync(&store, &server).await.unwrap();
            }
            assert_eq!(store.lock().unwrap().pending().unwrap(), [], "{status}");
            assert!(only_a(&store, &server).0.starts_with(WORK), "{status}");
            assert!(server.data(&new.href).is_some(), "{status}");
        }
    }

    /// The hour is one in which the server answered: a list that failed
    /// before a night asleep and after it did so twice.
    #[tokio::test]
    async fn a_night_asleep_is_not_an_hour_in_which_a_list_could_not_be_read() {
        let (store, server) = a_bad_list(503).await;
        store.lock().unwrap().move_to(A, "Work").unwrap();
        server.remove_external(A);
        sync(&store, &server).await.unwrap();
        store
            .lock()
            .unwrap()
            .reached(Utc::now() + chrono::Duration::hours(9))
            .unwrap();
        sync(&store, &server).await.unwrap();
        assert_eq!(store.lock().unwrap().pending().unwrap().len(), 2);
    }

    /// Nor does the time for which a list cannot be read make a move of a
    /// copy that came to another list in the meantime.
    #[tokio::test]
    async fn a_copy_that_came_while_a_list_could_not_be_read_is_not_a_move() {
        for status in [503, 403, 404] {
            for (moved, hour) in [(true, false), (false, false), (true, true), (false, true)] {
                let (store, server) = a_bad_list(status).await;
                let copy = phone_task("A", "Another");
                server.put_external(COPY, &copy);
                for _ in 0..2 {
                    sync(&store, &server).await.unwrap();
                }
                {
                    let mut s = store.lock().unwrap();
                    match moved {
                        true => drop(s.move_to(A, "Work").unwrap()),
                        false => drop(s.edit(A, &[Edit::Priority(1)], Utc::now()).unwrap()),
                    }
                }
                server.remove_external(A);
                sync(&store, &server).await.unwrap();
                if hour {
                    an_hour_passes(&store);
                }
                *server.unreadable.lock().unwrap() = None;
                settle(&store, &server).await;
                assert_eq!(server.data(COPY), Some(copy), "{status} {moved} {hour}");
                assert!(!row(&store, COPY).pending);
                let work = store.lock().unwrap().list_tasks(WORK).unwrap();
                assert_eq!(work.len(), usize::from(moved), "{status} {hour}");
            }
        }
    }

    /// The same where the task itself is in the list that cannot be read:
    /// for an hour nobody can tell, and then a copy is one.
    #[tokio::test]
    async fn a_copy_of_a_task_in_the_list_that_could_not_be_read_is_not_a_move() {
        for unanswered in [true, false] {
            let (store, server) = a_bad_list(503).await;
            *server.unreadable.lock().unwrap() = None;
            settle(&store, &server).await;
            let there = store.lock().unwrap().move_to(A, "Bad").unwrap().href;
            match unanswered {
                true => {
                    *server.lose_next_response.lock().unwrap() = true;
                    assert!(sync(&store, &server).await.is_err());
                }
                false => settle(&store, &server).await,
            }
            *server.unreadable.lock().unwrap() = Some((BAD.into(), 503));
            let copy = phone_task("A", "Another");
            server.put_external(COPY, &copy);
            sync(&store, &server).await.unwrap();
            an_hour_passes(&store);
            sync(&store, &server).await.unwrap();
            let edited = store
                .lock()
                .unwrap()
                .edit(&there, &[Edit::Priority(1)], Utc::now());
            edited.unwrap();
            server.remove_external(&there);
            sync(&store, &server).await.unwrap();
            *server.unreadable.lock().unwrap() = None;
            settle(&store, &server).await;
            assert_eq!(server.data(COPY), Some(copy), "{unanswered}");
        }
    }

    /// A new task whose first upload was not answered, which the phone moved
    /// and wrote notes on, and which he then moved back.
    #[tokio::test]
    async fn what_the_phone_wrote_stays_when_he_moves_the_task_on_from_there() {
        let (store, server) = two_lists().await;
        let new = add(&store, &[Edit::Summary("Made here".into())]);
        *server.lose_next_response.lock().unwrap() = true;
        assert!(sync(&store, &server).await.is_err());
        let data = server.data(&new.href).unwrap();
        let title = "SUMMARY:Made here\r\n";
        let noted = data.replace(title, &format!("{title}DESCRIPTION:Hers\r\n"));
        let there = "/cal/work/phone.ics";
        phone_moves(&server, &new.href, there, &noted);
        *server.unreadable.lock().unwrap() = Some((LIST.into(), 503));
        sync(&store, &server).await.unwrap();
        let moved = store.lock().unwrap().move_to(there, "Inbox");
        moved.unwrap();
        // Once more, before the old file is deleted.
        server.put_external(there, &noted.replace("Hers", "Hers again"));
        *server.unreadable.lock().unwrap() = None;
        settle(&store, &server).await;
        let task = store.lock().unwrap().find(&new.task.uid).unwrap().task;
        assert_eq!(task.description.as_deref(), Some("Hers again"));
        assert_eq!(server.files().len(), 2, "A and the new one");
    }

    /// The phone moved the task that he had edited, and he sees it in both
    /// lists until the old one is read. What he then moves is the new one.
    #[tokio::test]
    async fn an_edit_finds_the_task_that_he_moved_on_from_where_the_phone_put_it() {
        for (cut, moved_before) in [(true, false), (false, false), (true, true)] {
            let (store, server) = two_lists().await;
            server.add_list("/cal/errands/", "Errands");
            settle(&store, &server).await;
            let edits = [
                Edit::Summary("Typed here".into()),
                Edit::Description(Some("A long text".into())),
            ];
            {
                let mut s = store.lock().unwrap();
                s.edit(A, &edits, Utc::now()).unwrap();
                if moved_before {
                    s.move_to(A, "Work").unwrap();
                }
            }
            let new = "/cal/errands/A.ics";
            let data = phone_task("A", "From the phone").replace("ORDER:7", "ORDER:8");
            phone_moves(&server, A, new, &data);
            let here = store.clone();
            let moves = move || drop(here.lock().unwrap().move_to(new, "Work").unwrap());
            if cut {
                *server.unreadable.lock().unwrap() = Some((LIST.into(), 503));
                sync(&store, &server).await.unwrap();
                moves();
                *server.unreadable.lock().unwrap() = None;
            } else {
                let read = "REPORT /cal/inbox/";
                *server.during_answer.lock().unwrap() = Some((read, Box::new(moves)));
                sync(&store, &server).await.unwrap();
            }
            settle(&store, &server).await;
            let (href, task) = only_a(&store, &server);
            assert!(href.starts_with(WORK), "{href}");
            assert_eq!(task.summary, "Typed here");
            assert_eq!(task.description.as_deref(), Some("A long text"));
            assert!(server.data(&href).unwrap().contains("ORDER:8"));
        }
    }

    /// #80. His move wins, with what the phone changed.
    #[tokio::test]
    async fn a_task_both_sides_moved_to_different_lists_is_in_his() {
        for to in ["/cal/errands/A.ics", "/cal/zoo/phone.ics"] {
            let (store, server) = two_lists().await;
            server.add_list("/cal/errands/", "Errands");
            server.add_list("/cal/zoo/", "Zoo");
            settle(&store, &server).await;
            {
                let mut s = store.lock().unwrap();
                let moved = s.move_to(A, "Work").unwrap().href;
                s.edit(&moved, &[Edit::Priority(1)], Utc::now()).unwrap();
            }
            phone_moves(&server, A, to, &phone_task("A", "Renamed on the phone"));
            settle(&store, &server).await;
            assert!(server.data(to).is_none());
            let (href, task) = only_a(&store, &server);
            assert!(href.starts_with(WORK));
            assert_eq!(task.summary, "Renamed on the phone");
            assert_eq!(task.priority, 1);
        }
    }

    /// Two files of one UID, as a copy between lists leaves them, are two
    /// tasks as far as anybody can tell.
    #[tokio::test]
    async fn a_copy_in_another_list_is_not_taken_for_a_move() {
        for moved in [true, false] {
            let (store, server) = two_lists().await;
            let (first, second) = ("/cal/errands/A.ics", "/cal/work/A.ics");
            server.add_list("/cal/errands/", "Errands");
            server.add_list("/cal/zoo/", "Zoo");
            server.put_external(first, &phone_task("A", "Another"));
            settle(&store, &server).await;
            server.put_external(second, &phone_task("A", "Mine"));
            settle(&store, &server).await;
            {
                let mut s = store.lock().unwrap();
                match moved {
                    true => drop(s.move_to(second, "Zoo").unwrap()),
                    false => drop(s.edit(second, &[Edit::Priority(1)], Utc::now()).unwrap()),
                }
            }
            server.remove_external(second);
            settle(&store, &server).await;
            assert_eq!(server.data(first).unwrap(), phone_task("A", "Another"));
            assert_eq!(row(&store, first).task.summary, "Another");
            let zoo = store.lock().unwrap().list_tasks("/cal/zoo/").unwrap();
            assert_eq!(zoo.len(), usize::from(moved));
            assert!(zoo.iter().all(|r| r.task.summary == "Mine"));
        }
    }

    /// #80, the case in its comment: the old file's delete could not go out,
    /// the phone moved the task to the list he moved it to, and back.
    #[tokio::test]
    async fn a_task_the_phone_moved_back_outlives_the_delete_of_its_old_file() {
        for edited in [false, true] {
            for back in [A, "/cal/inbox/phone.ics", "/cal/errands/A.ics"] {
                let (store, server) = two_lists().await;
                server.add_list("/cal/errands/", "Errands");
                settle(&store, &server).await;
                let there = "/cal/work/A.ics";
                let data = phone_task("A", "From the phone");
                store.lock().unwrap().move_to(A, "Work").unwrap();
                server.put_external(there, &data);
                *server.refuse_deletes.lock().unwrap() = Some(503);
                sync(&store, &server).await.unwrap();
                *server.refuse_deletes.lock().unwrap() = None;
                assert_eq!(row(&store, there).etag, Some(server.etag(there)));
                if edited {
                    let edit = [Edit::Priority(1)];
                    let mut s = store.lock().unwrap();
                    s.edit(there, &edit, Utc::now()).unwrap();
                }
                server.remove_external(A);
                phone_moves(&server, there, back, &data);
                settle(&store, &server).await;
                let (href, task) = only_a(&store, &server);
                assert_eq!(href, back);
                assert_eq!(task.priority, u8::from(edited));
            }
        }
    }

    const CALENDAR: &str = "/cal/personal/";
    const MEETING: &str = "/cal/personal/M.ics";

    fn phone_event(summary: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//iOS 18.6//EN\r\nBEGIN:VEVENT\r\nUID:M\r\n\
DTSTART:20260914T140000Z\r\nDTEND:20260914T150000Z\r\nSUMMARY:{summary}\r\nX-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    }

    fn sept(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 9, day).unwrap()
    }

    fn summaries(store: &Mutex<Store>, day: NaiveDate) -> Vec<String> {
        let events = store.lock().unwrap().events_on(day).unwrap();
        events.into_iter().map(|e| e.summary).collect()
    }

    #[tokio::test]
    async fn events_come_down_their_own_path_and_nothing_goes_back() {
        let (store, server) = setup();
        server.add_calendar(CALENDAR, "Personal");
        server.put_external(MEETING, &phone_event("Dentist"));

        let r = sync(&store, &server).await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        assert_eq!(r.fetched, 2, "the task and the event");
        assert_eq!(summaries(&store, sept(14)), ["Dentist"]);
        assert!(summaries(&store, sept(15)).is_empty());
        // Task lists stay VTODO: the calendar is no list, its event no task.
        let lists = store.lock().unwrap().lists().unwrap();
        assert_eq!(lists.len(), 1);
        assert!(store.lock().unwrap().get(MEETING).unwrap().is_none());

        // The stored copy is the server's, byte for byte.
        assert_eq!(
            store.lock().unwrap().event_ics(MEETING).unwrap().as_deref(),
            server.data(MEETING).as_deref()
        );

        // Idle costs the one PROPFIND it always did.
        server.requests.lock().unwrap().clear();
        let r = sync(&store, &server).await.unwrap();
        assert!(!r.changed());
        assert_eq!(*server.requests.lock().unwrap(), ["PROPFIND home"]);

        // A change on the phone arrives; a removal leaves.
        server.put_external(MEETING, &phone_event("Dentist moved"));
        assert_eq!(sync(&store, &server).await.unwrap().fetched, 1);
        assert_eq!(summaries(&store, sept(14)), ["Dentist moved"]);
        server.remove_external(MEETING);
        assert_eq!(sync(&store, &server).await.unwrap().removed, 1);
        assert!(summaries(&store, sept(14)).is_empty());

        let writes = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.starts_with("PUT") || r.starts_with("DELETE"))
            .count();
        assert_eq!(writes, 0, "events are only read");
    }

    #[tokio::test]
    async fn a_calendar_gone_from_the_server_takes_its_events() {
        let (store, server) = setup();
        server.add_calendar(CALENDAR, "Personal");
        server.put_external(MEETING, &phone_event("Dentist"));
        sync(&store, &server).await.unwrap();
        assert_eq!(summaries(&store, sept(14)).len(), 1);

        server.remove_calendar(CALENDAR);
        let r = sync(&store, &server).await.unwrap();
        assert!(r.lists_changed);
        assert!(summaries(&store, sept(14)).is_empty());
        assert_eq!(row(&store, "/cal/inbox/A.ics").task.uid, "A", "tasks stay");
    }

    #[tokio::test]
    async fn a_collection_of_both_keeps_tasks_and_events_apart() {
        let store =
            Mutex::new(Store::in_memory("America/New_York".parse::<Tz>().unwrap()).unwrap());
        let server = Server::with_list(LIST, "Both");
        server.put_external("/cal/inbox/A.ics", &phone_task("A", "A task"));
        server.put_external("/cal/inbox/M.ics", &phone_event("A meeting"));
        // Listed twice, as a home with no component set is.
        struct Twice(Server);
        impl Remote for Twice {
            async fn collections(&self) -> Result<Home, RemoteError> {
                let mut home = self.0.collections().await?;
                home.calendars = home.lists.clone();
                Ok(home)
            }
            async fn changes(&self, l: &str, t: Option<&str>) -> Result<Changes, RemoteError> {
                self.0.changes(l, t).await
            }
            async fn fetch(&self, l: &str, h: &[String]) -> Result<Vec<Fetched>, RemoteError> {
                self.0.fetch(l, h).await
            }
            async fn create(&self, h: &str, i: &str) -> Result<Option<String>, RemoteError> {
                self.0.create(h, i).await
            }
            async fn update(
                &self,
                h: &str,
                i: &str,
                e: &str,
            ) -> Result<Option<String>, RemoteError> {
                self.0.update(h, i, e).await
            }
            async fn delete(&self, h: &str, e: &str) -> Result<(), RemoteError> {
                self.0.delete(h, e).await
            }
        }
        let r = sync(&store, &Twice(server)).await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        assert_eq!(summaries(&store, sept(14)), ["A meeting"]);
        assert!(
            store
                .lock()
                .unwrap()
                .get("/cal/inbox/M.ics")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .lock()
                .unwrap()
                .get("/cal/inbox/A.ics")
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .lock()
                .unwrap()
                .event_ics("/cal/inbox/A.ics")
                .unwrap()
                .is_none()
        );
    }
}
