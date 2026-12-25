//! The daemon's state and everything it does with it. The D-Bus service,
//! notification buttons, and system events all come through here.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use asst_core::api::{
    AddSpec, Added, Change, Fault, LinkState, LinkView, ListChange, ListSpec, ListView,
    PendingRename, ReplacedText, RestoredNotes, Settings, SettingsChange, StatusView, SyncState,
    TaskView, copy_source, short_ids,
};
use asst_core::caldav::{self, Account, CalDav, RemoteError, RemoteList};
use asst_core::config::{self, AccountConfig, Config};
use asst_core::github::{self, ReplacedNotes};
use asst_core::quickadd::{self, Kind, Reminder};
use asst_core::store::{
    GH_LOG_ALL, GhLinkRow, LogRow, Query, Replaced, Row, Store, StoreError, TextField,
};
use asst_core::sync::{self, Report, SyncError};
use asst_core::task::{Edit, priority_from_level};
use asst_core::time::{Trigger, When};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use tokio::sync::{Notify, futures::Notified, watch};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Config(#[from] config::ConfigError),
    #[error(transparent)]
    Track(#[from] asst_core::track::TrackError),
    #[error("this needs a connection to the server")]
    Offline,
}

/// A failed list request, in the words a person needs.
fn remote_error(e: RemoteError) -> Error {
    match e {
        RemoteError::Network(_) => Error::Offline,
        RemoteError::Unauthorized => {
            Error::Invalid("the server rejected the app password; run `asst login`".into())
        }
        RemoteError::Status(403) => Error::Invalid("the server does not allow that".into()),
        RemoteError::Status(405) => {
            Error::Invalid("the server does not support that for this list".into())
        }
        other => Error::Remote(other),
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub struct Daemon {
    store: Mutex<Store>,
    config: RwLock<Config>,
    /// The machine's zone: what counts as today, and when a floating time
    /// is. timedated says when it changes (`set_zone`).
    zone: RwLock<Tz>,
    remote: tokio::sync::Mutex<Option<Arc<CalDav>>>,
    status: Mutex<StatusView>,
    wake_sync: Notify,
    /// The sync interval changed: the loop's current sleep is recomputed.
    settings_changed: Notify,
    requested: AtomicU64,
    completed: watch::Sender<(u64, std::result::Result<Report, String>)>,
    /// The time-reminder loop recomputes: [`Daemon::wake_reminder_loops`].
    wake_reminders: Notify,
    /// The location loop looks again for place reminders: the same.
    wake_places: Notify,
    /// Tasks changed, here or on the server, or links did: a GitHub pass.
    pub wake_github: Notify,
    /// How each linked repo's last pass went: when it last worked, and
    /// what is wrong now.
    gh_state: Mutex<HashMap<String, GhState>>,
    events: tokio::sync::mpsc::UnboundedSender<Event>,
}

/// How a linked repo's last GitHub pass went.
#[derive(Clone, Default)]
struct GhState {
    synced: Option<DateTime<Utc>>,
    error: Option<String>,
    /// Why the repo's issues are not being read, for as long as it holds.
    hold: Option<Hold>,
    /// Whether the last record GitHub gave says anyone can read the repo.
    /// None until a look this run.
    public: Option<bool>,
    /// Tasks another app filed that the user asked to publish anyway
    /// (`publish`). In memory: the pair the next pass makes is what lasts.
    publish: HashSet<String>,
}

/// A finding that stops a link's pass until the repo is confirmed to be
/// the one that was linked. Kept in memory: nothing is written for it, and
/// the next look at the repo finds it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hold {
    pub state: LinkState,
    pub note: String,
    pub since: DateTime<Utc>,
}

/// A link missing for this long gets a hint at the way out.
const UNLINK_HINT_AFTER: chrono::Duration =
    chrono::Duration::days(github::limits::UNLINK_HINT_DAYS);

/// What a link needs a look for, if anything: a held pass first, then a
/// rename its list has not followed, then an archived repo. `open` is the
/// list's open tasks, for the archived note.
#[derive(Debug, PartialEq, Eq)]
struct Condition {
    state: LinkState,
    note: String,
    since: Option<DateTime<Utc>>,
}

fn link_condition(
    row: &GhLinkRow,
    list_name: &str,
    hold: Option<&Hold>,
    open: usize,
    zone: Tz,
    now: DateTime<Utc>,
) -> Option<Condition> {
    let day = |at: DateTime<Utc>| at.with_timezone(&zone).format("%Y-%m-%d").to_string();
    if let Some(h) = hold {
        let gone_a_while = h.state == LinkState::Unreachable && now - h.since >= UNLINK_HINT_AFTER;
        let note = if gone_a_while {
            format!(
                "{}; asst unlink {} if it is gone for good",
                h.note, row.repo
            )
        } else {
            h.note.clone()
        };
        return Some(Condition {
            state: h.state,
            note,
            since: Some(h.since),
        });
    }
    if let (Some(from), Some(at)) = (&row.follow_from, row.follow_at) {
        let at = DateTime::from_timestamp(at, 0)?;
        return Some(Condition {
            state: LinkState::Renamed,
            note: format!(
                "renamed from {from} on {}; the list is still called {list_name:?}",
                day(at)
            ),
            since: Some(at),
        });
    }
    let first_seen = DateTime::from_timestamp(row.archived.filter(|t| *t > 0)?, 0)?;
    // Archiving the list in the window only hides it: it still syncs, and
    // its reminders still ring
    let tasks = match open {
        0 => "no open tasks here".to_string(),
        1 => "1 task is still open here (a list archived in the window still syncs and rings)"
            .to_string(),
        n => format!(
            "{n} tasks are still open here (a list archived in the window still syncs and rings)"
        ),
    };
    Some(Condition {
        state: LinkState::Archived,
        note: format!(
            "archived on GitHub, first seen {}; {tasks}",
            day(first_seen)
        ),
        since: Some(first_seen),
    })
}

/// The rename the link's list has yet to follow, if there is one.
fn pending_rename(row: &GhLinkRow) -> Option<PendingRename> {
    Some(PendingRename {
        from: row.follow_from.clone()?,
        since: DateTime::from_timestamp(row.follow_at?, 0)?,
    })
}

/// What the D-Bus side should tell clients.
pub enum Event {
    Changed,
    Status(StatusView),
    LoginDone(bool, String),
    /// What was typed here took the place of a text changed elsewhere.
    TextReplaced(ReplacedText),
    /// Something to tell the person with a desktop notification, for what
    /// the daemon did without being asked.
    Notice {
        summary: String,
        body: String,
    },
}

impl Daemon {
    pub fn new(
        config: Config,
        mut store: Store,
        zone: Tz,
    ) -> (Arc<Daemon>, tokio::sync::mpsc::UnboundedReceiver<Event>) {
        let (events, rx) = tokio::sync::mpsc::unbounded_channel();
        store.set_inbox(config.inbox.clone());
        let state = if config.account.is_some() {
            SyncState::Idle
        } else {
            SyncState::NoAccount
        };
        let status = StatusView {
            state,
            message: None,
            server: config.account.as_ref().map(|a| a.server.clone()),
            username: config.account.as_ref().map(|a| a.username.clone()),
            last_sync: None,
            pending: store.pending().map(|p| p.len()).unwrap_or(0),
            zone: zone.name().to_string(),
            location: None,
            fault: None,
        };
        let daemon = Daemon {
            store: Mutex::new(store),
            config: RwLock::new(config),
            zone: RwLock::new(zone),
            remote: tokio::sync::Mutex::new(None),
            status: Mutex::new(status),
            wake_sync: Notify::new(),
            settings_changed: Notify::new(),
            requested: AtomicU64::new(0),
            completed: watch::channel((0, Ok(Report::default()))).0,
            wake_reminders: Notify::new(),
            wake_places: Notify::new(),
            wake_github: Notify::new(),
            gh_state: Mutex::default(),
            events,
        };
        (Arc::new(daemon), rx)
    }

    pub fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn zone(&self) -> Tz {
        *self.zone.read().unwrap_or_else(|p| p.into_inner())
    }

    /// The machine moved to `zone` (#34). What counts as today, the due
    /// dates the store keeps as local days and the reminders of floating
    /// times all move with it, as a restart would have moved them, and
    /// clients hear of it.
    pub fn set_zone(&self, zone: Tz) {
        if self.zone() == zone {
            return;
        }
        if let Err(e) = self.store().set_zone(zone) {
            log::warn!("moving due dates to {}: {e}", zone.name());
        }
        *self.zone.write().unwrap_or_else(|p| p.into_inner()) = zone;
        log::info!("the time zone is now {}", zone.name());
        {
            let mut s = self.status.lock().unwrap_or_else(|p| p.into_inner());
            s.zone = zone.name().to_string();
            self.emit(Event::Status(s.clone()));
        }
        self.emit(Event::Changed);
        self.wake_reminder_loops();
    }

    /// Tasks, their reminders or the time changed: each loop that rings
    /// reminders recomputes. A `Notify` each, since `notify_one` wakes one
    /// waiting task only, and with one between them a change reached the
    /// time reminders or the place reminders, never both (#46).
    pub fn wake_reminder_loops(&self) {
        self.wake_reminders.notify_one();
        self.wake_places.notify_one();
    }

    /// The time-reminder loop's wait for [`Daemon::wake_reminder_loops`].
    pub fn reminders_woken(&self) -> Notified<'_> {
        self.wake_reminders.notified()
    }

    /// The location loop's wait for [`Daemon::wake_reminder_loops`].
    pub fn places_woken(&self) -> Notified<'_> {
        self.wake_places.notified()
    }

    fn now_local(&self) -> DateTime<Tz> {
        Utc::now().with_timezone(&self.zone())
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    /// Tell the person something with a desktop notification.
    pub fn notify(&self, summary: &str, body: &str) {
        self.emit(Event::Notice {
            summary: summary.to_string(),
            body: body.to_string(),
        });
    }

    /// Tell clients which texts were replaced since the log ended at `end`.
    fn tell_replaced(&self, end: i64) {
        match self.store().replaced_since(end) {
            Ok(new) => {
                for (row, Replaced { field, uid, text }) in new {
                    self.emit(Event::TextReplaced(ReplacedText {
                        row,
                        uid,
                        field,
                        text,
                    }));
                }
            }
            Err(e) => log::warn!("reading the log: {e}"),
        }
    }

    /// Tasks changed here: tell clients, rearm reminders, send soon.
    fn changed_locally(&self) {
        self.changed_from_github();
        self.wake_github.notify_one();
    }

    /// Tasks changed by a GitHub pass: all of the above but another pass,
    /// which would only read back its own writes.
    pub fn changed_from_github(&self) {
        self.emit(Event::Changed);
        self.wake_reminder_loops();
        self.wake_sync.notify_one();
        self.refresh_pending();
    }

    fn refresh_pending(&self) {
        let pending = self.store().pending().map(|p| p.len()).unwrap_or(0);
        let mut s = self.status.lock().unwrap_or_else(|p| p.into_inner());
        if s.pending != pending {
            s.pending = pending;
            self.emit(Event::Status(s.clone()));
        }
    }

    fn set_status(&self, state: SyncState, message: Option<String>, synced: bool) {
        let pending = self.store().pending().map(|p| p.len()).unwrap_or(0);
        let cfg = self.config();
        let mut s = self.status.lock().unwrap_or_else(|p| p.into_inner());
        let before = s.clone();
        s.state = state;
        s.message = message;
        if synced {
            s.last_sync = Some(Utc::now());
        }
        s.server = cfg.account.as_ref().map(|a| a.server.clone());
        s.username = cfg.account.as_ref().map(|a| a.username.clone());
        s.pending = pending;
        if (
            before.state,
            &before.message,
            before.pending,
            &before.server,
        ) != (s.state, &s.message, s.pending, &s.server)
        {
            self.emit(Event::Status(s.clone()));
        }
    }

    /// Location reminders cannot ring here, and why; none when they can,
    /// or when there are none to ring. Clients hear of a change.
    pub fn set_location_problem(&self, problem: Option<String>) {
        let mut s = self.status.lock().unwrap_or_else(|p| p.into_inner());
        if s.location != problem {
            s.location = problem;
            self.emit(Event::Status(s.clone()));
        }
    }

    /// How the last run ended, when that was by a fault.
    pub fn set_last_fault(&self, fault: Option<Fault>) {
        let mut s = self.status.lock().unwrap_or_else(|p| p.into_inner());
        s.fault = fault;
    }

    pub fn status(&self) -> StatusView {
        self.refresh_pending();
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    // -- sync ---------------------------------------------------------------

    pub fn request_sync(&self) {
        self.wake_sync.notify_one();
    }

    /// Sync now and wait for that round (or a later one) to finish. A
    /// GitHub pass is asked for too; it runs on its own loop, apart from
    /// the round that is waited for.
    pub async fn sync_and_wait(&self) -> std::result::Result<Report, String> {
        let want = self.requested.fetch_add(1, Ordering::SeqCst) + 1;
        let mut rx = self.completed.subscribe();
        self.wake_sync.notify_one();
        self.wake_github.notify_one();
        match rx.wait_for(|(generation, _)| *generation >= want).await {
            Ok(done) => done.1.clone(),
            Err(_) => Err("the daemon is shutting down".into()),
        }
    }

    pub async fn sync_loop(self: Arc<Self>) {
        loop {
            let generation = self.requested.load(Ordering::SeqCst);
            let result = self.sync_once().await;
            let _ = self.completed.send_replace((generation, result));
            let slept = tokio::time::Instant::now();
            loop {
                let interval = Duration::from_secs(self.config().interval.max(15));
                tokio::select! {
                    _ = tokio::time::sleep_until(slept + interval) => break,
                    _ = self.wake_sync.notified() => {
                        // Let a burst of edits land in one round.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        break;
                    }
                    // A new interval counts from the last round, not from now.
                    _ = self.settings_changed.notified() => {}
                }
            }
        }
    }

    async fn remote(&self) -> std::result::Result<Option<Arc<CalDav>>, String> {
        let mut cached = self.remote.lock().await;
        if let Some(r) = cached.as_ref() {
            return Ok(Some(r.clone()));
        }
        let Some(account) = self.config().account else {
            return Ok(None);
        };
        let password = config::password(&account)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "no app password in the keyring; run `asst login`".to_string())?;
        let dav = CalDav::new(
            &Account {
                dav_url: account.dav_url.clone(),
                username: account.username.clone(),
                password,
            },
            &account.home,
        )
        .map_err(|e| e.to_string())?;
        let dav = Arc::new(dav);
        *cached = Some(dav.clone());
        Ok(Some(dav))
    }

    async fn sync_once(&self) -> std::result::Result<Report, String> {
        let remote = match self.remote().await {
            Ok(Some(r)) => r,
            Ok(None) => {
                self.set_status(
                    SyncState::NoAccount,
                    Some("not signed in; run `asst login`".into()),
                    false,
                );
                return Err("not signed in; run `asst login`".into());
            }
            Err(e) => {
                self.set_status(SyncState::Error, Some(e.clone()), false);
                return Err(e);
            }
        };
        self.set_status(SyncState::Syncing, None, false);
        let log_end = self.store().log_end();
        let outcome = sync::sync(&self.store, &*remote).await;
        // A sync that failed may have come this far.
        if let Ok(end) = log_end {
            self.tell_replaced(end);
        }
        match outcome {
            Ok(report) => {
                if report.changed() {
                    self.emit(Event::Changed);
                    self.wake_reminder_loops();
                }
                // What was pushed changed here, and woke a pass then.
                if report.fetched + report.removed > 0 || report.lists_changed {
                    self.wake_github.notify_one();
                }
                let problems = (!report.problems.is_empty()).then(|| report.problems.join("; "));
                for p in &report.problems {
                    log::warn!("{p}");
                }
                self.set_status(SyncState::Idle, problems, true);
                Ok(report)
            }
            Err(SyncError::Remote(RemoteError::Network(m))) => {
                log::info!("offline: {m}");
                self.set_status(SyncState::Offline, Some(m.clone()), false);
                Err(format!("offline: {m}"))
            }
            Err(SyncError::Remote(RemoteError::Unauthorized)) => {
                let m = "the server rejected the app password; run `asst login`".to_string();
                *self.remote.lock().await = None;
                self.set_status(SyncState::Error, Some(m.clone()), false);
                Err(m)
            }
            Err(e) => {
                log::warn!("sync failed: {e}");
                self.set_status(SyncState::Error, Some(e.to_string()), false);
                Err(e.to_string())
            }
        }
    }

    /// A last push before exiting, so an edit made just now isn't stranded.
    pub async fn flush(&self) {
        if self.store().pending().map(|p| p.is_empty()).unwrap_or(true) {
            return;
        }
        if let Ok(Some(remote)) = self.remote().await {
            let mut report = Report::default();
            let push = sync::push(&self.store, &*remote, &mut report);
            let _ = tokio::time::timeout(Duration::from_secs(5), push).await;
        }
    }

    // -- reads ------------------------------------------------------------------

    /// Whether quick add files to this list when none is named.
    pub fn is_inbox(&self, href: &str) -> bool {
        let inbox = self.store().inbox();
        inbox.is_ok_and(|i| i.as_deref() == Some(href))
    }

    pub fn lists(&self) -> Result<Vec<ListView>> {
        let store = self.store();
        let inbox = store.inbox()?;
        let counts = store.counts()?;
        Ok(store
            .lists()?
            .into_iter()
            .map(|l| {
                let (open, done) = counts.get(&l.href).copied().unwrap_or_default();
                ListView {
                    open,
                    done,
                    inbox: inbox.as_deref() == Some(l.href.as_str()),
                    href: l.href,
                    name: l.name,
                    color: l.color,
                    writable: l.writable,
                }
            })
            .collect())
    }

    fn views(&self, store: &Store, rows: Vec<Row>) -> Result<Vec<TaskView>> {
        let ids = short_ids(&store.uids()?);
        let names: std::collections::HashMap<String, String> = store
            .lists()?
            .into_iter()
            .map(|l| (l.href, l.name))
            .collect();
        // Which list is tied to which repo, and which task is which issue.
        let repos: HashMap<String, String> = store
            .gh_links()?
            .into_iter()
            .map(|(repo, href)| (href, repo))
            .collect();
        let mut pairs: HashMap<String, HashMap<String, u32>> = HashMap::new();
        let gh_state = self.gh_state.lock().expect("not poisoned").clone();
        for repo in repos.values() {
            pairs.insert(
                repo.clone(),
                store
                    .gh_pairs(repo)?
                    .into_iter()
                    .map(|p| (p.uid, p.number))
                    .collect(),
            );
        }
        Ok(rows
            .into_iter()
            .map(|r| {
                let id = ids
                    .get(&r.task.uid)
                    .cloned()
                    .unwrap_or_else(|| r.task.uid.to_lowercase());
                let list_name = names.get(&r.list).cloned().unwrap_or_default();
                let issue = repos.get(&r.list).and_then(|repo| {
                    let number = pairs.get(repo)?.get(&r.task.uid).copied()?;
                    Some(asst_core::api::IssueLink {
                        number,
                        url: format!("https://github.com/{repo}/issues/{number}"),
                    })
                });
                let kept_off = repos.get(&r.list).filter(|repo| {
                    let seen = gh_state.get(*repo);
                    issue.is_none()
                        && r.task.is_open()
                        && seen.is_some_and(|s| s.public == Some(true))
                        && !github::publishable(false, r.task.source.as_deref())
                        && !seen.is_some_and(|s| s.publish.contains(&r.task.uid))
                });
                let kept_off = kept_off.cloned();
                let mut view = TaskView::new(r, id, list_name);
                view.set_issue(issue);
                view.kept_off = kept_off;
                view
            })
            .collect())
    }

    fn view(&self, store: &Store, row: Row) -> Result<TaskView> {
        Ok(self.views(store, vec![row])?.remove(0))
    }

    pub fn tasks(&self, query: &Query) -> Result<Vec<TaskView>> {
        let store = self.store();
        let rows = store.query(query, self.now_local().date_naive())?;
        self.views(&store, rows)
    }

    /// Tracked (and later planned) spans overlapping [start, end).
    pub fn events(&self, day: chrono::NaiveDate) -> Result<Vec<asst_core::api::EventView>> {
        Ok(self.store().events_on(day)?)
    }

    pub fn blocks(&self, start_ms: i64, end_ms: i64) -> Result<Vec<asst_core::store::Block>> {
        Ok(self.store().blocks_between(start_ms, end_ms)?)
    }

    /// Pull one local day of ActivityWatch time into `blocks`, from the
    /// aw-server config.toml names. With ActivityWatch off there, nothing
    /// is asked and the day's stored blocks stay as they are: 0 blocks.
    pub fn track_ingest(&self, date: &str) -> Result<asst_core::api::TrackIngested> {
        use asst_core::track;
        let Some(client) = track::AwClient::from_address(&self.config().activitywatch)? else {
            return Ok(asst_core::api::TrackIngested {
                date: date.to_string(),
                blocks: 0,
                focused_seconds: 0.0,
            });
        };
        let report = track::collect_day(&client, date)?;
        let (_, start, end) = track::day_window(date)?;
        let start = chrono::DateTime::parse_from_rfc3339(&start)
            .map_err(|e| Error::Invalid(e.to_string()))?
            .with_timezone(&chrono::Utc);
        let end = chrono::DateTime::parse_from_rfc3339(&end)
            .map_err(|e| Error::Invalid(e.to_string()))?
            .with_timezone(&chrono::Utc);
        let mut store = self.store();
        track::purge_legacy_import(&store)?;
        let blocks = track::ingest_spans(&mut store, start, end, &report.spans)?;
        Ok(asst_core::api::TrackIngested {
            date: report.date,
            blocks,
            focused_seconds: report.focused_seconds,
        })
    }

    pub fn get(&self, id: &str) -> Result<TaskView> {
        let store = self.store();
        let row = store.find(id)?;
        self.view(&store, row)
    }

    pub fn ics(&self, id: &str) -> Result<String> {
        let store = self.store();
        let row = store.find(id)?;
        store
            .ics(&row.href)?
            .ok_or_else(|| Error::Invalid(format!("{id} has no stored object")))
    }

    pub fn parse(&self, text: &str) -> Result<quickadd::Parsed> {
        self.parse_with(text, true)
    }

    fn parse_with(&self, text: &str, dates: bool) -> Result<quickadd::Parsed> {
        let names: Vec<String> = self.store().lists()?.into_iter().map(|l| l.name).collect();
        Ok(quickadd::parse_with(text, self.now_local(), &names, dates))
    }

    // -- writes -----------------------------------------------------------------

    fn when_from_text(&self, text: &str) -> Result<Option<When>> {
        let t = text.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("none") {
            return Ok(None);
        }
        quickadd::parse_when(t, self.now_local())
            .map(Some)
            .ok_or_else(|| Error::Invalid(format!("not a date: {t:?}")))
    }

    fn due_alarm(&self, due: &Option<When>) -> Option<Trigger> {
        self.config()
            .default_reminder()
            .on(due.as_ref(), self.zone())
    }

    pub fn add(&self, spec: &AddSpec) -> Result<Added> {
        let now = Utc::now();
        // Stamp a unique asst: source so a task created here can be told
        // apart from one that arrived over CalDAV (phone, Reminders). Tools
        // that pass --source keep their own kind.
        let source = spec
            .source
            .clone()
            .unwrap_or_else(asst_core::api::local_source);
        {
            let store = self.store();
            if let Some(row) = store.by_source(&source)? {
                return Ok(Added {
                    task: self.view(&store, row)?,
                    existed: true,
                });
            }
        }
        let parsed = if spec.parse {
            Some(self.parse_with(&spec.text, !spec.keep_dates)?)
        } else {
            None
        };
        let summary = parsed
            .as_ref()
            .map_or(spec.text.trim(), |p| p.summary.as_str())
            .to_string();
        if summary.is_empty() {
            return Err(Error::Invalid("a task needs a title".into()));
        }
        let due = match (&spec.due, &spec.due_text) {
            (Some(d), _) => Some(d.clone()),
            (None, Some(t)) => self.when_from_text(t)?,
            (None, None) => parsed.as_ref().and_then(|p| p.due.clone()),
        };
        let mut edits = vec![Edit::Summary(summary)];
        if let Some(d) = &due {
            edits.push(Edit::Due(Some(d.clone())));
        }
        if let Some(level) = spec.priority.or(parsed.as_ref().and_then(|p| p.priority)) {
            edits.push(Edit::Priority(priority_from_level(level)));
        }
        if let Some(d) = spec.description.as_ref().filter(|d| !d.trim().is_empty()) {
            edits.push(Edit::Description(Some(d.clone())));
        }
        let repeat = match &spec.repeat_text {
            Some(t) => rrule_from_text(t, self.now_local())?,
            None => None,
        };
        let rrule = spec
            .rrule
            .clone()
            .or(repeat)
            .or_else(|| parsed.as_ref().and_then(|p| p.rrule.clone()));
        let repeats = rrule.is_some();
        if let Some(r) = rrule {
            if due.is_none() {
                return Err(Error::Invalid("a repeating task needs a due date".into()));
            }
            edits.push(Edit::Rrule(Some(r)));
        }
        let reminder = match (&spec.alarms, &parsed) {
            (Some(_), _) => None,
            (None, Some(p)) => Some(p.reminder(
                due.as_ref(),
                repeats,
                self.config().default_reminder(),
                now.with_timezone(&self.zone()),
            )),
            (None, None) => Some(Reminder::Default(self.due_alarm(&due), None)),
        };
        let alarms = match &spec.alarms {
            Some(a) => a.clone(),
            None => reminder
                .iter()
                .filter_map(|r| r.trigger().cloned())
                .collect(),
        };
        if !alarms.is_empty() {
            edits.push(Edit::Alarms(alarms));
        }
        if matches!(reminder, Some(Reminder::FromNext(_))) {
            edits.push(Edit::AcknowledgePast(now));
        }
        edits.push(Edit::Source(Some(source.clone())));
        let mut store = self.store();
        let list = match spec
            .list
            .clone()
            .or_else(|| parsed.as_ref().and_then(|p| p.list.clone()))
        {
            Some(l) => store.find_list(&l)?.href,
            None => store
                .inbox()?
                .ok_or_else(|| Error::Invalid("there are no lists yet; sync first".into()))?,
        };
        let row = store.create(&list, &edits, now)?;
        let view = self.view(&store, row)?;
        drop(store);
        self.changed_locally();
        Ok(Added {
            task: view,
            existed: false,
        })
    }

    pub fn edit(&self, id: &str, change: &Change) -> Result<TaskView> {
        let now = Utc::now();
        let repeat = match (&change.rrule, &change.repeat_text) {
            (Some(r), _) => Some(r.clone()),
            (None, Some(t)) => Some(rrule_from_text(t, self.now_local())?),
            (None, None) => None,
        };
        let mut store = self.store();
        let row = store.find(id)?;
        let mut edits = Vec::new();
        if let Some(s) = &change.summary {
            if s.trim().is_empty() {
                return Err(Error::Invalid("a task needs a title".into()));
            }
            edits.push(Edit::Summary(s.trim().to_string()));
        }
        if let Some(d) = &change.description {
            edits.push(Edit::Description(d.clone()));
        }
        let due = match (&change.due, &change.due_text) {
            (Some(d), _) => Some(d.clone()),
            (None, Some(t)) => Some(self.when_from_text(t)?),
            (None, None) => None,
        };
        if let Some(d) = &due {
            edits.push(Edit::Due(d.clone()));
            // The default reminder is for a task that is getting a time. One
            // that had a time and has no alarm has none by choice (cleared
            // here, or on the phone), and a new time does not bring it back.
            let had_time = row.task.due.as_ref().is_some_and(When::has_time);
            if change.alarms.is_none()
                && row.task.alarms.is_empty()
                && !had_time
                && let Some(a) = self.due_alarm(d)
            {
                edits.push(Edit::Alarms(vec![a]));
            }
        }
        if let Some(level) = change.priority {
            edits.push(Edit::Priority(priority_from_level(level)));
        }
        if let Some(r) = &repeat {
            let due_after = match &due {
                Some(d) => d.clone(),
                None => row.task.due.clone(),
            };
            if r.is_some() && due_after.is_none() {
                return Err(Error::Invalid("a repeating task needs a due date".into()));
            }
            edits.push(Edit::Rrule(r.clone()));
        }
        if let Some(a) = &change.alarms {
            edits.push(Edit::Alarms(a.clone()));
        }
        if let Some(a) = &change.location_alarms {
            edits.push(Edit::LocationAlarms(a.clone()));
        }
        if let Some(s) = &change.source {
            edits.push(Edit::Source(s.clone()));
        }
        if let Some(o) = change.sort_order {
            edits.push(Edit::SortOrder(o));
        }
        let mut row = if edits.is_empty() {
            row
        } else {
            store.edit(&row.href, &edits, now)?
        };
        if let Some(list) = &change.list {
            row = store.move_to(&row.href, list)?;
        }
        let view = self.view(&store, row)?;
        drop(store);
        self.changed_locally();
        Ok(view)
    }

    pub fn complete(&self, id: &str) -> Result<TaskView> {
        let mut store = self.store();
        let row = store.find(id)?;
        let row = store.complete(&row.href, Utc::now())?;
        store.unsnooze(&row.href)?;
        let view = self.view(&store, row)?;
        drop(store);
        self.changed_locally();
        Ok(view)
    }

    pub fn reopen(&self, id: &str) -> Result<TaskView> {
        let mut store = self.store();
        let row = store.find(id)?;
        let row = store.edit(&row.href, &[Edit::Reopen], Utc::now())?;
        let view = self.view(&store, row)?;
        drop(store);
        self.changed_locally();
        Ok(view)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let mut store = self.store();
        let row = store.find(id)?;
        store.delete(&row.href)?;
        drop(store);
        self.changed_locally();
        Ok(())
    }

    /// Every completed task in a list (an href or a name as `find_list`
    /// takes it), or in all of them. Returns how many went.
    pub fn delete_completed(&self, list: Option<&str>) -> Result<usize> {
        let mut store = self.store();
        let href = match list {
            Some(key) => {
                let l = store.find_list(key)?;
                if !l.writable {
                    return Err(StoreError::ReadOnly(l.name).into());
                }
                Some(l.href)
            }
            None => None,
        };
        let n = store.delete_completed(href.as_deref())?;
        drop(store);
        if n > 0 {
            self.changed_locally();
        }
        Ok(n)
    }

    pub fn duplicate(&self, id: &str) -> Result<TaskView> {
        let now = Utc::now();
        let mut store = self.store();
        let original = store.find(id)?;
        let mut copy = store.duplicate(&original.href, now)?;
        if let Some(stamp) = copy_source(original.task.source.as_deref()) {
            copy = store.edit(&copy.href, &[Edit::Source(Some(stamp))], now)?;
        }
        let view = self.view(&store, copy)?;
        drop(store);
        self.changed_locally();
        Ok(view)
    }

    pub fn snooze(&self, href: &str, minutes: u64) -> Result<()> {
        self.snooze_until(href, Utc::now() + chrono::Duration::minutes(minutes as i64))
    }

    /// Ring an open task's reminder again at `until`: in the future, and no
    /// more than a year off (a typo like 2062 should not hide a task).
    pub fn snooze_until(&self, id: &str, until: DateTime<Utc>) -> Result<()> {
        let now = Utc::now();
        if until <= now {
            return Err(Error::Invalid("that time has passed".into()));
        }
        if until > now + chrono::Duration::days(366) {
            return Err(Error::Invalid("a reminder waits a year at most".into()));
        }
        let store = self.store();
        let row = store.find(id)?;
        if !row.task.is_open() {
            return Err(Error::Invalid("a completed task has no reminder".into()));
        }
        store.snooze(&row.href, until)?;
        drop(store);
        self.wake_reminder_loops();
        Ok(())
    }

    // -- linked GitHub repos ---------------------------------------------------

    /// The links between repos and lists, as `asst link` shows them at
    /// `now`, which decides how long a held link has been held.
    pub fn links(&self, now: DateTime<Utc>) -> Result<Vec<LinkView>> {
        let store = self.store();
        let counts = store.counts()?;
        store
            .gh_link_rows()?
            .into_iter()
            .map(|row| {
                let name = store
                    .find_list(&row.list)
                    .map(|l| l.name)
                    .unwrap_or_else(|_| row.list.clone());
                let seen = self
                    .gh_state
                    .lock()
                    .expect("not poisoned")
                    .get(&row.repo)
                    .cloned()
                    .unwrap_or_default();
                let open = counts.get(&row.list).map_or(0, |(open, _)| *open);
                let found = link_condition(&row, &name, seen.hold.as_ref(), open, self.zone(), now);
                let waiting = pending_rename(&row);
                Ok(LinkView {
                    repo_id: row.repo_id,
                    state: found.as_ref().map(|c| c.state),
                    since: found.as_ref().and_then(|c| c.since),
                    note: found.map(|c| c.note),
                    pending_rename: waiting,
                    repo: row.repo,
                    list: row.list,
                    name,
                    synced: seen.synced,
                    error: seen.error,
                })
            })
            .collect()
    }

    /// What asstd changed or decided about its links by itself, newest
    /// first: one repo's rows (named in any case) or, with `""`, every
    /// repo's and what syncs with the server replaced.
    pub fn link_log(&self, repo: &str, limit: u32) -> Result<Vec<LogRow>> {
        let repo = repo.trim();
        let rows = self.store().gh_log_recent(None, GH_LOG_ALL)?;
        Ok(rows
            .into_iter()
            .filter(|r| repo.is_empty() || r.repo.eq_ignore_ascii_case(repo))
            .take(limit as usize)
            .collect())
    }

    /// Give a task back the notes or the title that a row of the log keeps
    /// (`Replaced`). What it has now goes to the log first, so this is undone
    /// the same way; the next pass gives an issue what the task then says.
    pub fn restore_notes(&self, id: i64) -> Result<RestoredNotes> {
        let mut store = self.store();
        let rows = store.gh_log_recent(None, GH_LOG_ALL)?;
        let found = rows
            .iter()
            .find(|r| r.id == id)
            .and_then(|r| Some((r, Replaced::of(r)?)));
        let Some((logged, old)) = found else {
            return Err(Error::Invalid(format!(
                "the log has no replaced notes or title in row {id}"
            )));
        };
        let row = match store.find(&old.uid) {
            Ok(row) if row.task.uid == old.uid => row,
            Ok(_) | Err(StoreError::NotFound(_) | StoreError::Ambiguous(..)) => {
                return Err(Error::Invalid(format!(
                    "the task that text was in is gone; `asst log --text {id}` prints it"
                )));
            }
            Err(e) => return Err(e.into()),
        };
        let now = match old.field {
            TextField::Title => row.task.summary.clone(),
            TextField::Notes => row.task.description.clone().unwrap_or_default(),
        };
        if now == old.text {
            return Ok(RestoredNotes {
                task: self.view(&store, row)?,
                field: old.field,
                changed: false,
                kept: None,
                was: now,
            });
        }
        let list = store.find_list(&row.list)?;
        if !list.writable {
            return Err(StoreError::ReadOnly(list.name).into());
        }
        let title = &row.task.summary;
        let kept = match ReplacedNotes::of(logged) {
            _ if now.trim().is_empty() => None,
            Some(notes) => {
                let text = format!("replaced the notes of {title:?} with those kept in row {id}");
                let lost = ReplacedNotes {
                    notes: now.clone(),
                    ..notes
                };
                let repo = &logged.repo;
                Some(crate::github::keep_notes(
                    &store, repo, &row.list, &lost, &text, "cli",
                )?)
            }
            None => {
                let text = format!("replaced the title {title:?} with the one kept in row {id}");
                let lost = Replaced {
                    text: now.clone(),
                    ..old.clone()
                };
                Some(store.log_replaced(&row.list, &lost, &text, "cli")?)
            }
        };
        let row = store.edit(&row.href, &[old.edit()], Utc::now())?;
        let task = self.view(&store, row)?;
        drop(store);
        self.changed_locally();
        Ok(RestoredNotes {
            task,
            field: old.field,
            changed: true,
            kept,
            was: now,
        })
    }

    /// A GitHub pass over `repo` ended: it worked, or this is why not. The
    /// window is told when that changes, since it marks the list.
    pub fn gh_pass_done(&self, repo: &str, outcome: std::result::Result<(), String>) {
        let error = outcome.err();
        let was = {
            let mut state = self.gh_state.lock().expect("not poisoned");
            let entry = state.entry(repo.to_string()).or_default();
            if error.is_none() {
                entry.synced = Some(Utc::now());
                entry.hold = None;
            }
            std::mem::replace(&mut entry.error, error.clone())
        };
        if was != error {
            self.emit(Event::Changed);
        }
    }

    /// The repo is not the one that was linked, or cannot be told to be:
    /// its issues are not read until a look settles it. The time it began
    /// is kept while the same state goes on.
    pub fn gh_hold(&self, repo: &str, state: LinkState, note: String, now: DateTime<Utc>) {
        let mut all = self.gh_state.lock().expect("not poisoned");
        let entry = all.entry(repo.to_string()).or_default();
        let since = match &entry.hold {
            Some(h) if h.state == state => h.since,
            _ => now,
        };
        entry.hold = Some(Hold { state, note, since });
    }

    /// What the repo's record said about who can read it. The window is
    /// told when that changes, since it decides which tasks are kept off.
    pub fn gh_visibility(&self, repo: &str, private: bool) {
        let was = {
            let mut all = self.gh_state.lock().expect("not poisoned");
            let entry = all.entry(repo.to_string()).or_default();
            entry.public.replace(!private)
        };
        if was != Some(!private) {
            self.emit(Event::Changed);
        }
    }

    /// The tasks of `repo`'s list the user asked to publish anyway.
    pub fn gh_publish_anyway(&self, repo: &str) -> HashSet<String> {
        let all = self.gh_state.lock().expect("not poisoned");
        all.get(repo).map(|s| s.publish.clone()).unwrap_or_default()
    }

    /// Open an issue for a task another app filed into a public repo's
    /// list, which is otherwise kept off it (`github::publishable`). The
    /// next pass opens it and pairs the two, and the pair keeps it synced.
    /// Asking is kept in memory until then: a restart before that pass
    /// forgets it.
    pub fn publish(&self, id: &str) -> Result<TaskView> {
        let store = self.store();
        let row = store.find(id)?;
        let Some((repo, _)) = store.gh_links()?.into_iter().find(|(_, l)| *l == row.list) else {
            let name = store
                .find_list(&row.list)
                .map_or(row.list.clone(), |l| l.name);
            return Err(Error::Invalid(format!(
                "{name} is not linked to a GitHub repo"
            )));
        };
        if !row.task.is_open() {
            return Err(Error::Invalid("a completed task opens no issue".into()));
        }
        {
            let mut all = self.gh_state.lock().expect("not poisoned");
            let entry = all.entry(repo).or_default();
            entry.publish.insert(row.task.uid.clone());
        }
        let view = self.view(&store, row)?;
        drop(store);
        self.emit(Event::Changed);
        self.wake_github.notify_one();
        Ok(view)
    }

    /// A look at the repo confirmed it is the one that was linked.
    pub fn gh_release(&self, repo: &str) {
        let mut all = self.gh_state.lock().expect("not poisoned");
        if let Some(entry) = all.get_mut(repo) {
            entry.hold = None;
        }
    }

    /// Tie a list to a GitHub repo (`owner/repo`): its issues are synced
    /// both ways. `list` is taken as `find_list` does (an href, a name, an
    /// unambiguous prefix); one repo per list.
    pub fn link(&self, list: &str, repo: &str) -> Result<LinkView> {
        if !github::valid_repo(repo) {
            return Err(Error::Invalid(format!("{repo:?} is not owner/repo")));
        }
        let store = self.store();
        let l = store.find_list(list)?;
        if !l.writable {
            return Err(StoreError::ReadOnly(l.name).into());
        }
        let links = store.gh_links()?;
        if let Some((other, _)) = links.iter().find(|(r, href)| *href == l.href && r != repo) {
            return Err(Error::Invalid(format!(
                "{} is linked to {other}; unlink {other} first",
                l.name
            )));
        }
        // The store would move the link and drop its pairs, which name the
        // other list's tasks. Moving is the owner's call: unlink first.
        if let Some((other, href)) = links
            .iter()
            .find(|(r, href)| r.eq_ignore_ascii_case(repo) && *href != l.href)
        {
            let name = store
                .find_list(href)
                .map_or_else(|_| href.clone(), |o| o.name);
            return Err(Error::Invalid(format!(
                "{other} is already linked to {name}; unlink {other} first to link it to another list"
            )));
        }
        store.gh_link(repo, &l.href)?;
        // What is remembered of a repo, such as a request to publish a task,
        // was about the link it had, which may have ended with its list.
        if !links.iter().any(|(r, _)| r == repo) {
            self.gh_state.lock().expect("not poisoned").remove(repo);
        }
        drop(store);
        self.wake_github.notify_one();
        Ok(LinkView {
            repo: repo.to_string(),
            list: l.href,
            name: l.name,
            ..LinkView::default()
        })
    }

    /// Drop the tie; issues and tasks are left as they stand. Returns
    /// whether there was one.
    pub fn unlink(&self, repo: &str) -> Result<bool> {
        Ok(self.store().gh_unlink(repo)?)
    }

    // -- lists ------------------------------------------------------------------

    /// The server, for changes that can't wait for a sync round.
    async fn connected(&self) -> Result<Arc<CalDav>> {
        match self.remote().await {
            Ok(Some(remote)) => Ok(remote),
            Ok(None) => Err(Error::Invalid("not signed in; run `asst login`".into())),
            Err(e) => Err(Error::Invalid(e)),
        }
    }

    /// The server for a caller that sorts failures by what the server said:
    /// not being signed in, or no way to the app password, is a failure to
    /// get through, and says nothing about the request.
    pub async fn server(&self) -> std::result::Result<Arc<CalDav>, RemoteError> {
        match self.remote().await {
            Ok(Some(remote)) => Ok(remote),
            Ok(None) => Err(RemoteError::Unauthorized),
            Err(e) => Err(RemoteError::Protocol(e)),
        }
    }

    /// After a change to lists on the server: take its listing, tell clients.
    async fn lists_changed(&self, remote: &CalDav) -> Result<()> {
        let known = self.store().list_hrefs()?;
        let lists = remote.lists().await.map_err(remote_error)?;
        self.adopt_lists(&known, &lists)
    }

    /// The server's listing of lists, as just read, is the cache's: tell
    /// clients, and sync soon. `known` are the lists the cache had before the
    /// listing was asked for (`Store::drop_lists`).
    pub fn adopt_lists(&self, known: &HashSet<String>, lists: &[RemoteList]) -> Result<()> {
        {
            let mut store = self.store();
            store.take_lists(lists)?;
            store.drop_lists(lists, known, false, Utc::now())?;
        }
        self.emit(Event::Changed);
        self.wake_reminder_loops();
        self.refresh_pending();
        self.request_sync();
        Ok(())
    }

    fn list_view(&self, href: &str) -> Result<ListView> {
        self.lists()?
            .into_iter()
            .find(|l| l.href == href)
            .ok_or_else(|| Error::Invalid(format!("the server did not list {href} afterwards")))
    }

    pub async fn create_list(&self, spec: &ListSpec) -> Result<ListView> {
        let name = spec.name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("a list needs a name".into()));
        }
        let color = spec.color.as_deref().map(color_arg).transpose()?;
        let remote = self.connected().await?;
        let href = remote
            .create_list(&caldav::list_slug(name), name, color.as_deref())
            .await
            .map_err(remote_error)?;
        self.lists_changed(&remote).await?;
        self.list_view(&href)
    }

    /// `key` is an href, or a name as `find_list` takes it.
    pub async fn update_list(&self, key: &str, change: &ListChange) -> Result<ListView> {
        let list = self.store().find_list(key)?;
        if !list.writable {
            return Err(StoreError::ReadOnly(list.name).into());
        }
        let name = match change.name.as_deref().map(str::trim) {
            Some("") => return Err(Error::Invalid("a list needs a name".into())),
            other => other.filter(|n| *n != list.name),
        };
        let color = match change.color.as_deref().map(color_arg).transpose()? {
            Some(c)
                if list
                    .color
                    .as_deref()
                    .is_some_and(|old| old.eq_ignore_ascii_case(&c)) =>
            {
                None
            }
            other => other,
        };
        if name.is_none() && color.is_none() {
            return self.list_view(&list.href);
        }
        let remote = self.connected().await?;
        remote
            .update_list(&list.href, name, color.as_deref())
            .await
            .map_err(remote_error)?;
        self.lists_changed(&remote).await?;
        self.list_view(&list.href)
    }

    /// Delete a list and its tasks. The server keeps it in its trash bin.
    /// `key` is an href or an exact name: never a prefix, for a delete.
    pub async fn delete_list(&self, key: &str) -> Result<()> {
        let mut matches: Vec<_> = self
            .store()
            .lists()?
            .into_iter()
            .filter(|l| l.href == key || l.name.eq_ignore_ascii_case(key.trim()))
            .collect();
        let list = match matches.len() {
            0 => return Err(StoreError::NoList(key.to_string()).into()),
            1 => matches.remove(0),
            n => {
                return Err(Error::Invalid(format!(
                    "{n} lists are named {key:?}; name one by its href"
                )));
            }
        };
        if !list.writable {
            return Err(StoreError::ReadOnly(list.name).into());
        }
        let remote = self.connected().await?;
        match remote.delete_list(&list.href, false).await {
            Ok(()) | Err(RemoteError::NotFound) => {}
            Err(e) => return Err(remote_error(e)),
        }
        self.store().remove_list(&list.href)?;
        self.wake_github.notify_one();
        if let Err(e) = self.lists_changed(&remote).await {
            // It is gone on the server; the next sync brings the rest.
            log::warn!("reading lists after deleting {}: {e}", list.name);
            self.emit(Event::Changed);
            self.wake_reminder_loops();
            self.refresh_pending();
        }
        Ok(())
    }

    // -- settings ---------------------------------------------------------------

    pub fn settings(&self) -> Settings {
        settings_of(&self.config())
    }

    pub fn set_settings(&self, change: &SettingsChange) -> Result<Settings> {
        // Resolve the list before taking the config lock: the config is read
        // while the store is locked, so the other order could deadlock.
        let inbox = match &change.inbox {
            None => None,
            Some(key) => match key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                None => Some(None),
                Some(key) => {
                    let list = self.store().find_list(key)?;
                    if !list.writable {
                        return Err(StoreError::ReadOnly(list.name).into());
                    }
                    Some(Some(list.name))
                }
            },
        };
        let before = self.config();
        let cfg = self.update_config(|cfg| apply_settings(cfg, change, inbox))?;
        self.store().set_inbox(cfg.inbox.clone());
        if cfg.interval != before.interval {
            self.settings_changed.notify_one();
        }
        Ok(settings_of(&cfg))
    }

    /// Change the config and save it, under the lock so concurrent changes
    /// don't undo each other. `f` must not lock the store.
    fn update_config(&self, f: impl FnOnce(&mut Config) -> Result<()>) -> Result<Config> {
        let mut current = self.config.write().unwrap_or_else(|p| p.into_inner());
        let mut cfg = current.clone();
        f(&mut cfg)?;
        cfg.save()?;
        *current = cfg.clone();
        Ok(cfg)
    }

    // -- account ----------------------------------------------------------------

    /// Take a signed-in account: remember it, forget the old one's data.
    pub async fn adopt_account(&self, account: AccountConfig, password: &str) -> Result<()> {
        config::store_password(&account, password).await?;
        let mut switched = false;
        self.update_config(|cfg| {
            switched = cfg
                .account
                .as_ref()
                .is_some_and(|a| a.dav_url != account.dav_url || a.username != account.username);
            cfg.account = Some(account);
            Ok(())
        })?;
        *self.remote.lock().await = None;
        if switched {
            self.reset_store()?;
        }
        self.set_status(SyncState::Idle, None, false);
        self.request_sync();
        Ok(())
    }

    fn reset_store(&self) -> Result<()> {
        self.store().forget_lists()?;
        self.wake_github.notify_one();
        self.wake_reminder_loops();
        self.emit(Event::Changed);
        Ok(())
    }

    pub async fn logout(&self) -> Result<()> {
        if let Some(account) = self.config().account
            && let Err(e) = config::forget_password(&account).await
        {
            log::warn!("removing the app password from the keyring: {e}");
        }
        self.update_config(|cfg| {
            cfg.account = None;
            Ok(())
        })?;
        *self.remote.lock().await = None;
        self.reset_store()?;
        self.set_status(SyncState::NoAccount, None, false);
        Ok(())
    }

    pub async fn login_with_password(
        &self,
        server: &str,
        username: &str,
        password: &str,
    ) -> Result<()> {
        let account = asst_core::login::account(server, username, password).await?;
        self.adopt_account(account, password).await
    }

    /// Start the browser login; the result arrives as a LoginDone event.
    pub async fn start_login(self: &Arc<Self>, server: &str) -> Result<String> {
        let flow = asst_core::login::start(server).await?;
        let url = flow.login_url.clone();
        let this = self.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20 * 60);
            let outcome = loop {
                if tokio::time::Instant::now() > deadline {
                    break Err("the login page was not approved within 20 minutes".to_string());
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                match asst_core::login::poll(&flow).await {
                    Ok(None) => continue,
                    Ok(Some(granted)) => {
                        break this
                            .login_with_password(
                                &granted.server,
                                &granted.login_name,
                                &granted.app_password,
                            )
                            .await
                            .map_err(|e| e.to_string());
                    }
                    Err(RemoteError::Network(e)) => log::info!("login poll: {e}"),
                    Err(e) => break Err(e.to_string()),
                }
            };
            match outcome {
                Ok(()) => this.emit(Event::LoginDone(true, String::new())),
                Err(e) => this.emit(Event::LoginDone(false, e)),
            }
        });
        Ok(url)
    }
}

fn color_arg(color: &str) -> Result<String> {
    caldav::parse_color(color)
        .ok_or_else(|| Error::Invalid(format!("not a color: {color:?} (use #rrggbb)")))
}

fn settings_of(cfg: &Config) -> Settings {
    Settings {
        inbox: cfg.inbox.clone(),
        interval: cfg.interval,
        snooze: cfg.snooze.clone(),
        alarm_at_due: cfg.alarm_at_due,
        alarm_before: cfg.alarm_before,
        follow_rename: cfg.follow_rename,
    }
}

/// A settings change, checked as a whole before any of it applies. `inbox`
/// is the change's list, already resolved to its name.
fn apply_settings(
    cfg: &mut Config,
    change: &SettingsChange,
    inbox: Option<Option<String>>,
) -> Result<()> {
    if change.interval.is_some_and(|i| i < 15) {
        return Err(Error::Invalid(
            "the sync interval must be at least 15 seconds".into(),
        ));
    }
    let snooze = change.snooze.as_ref().map(|lengths| {
        let mut v = lengths.clone();
        v.sort_unstable();
        v.dedup();
        v
    });
    if let Some(s) = &snooze {
        if s.is_empty() || s.len() > config::MAX_SNOOZE {
            return Err(Error::Invalid(format!(
                "a reminder has 1 to {} Snooze buttons",
                config::MAX_SNOOZE
            )));
        }
        if s.iter().any(|m| !(1..=24 * 60).contains(m)) {
            return Err(Error::Invalid(
                "snooze lengths are 1 minute to a day".into(),
            ));
        }
    }
    if change.alarm_before.is_some_and(|m| m > 7 * 24 * 60) {
        return Err(Error::Invalid(
            "the default reminder rings at most a week early".into(),
        ));
    }
    if let Some(inbox) = inbox {
        cfg.inbox = inbox;
    }
    if let Some(i) = change.interval {
        cfg.interval = i;
    }
    if let Some(s) = snooze {
        cfg.snooze = s;
    }
    if let Some(a) = change.alarm_at_due {
        cfg.alarm_at_due = a;
    }
    if let Some(m) = change.alarm_before {
        cfg.alarm_before = m;
    }
    if let Some(f) = change.follow_rename {
        cfg.follow_rename = f;
    }
    Ok(())
}

/// `every mon`, `daily`, `2 weeks`, an RRULE, or `none`.
fn rrule_from_text(text: &str, now: DateTime<Tz>) -> Result<Option<String>> {
    let t = text.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("never") {
        return Ok(None);
    }
    if t.to_ascii_uppercase().starts_with("FREQ=") {
        asst_core::recur::validate(t).map_err(|e| Error::Invalid(format!("bad RRULE: {e}")))?;
        return Ok(Some(t.to_string()));
    }
    let lower = t.to_lowercase();
    // The parser wants a title before the words it reads.
    let before = if lower.starts_with("every ")
        || ["daily", "weekly", "monthly", "yearly"].contains(&lower.as_str())
    {
        "x "
    } else {
        "x every "
    };
    let words = format!("{before}{lower}");
    let parsed = quickadd::parse(&words, now, &[]);
    let repeat = parsed.spans.iter().find(|(_, k)| *k == Kind::Repeat);
    let (Some(rule), Some((span, _))) = (parsed.rrule, repeat) else {
        return Err(Error::Invalid(format!(
            "not a repeat: {t:?} (try `every monday` or `every 2 weeks`)"
        )));
    };
    let skipped = words.get(before.len()..span.start).unwrap_or_default();
    let left = [skipped.trim(), words[span.end..].trim()].join(" ");
    let left = left.trim();
    if !left.is_empty() {
        let hint = if left.starts_with("until ") {
            " (an end date needs an RRULE, like `FREQ=DAILY;UNTIL=20261231`)"
        } else {
            ""
        };
        return Err(Error::Invalid(format!(
            "did not understand {left:?} in the repeat {t:?}{hint}"
        )));
    }
    if parsed.due.is_some_and(|due| due.has_time()) {
        return Err(Error::Invalid(format!(
            "a repeat takes no time: {t:?} (the time is the due date's, `--due`)"
        )));
    }
    Ok(Some(rule))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_setting_changes_nothing() {
        let mut cfg = Config::default();
        let change = SettingsChange {
            interval: Some(10),
            snooze: Some(vec![5]),
            ..SettingsChange::default()
        };
        assert!(apply_settings(&mut cfg, &change, Some(Some("Work".into()))).is_err());
        assert_eq!(cfg, Config::default());
        for bad in [vec![0], vec![], vec![5, 10, 15, 20]] {
            let change = SettingsChange {
                snooze: Some(bad),
                ..SettingsChange::default()
            };
            assert!(apply_settings(&mut cfg, &change, None).is_err());
        }

        let change = SettingsChange {
            inbox: Some(Some("work".into())),
            interval: Some(300),
            snooze: Some(vec![60, 5, 5]),
            alarm_at_due: Some(false),
            alarm_before: Some(30),
            follow_rename: Some(github::FollowRename::Off),
        };
        apply_settings(&mut cfg, &change, Some(Some("Work".into()))).unwrap();
        assert_eq!(
            settings_of(&cfg),
            Settings {
                inbox: Some("Work".into()),
                interval: 300,
                snooze: vec![5, 60],
                alarm_at_due: false,
                alarm_before: 30,
                follow_rename: github::FollowRename::Off,
            }
        );
        apply_settings(&mut cfg, &SettingsChange::default(), Some(None)).unwrap();
        assert_eq!(cfg.inbox, None);
        assert_eq!(cfg.interval, 300, "absent fields stay");
        assert_eq!(cfg.follow_rename, github::FollowRename::Off);
    }

    #[test]
    fn a_repeat_says_which_words_it_did_not_take() {
        use chrono::TimeZone;
        let zone: Tz = "America/New_York".parse().unwrap();
        let now = zone.with_ymd_and_hms(2026, 9, 14, 10, 0, 0).unwrap();
        let rule = |text: &str| rrule_from_text(text, now);
        for (text, wanted) in [
            ("every day", "FREQ=DAILY"),
            ("Daily", "FREQ=DAILY"),
            ("2 weeks", "FREQ=WEEKLY;INTERVAL=2"),
            ("every mon, thu", "FREQ=WEEKLY;BYDAY=MO,TH"),
            ("every 15th", "FREQ=MONTHLY;BYMONTHDAY=15"),
            ("FREQ=DAILY;UNTIL=20260920", "FREQ=DAILY;UNTIL=20260920"),
        ] {
            assert_eq!(rule(text).unwrap().as_deref(), Some(wanted), "{text}");
        }
        assert_eq!(rule("none").unwrap(), None);
        for (text, left) in [
            ("every day until sep 20", "\"until sep 20\""),
            ("day until sep 20", "\"until sep 20\""),
            ("daily for 2 weeks", "\"for 2 weeks\""),
            ("every mon !30m p1", "\"!30m p1\""),
            ("water every day", "\"water\""),
        ] {
            let e = rule(text).expect_err(text).to_string();
            assert!(e.contains(left), "{text}: {e}");
            assert_eq!(e.contains("UNTIL"), left.contains("until"), "{text}: {e}");
        }
        for text in ["every mon 9am", "every day at 8am", "every 2 weeks 17:30"] {
            let e = rule(text).expect_err(text).to_string();
            assert!(e.contains("a repeat takes no time"), "{text}: {e}");
        }
        assert!(rule("sometimes").is_err());
    }

    #[test]
    fn a_snooze_needs_an_open_task_and_a_time_ahead() {
        let zone: Tz = "America/New_York".parse().unwrap();
        let mut store = Store::in_memory(zone).unwrap();
        store
            .apply_lists(&[caldav::RemoteList {
                href: "/cal/work/".into(),
                name: "Work".into(),
                color: None,
                order: None,
                sync_token: Some("t1".into()),
                ctag: None,
                writable: true,
            }])
            .unwrap();
        let (daemon, _events) = Daemon::new(Config::default(), store, zone);
        let spec = |text: &str| AddSpec {
            text: text.into(),
            list: Some("work".into()),
            ..AddSpec::default()
        };
        let task = daemon.add(&spec("Call the bank")).unwrap().task;
        let in_hours = |h: i64| Utc::now() + chrono::Duration::hours(h);

        daemon.snooze_until(&task.href, in_hours(3)).unwrap();
        let snoozed = daemon.store().snoozed().unwrap();
        assert_eq!(snoozed.len(), 1);
        assert_eq!(snoozed[0].0, task.href);
        // The short id works as it does for every other call
        daemon.snooze_until(&task.id, in_hours(5)).unwrap();
        assert_eq!(daemon.store().snoozed().unwrap().len(), 1, "one per task");

        assert!(daemon.snooze_until(&task.href, in_hours(-1)).is_err());
        assert!(daemon.snooze_until(&task.href, in_hours(24 * 400)).is_err());
        assert!(
            daemon
                .snooze_until("/cal/work/nope.ics", in_hours(1))
                .is_err()
        );
        daemon.complete(&task.href).unwrap();
        assert!(daemon.snooze_until(&task.href, in_hours(1)).is_err());
        assert!(
            daemon.store().snoozed().unwrap().is_empty(),
            "completing forgets the snooze"
        );
    }

    #[test]
    fn a_new_time_brings_back_the_default_reminder_only_to_a_task_without_one() {
        let zone: Tz = "America/New_York".parse().unwrap();
        let mut store = Store::in_memory(zone).unwrap();
        store
            .apply_lists(&[caldav::RemoteList {
                href: "/cal/work/".into(),
                name: "Work".into(),
                color: None,
                order: None,
                sync_token: Some("t1".into()),
                ctag: None,
                writable: true,
            }])
            .unwrap();
        let (daemon, _events) = Daemon::new(Config::default(), store, zone);
        let add = |text: &str, due: &str| {
            let spec = AddSpec {
                text: text.into(),
                due_text: Some(due.into()),
                list: Some("work".into()),
                ..AddSpec::default()
            };
            daemon.add(&spec).unwrap().task
        };
        let due = |id: &str, text: &str| {
            let change = Change {
                due_text: Some(text.into()),
                ..Change::default()
            };
            daemon.edit(id, &change).unwrap()
        };

        // A reminder cleared on a timed task stays cleared when the time moves.
        let timed = add("Call the bank", "tomorrow 9am");
        assert_eq!(timed.task.alarms.len(), 1, "added with the default");
        let clear = Change {
            alarms: Some(vec![]),
            ..Change::default()
        };
        assert!(
            daemon
                .edit(&timed.id, &clear)
                .unwrap()
                .task
                .alarms
                .is_empty()
        );
        assert!(due(&timed.id, "tomorrow 10am").task.alarms.is_empty());
        assert!(due(&timed.id, "fri 3pm").task.alarms.is_empty());

        // A task given a time for the first time gets one, as when added.
        let dated = add("Pay rent", "tomorrow");
        assert!(
            dated.task.alarms.is_empty(),
            "a date has nothing to ring at"
        );
        assert_eq!(due(&dated.id, "tomorrow 9am").task.alarms.len(), 1);

        // And a time taken away and given again is a first time again.
        due(&timed.id, "none");
        assert_eq!(due(&timed.id, "tomorrow 9am").task.alarms.len(), 1);
    }

    #[test]
    fn a_list_links_to_one_repo() {
        let zone: Tz = "America/New_York".parse().unwrap();
        let mut store = Store::in_memory(zone).unwrap();
        let list = |href: &str, name: &str| caldav::RemoteList {
            href: href.into(),
            name: name.into(),
            color: None,
            order: None,
            sync_token: Some("t1".into()),
            ctag: None,
            writable: true,
        };
        store
            .apply_lists(&[list("/cal/work/", "Work"), list("/cal/home/", "Home")])
            .unwrap();
        let (daemon, _events) = Daemon::new(Config::default(), store, zone);

        for bad in ["asst", "jaehho/asst/x", "../x", "a b/c"] {
            assert!(daemon.link("work", bad).is_err(), "{bad}");
        }
        let l = daemon.link("work", "jaehho/asst").unwrap();
        assert_eq!((l.repo.as_str(), l.name.as_str()), ("jaehho/asst", "Work"));
        let pair = github::Pair {
            number: 7,
            uid: "uid-7".into(),
            title: "One".into(),
            open: true,
            body: None,
            priority: 0,
        };
        daemon.store().gh_pair("jaehho/asst", &pair).unwrap();
        // Again is nothing new; another repo for the same list is refused
        daemon.link("work", "jaehho/asst").unwrap();
        assert_eq!(
            daemon.link("work", "jaehho/other").unwrap_err().to_string(),
            "Work is linked to jaehho/asst; unlink jaehho/asst first"
        );
        // So is the same repo for another list, in any case: the store
        // would move the link and drop its pairs, so unlink comes first
        for typed in ["jaehho/asst", "Jaehho/ASST"] {
            let err = daemon.link("home", typed).unwrap_err().to_string();
            assert_eq!(
                err,
                "jaehho/asst is already linked to Work; unlink jaehho/asst first to link it \
                 to another list"
            );
        }
        let now = DateTime::from_timestamp(1_792_000_000, 0).unwrap();
        assert_eq!(
            daemon.links(now).unwrap().len(),
            1,
            "the refused call changed no link"
        );
        assert_eq!(
            daemon.store().gh_pairs("jaehho/asst").unwrap(),
            [pair],
            "and dropped no pair"
        );
        daemon.link("home", "jaehho/other").unwrap();
        let names: Vec<(String, String)> = daemon
            .links(now)
            .unwrap()
            .into_iter()
            .map(|l| (l.name, l.repo))
            .collect();
        assert_eq!(
            names,
            [
                ("Work".to_string(), "jaehho/asst".to_string()),
                ("Home".to_string(), "jaehho/other".to_string())
            ]
        );
        assert!(daemon.unlink("jaehho/asst").unwrap());
        assert!(!daemon.unlink("jaehho/asst").unwrap());
        assert_eq!(daemon.links(now).unwrap().len(), 1);
    }

    fn two_lists() -> Arc<Daemon> {
        let zone: Tz = "America/New_York".parse().unwrap();
        let mut store = Store::in_memory(zone).unwrap();
        let list = |href: &str, name: &str| caldav::RemoteList {
            href: href.into(),
            name: name.into(),
            color: None,
            order: None,
            sync_token: Some("t1".into()),
            ctag: None,
            writable: true,
        };
        store
            .apply_lists(&[
                list("/cal/lab/", "champalimaud"),
                list("/cal/home/", "Home"),
            ])
            .unwrap();
        Daemon::new(Config::default(), store, zone).0
    }

    #[test]
    fn a_change_wakes_both_reminder_loops() {
        use futures_util::FutureExt;
        let daemon = two_lists();
        let woken = |n: &Notify| n.notified().now_or_never().is_some();
        assert!(!woken(&daemon.wake_reminders) && !woken(&daemon.wake_places));
        daemon.adopt_lists(&HashSet::new(), &[]).unwrap();
        assert!(woken(&daemon.wake_reminders), "the time reminders");
        assert!(woken(&daemon.wake_places), "the place reminders");
    }

    /// #83.
    #[test]
    fn a_text_replaced_by_a_sync_is_told_and_can_be_put_back() {
        const HREF: &str = "/cal/home/a.ics";
        let zone: Tz = "America/New_York".parse().unwrap();
        let store = Store::in_memory(zone).unwrap();
        let (daemon, mut events) = Daemon::new(Config::default(), store, zone);
        let home = caldav::RemoteList {
            href: "/cal/home/".into(),
            name: "Home".into(),
            color: None,
            order: None,
            sync_token: None,
            ctag: None,
            writable: true,
        };
        daemon.store().apply_lists(&[home]).unwrap();
        let file = |title: &str, notes: &str| {
            format!(
                "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:a\r\nSUMMARY:{title}\r\n\
                 DESCRIPTION:{notes}\r\nEND:VTODO\r\nEND:VCALENDAR\r\n"
            )
        };
        let read = |etag: &str, data: &str| {
            let mut s = daemon.store();
            s.put_server("/cal/home/", HREF, etag, data, Utc::now())
                .unwrap();
        };
        read("1", &file("Old", "old"));
        let typed = [
            Edit::Summary("Here".into()),
            Edit::Description(Some("here".into())),
        ];
        daemon.store().edit(HREF, &typed, Utc::now()).unwrap();
        let end = daemon.store().log_end().unwrap();
        read("2", &file("Phone", "phone"));
        daemon.tell_replaced(end);
        let mut told = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let Event::TextReplaced(old) = event {
                assert_eq!(old.uid, "a");
                told.push(old);
            }
        }
        let texts: Vec<_> = told.iter().map(|r| (r.field, r.text.as_str())).collect();
        let want = [(TextField::Title, "Phone"), (TextField::Notes, "phone")];
        assert_eq!(texts, want);

        for (old, his) in told.iter().zip(["Here", "here"]) {
            let done = daemon.restore_notes(old.row).unwrap();
            assert_eq!((done.changed, done.field), (true, old.field));
            assert!(!daemon.restore_notes(old.row).unwrap().changed);
            let end = daemon.store().log_end().unwrap();
            assert_eq!(done.kept, Some(end));
            let kept = Replaced::of(&daemon.link_log("", 1).unwrap()[0]).unwrap();
            assert_eq!((kept.field, kept.text.as_str()), (old.field, his));
            assert_eq!(done.was, his);
        }
        let task = daemon.store().get(HREF).unwrap().unwrap().task;
        assert_eq!(task.summary, "Phone");
        assert_eq!(task.description.as_deref(), Some("phone"));
        // What he puts back himself is no news.
        daemon.tell_replaced(end);
        while let Ok(event) = events.try_recv() {
            if let Event::TextReplaced(old) = event {
                assert!(told.contains(&old));
            }
        }
    }

    #[test]
    fn a_rename_the_list_has_yet_to_follow_is_told_apart_from_the_links_state() {
        let daemon = two_lists();
        daemon.link("champalimaud", "jaehho/champalimaud").unwrap();
        let at = DateTime::from_timestamp(1_792_000_000, 0).unwrap();
        let waiting = |daemon: &Daemon| daemon.links(at).unwrap().remove(0).pending_rename;
        assert_eq!(waiting(&daemon), None);

        // Seen by the daemon: the link has moved, the list has not
        daemon
            .store()
            .gh_rename("jaehho/champalimaud", "jaehho/lab", Some(at), None)
            .unwrap();
        let link = daemon.links(at).unwrap().remove(0);
        assert_eq!(link.repo, "jaehho/lab");
        assert_eq!(link.state, Some(LinkState::Renamed));
        assert_eq!(
            link.pending_rename,
            Some(PendingRename {
                from: "jaehho/champalimaud".into(),
                since: at
            })
        );

        // Held for another reason, it is still a rename the list waits on
        daemon.gh_hold("jaehho/lab", LinkState::Conflict, "two links".into(), at);
        let link = daemon.links(at).unwrap().remove(0);
        assert_eq!(link.state, Some(LinkState::Conflict));
        assert!(link.pending_rename.is_some());

        daemon.store().gh_clear_follow("jaehho/lab").unwrap();
        assert_eq!(waiting(&daemon), None);
    }

    #[test]
    fn the_log_is_asked_for_by_repo_in_any_case_newest_first_and_no_more_than_it_keeps() {
        let daemon = two_lists();
        let at = DateTime::from_timestamp(1_792_000_000, 0).unwrap();
        let add = |n: usize, repo: &str| {
            daemon
                .store()
                .gh_log_add(&asst_core::store::NewLog {
                    at,
                    repo,
                    list: None,
                    kind: "repo-renamed",
                    text: &format!("row {n}"),
                    data: None,
                    by: "auto",
                })
                .unwrap();
        };
        for n in 0..6 {
            add(
                n,
                if n % 2 == 0 {
                    "jaehho/lab"
                } else {
                    "jaehho/asst"
                },
            );
        }
        let texts = |repo: &str, limit: u32| -> Vec<String> {
            daemon
                .link_log(repo, limit)
                .unwrap()
                .into_iter()
                .map(|r| r.text)
                .collect()
        };
        assert_eq!(texts("", 3), ["row 5", "row 4", "row 3"]);
        assert_eq!(texts("Jaehho/LAB", 10), ["row 4", "row 2", "row 0"]);
        assert_eq!(texts(" jaehho/lab ", 2), ["row 4", "row 2"]);
        assert!(texts("jaehho/nobody", 10).is_empty());
        assert!(texts("", 0).is_empty());

        // The log keeps 500 rows and no call gets more than that
        for n in 6..520 {
            add(n, "jaehho/lab");
        }
        let all = daemon.link_log("", u32::MAX).unwrap();
        assert_eq!(all.len(), 500);
        assert_eq!(all[0].text, "row 519");
        assert_eq!(all[499].text, "row 20");
    }

    fn link_row(archived: Option<i64>, follow: Option<(&str, i64)>) -> GhLinkRow {
        GhLinkRow {
            repo: "jaehho/lab".into(),
            list: "/cal/lab/".into(),
            repo_id: Some(1379104005),
            archived,
            follow_from: follow.map(|(from, _)| from.to_string()),
            follow_at: follow.map(|(_, at)| at),
        }
    }

    #[test]
    fn a_link_says_what_needs_a_look_the_most_pressing_first() {
        use chrono::TimeZone;
        let zone: Tz = "America/New_York".parse().unwrap();
        let at = |d: u32, h: u32| Utc.with_ymd_and_hms(2026, 10, d, h, 0, 0).unwrap();
        let now = at(20, 16);
        let found = |row: &GhLinkRow, hold: Option<&Hold>, open: usize| {
            link_condition(row, "lab", hold, open, zone, now)
        };

        // Looked at and live, or not looked at: nothing to say
        assert_eq!(found(&link_row(Some(0), None), None, 3), None);
        assert_eq!(found(&link_row(None, None), None, 3), None);

        // Archived: when it was first seen (in the user's day), and what
        // is left open here
        let archived = link_row(Some(at(19, 2).timestamp()), None);
        let c = found(&archived, None, 0).unwrap();
        assert_eq!(c.state, LinkState::Archived);
        assert_eq!(c.since, Some(at(19, 2)));
        assert_eq!(
            c.note,
            "archived on GitHub, first seen 2026-10-18; no open tasks here"
        );
        assert_eq!(
            found(&archived, None, 1).unwrap().note,
            "archived on GitHub, first seen 2026-10-18; 1 task is still open here \
             (a list archived in the window still syncs and rings)"
        );
        assert_eq!(
            found(&archived, None, 4).unwrap().note,
            "archived on GitHub, first seen 2026-10-18; 4 tasks are still open here \
             (a list archived in the window still syncs and rings)"
        );

        // A rename the list has not followed comes before an archive
        let renamed = link_row(
            Some(at(19, 2).timestamp()),
            Some(("jaehho/champalimaud", at(18, 15).timestamp())),
        );
        let c = found(&renamed, None, 0).unwrap();
        assert_eq!(c.state, LinkState::Renamed);
        assert_eq!(c.since, Some(at(18, 15)));
        assert_eq!(
            c.note,
            "renamed from jaehho/champalimaud on 2026-10-18; the list is still called \"lab\""
        );

        // A held pass comes before both
        let hold = |state, days: i64| Hold {
            state,
            note: "GitHub cannot find it".into(),
            since: now - chrono::Duration::days(days),
        };
        let held = hold(LinkState::Replaced, 0);
        let c = found(&renamed, Some(&held), 0).unwrap();
        assert_eq!(
            (c.state, c.note.as_str()),
            (LinkState::Replaced, "GitHub cannot find it")
        );
        assert_eq!(c.since, Some(now));

        // Not finding a repo says how to let go of it, after two weeks
        let new = hold(LinkState::Unreachable, 13);
        assert_eq!(
            found(&renamed, Some(&new), 0).unwrap().note,
            "GitHub cannot find it"
        );
        let old = hold(LinkState::Unreachable, 14);
        assert_eq!(
            found(&renamed, Some(&old), 0).unwrap().note,
            "GitHub cannot find it; asst unlink jaehho/lab if it is gone for good"
        );
        // ... and only for that state
        let replaced = hold(LinkState::Replaced, 30);
        assert_eq!(
            found(&renamed, Some(&replaced), 0).unwrap().note,
            "GitHub cannot find it"
        );
    }

    #[test]
    fn a_hold_keeps_its_start_while_it_goes_on_and_ends_with_a_confirmed_pass() {
        use chrono::TimeZone;
        let zone: Tz = "America/New_York".parse().unwrap();
        let store = Store::in_memory(zone).unwrap();
        let (daemon, _events) = Daemon::new(Config::default(), store, zone);
        let at = |m: u32| Utc.with_ymd_and_hms(2026, 10, 18, 12, m, 0).unwrap();
        let hold = |daemon: &Daemon| {
            daemon
                .gh_state
                .lock()
                .unwrap()
                .get("jaehho/lab")
                .and_then(|s| s.hold.clone())
        };

        daemon.gh_hold("jaehho/lab", LinkState::Unreachable, "a".into(), at(0));
        daemon.gh_hold("jaehho/lab", LinkState::Unreachable, "b".into(), at(5));
        let h = hold(&daemon).unwrap();
        assert_eq!(
            (h.since, h.note.as_str()),
            (at(0), "b"),
            "same state, same start"
        );
        daemon.gh_hold("jaehho/lab", LinkState::Replaced, "c".into(), at(9));
        assert_eq!(
            hold(&daemon).unwrap().since,
            at(9),
            "another state starts again"
        );

        // A refusal says nothing about what it held; a confirmed look lifts it
        daemon.gh_pass_done("jaehho/lab", Err("GitHub refused".into()));
        assert!(hold(&daemon).is_some());
        daemon.gh_release("jaehho/lab");
        assert!(hold(&daemon).is_none());
        daemon.gh_hold("jaehho/lab", LinkState::Conflict, "d".into(), at(12));
        daemon.gh_pass_done("jaehho/lab", Ok(()));
        assert!(
            hold(&daemon).is_none(),
            "a pass that ran has confirmed the repo"
        );
    }

    #[tokio::test]
    async fn sync_now_also_asks_for_a_github_pass() {
        let zone: Tz = "America/New_York".parse().unwrap();
        let store = Store::in_memory(zone).unwrap();
        let (daemon, _events) = Daemon::new(Config::default(), store, zone);
        tokio::spawn(daemon.clone().sync_loop());
        let woken = daemon.wake_github.notified();
        tokio::pin!(woken);
        // Not signed in: the round fails, and the GitHub pass is still asked
        // for, so `asst sync` and the window's Sync both reach GitHub now.
        assert!(daemon.sync_and_wait().await.is_err());
        tokio::time::timeout(Duration::from_millis(100), &mut woken)
            .await
            .expect("sync now wakes a github pass");
    }

    #[test]
    fn with_activitywatch_off_an_ingest_asks_nothing_and_keeps_the_days_blocks() {
        use asst_core::store::Block;
        let zone: Tz = "America/New_York".parse().unwrap();
        let mut store = Store::in_memory(zone).unwrap();
        let day = "2026-11-06";
        let (_, start, end) = asst_core::track::day_window(day).unwrap();
        let ms = |t: &str| DateTime::parse_from_rfc3339(t).unwrap().timestamp_millis();
        let (start, end) = (ms(&start), ms(&end));
        let hour = 3_600_000;
        let tracked = Block {
            id: None,
            task_uid: None,
            start: start + 9 * hour,
            end: start + 10 * hour,
            label: Some("dotfiles".into()),
            detail: None,
            composition: None,
            planned: false,
            source: Some("aw:1:dotfiles".into()),
            created_at: 0,
        };
        // And one from the old import, which an ingest purges first
        let legacy = Block {
            start: start + 11 * hour,
            end: start + 12 * hour,
            source: Some("aw:e:1".into()),
            ..tracked.clone()
        };
        store
            .replace_actual_blocks(start, end, &[tracked, legacy])
            .unwrap();
        let stored = store.blocks_between(start, end).unwrap();
        assert_eq!(stored.len(), 2);

        let off = Config {
            activitywatch: String::new(),
            ..Config::default()
        };
        let (daemon, _events) = Daemon::new(off, store, zone);
        let got = daemon.track_ingest(day).unwrap();
        assert_eq!((got.date.as_str(), got.blocks), (day, 0));
        assert_eq!(got.focused_seconds, 0.0);
        assert_eq!(
            daemon.store().blocks_between(start, end).unwrap(),
            stored,
            "nothing purged or replaced"
        );

        // The address is the daemon's config's: one that does not read is
        // an error, and changes nothing either
        daemon.config.write().unwrap().activitywatch = "127.0.0.1:5600".into();
        let err = daemon.track_ingest(day).unwrap_err().to_string();
        assert!(err.contains("activitywatch"), "{err}");
        assert_eq!(daemon.store().blocks_between(start, end).unwrap(), stored);
    }

    /// A daemon in `zone` with a Work list, and what it tells clients.
    fn in_zone(zone: Tz) -> (Arc<Daemon>, tokio::sync::mpsc::UnboundedReceiver<Event>) {
        let mut store = Store::in_memory(zone).unwrap();
        store
            .apply_lists(&[caldav::RemoteList {
                href: "/cal/work/".into(),
                name: "Work".into(),
                color: None,
                order: None,
                sync_token: Some("t1".into()),
                ctag: None,
                writable: true,
            }])
            .unwrap();
        Daemon::new(Config::default(), store, zone)
    }

    /// #34: after `timedatectl set-timezone Europe/Lisbon`, with no
    /// restart, a floating 9am gets its reminder at 9am in Lisbon.
    #[test]
    fn a_new_zone_gives_a_floating_nine_am_its_reminder_at_nine_there() {
        let lisbon: Tz = "Europe/Lisbon".parse().unwrap();
        let (daemon, mut events) = in_zone("America/New_York".parse().unwrap());

        daemon.set_zone(lisbon);
        assert_eq!(daemon.zone(), lisbon);
        assert_eq!(daemon.store().zone(), lisbon);
        let mut told = Vec::new();
        while let Ok(e) = events.try_recv() {
            told.push(e);
        }
        assert!(
            told.iter()
                .any(|e| matches!(e, Event::Status(s) if s.zone == "Europe/Lisbon")),
            "the status names the new zone"
        );
        assert!(told.iter().any(|e| matches!(e, Event::Changed)));

        let day = (Utc::now() + chrono::Duration::days(3)).date_naive();
        let nine = day.and_hms_opt(9, 0, 0).unwrap();
        let spec = AddSpec {
            text: "Call the bank".into(),
            list: Some("work".into()),
            due: Some(When::Floating { at: nine }),
            ..AddSpec::default()
        };
        let task = daemon.add(&spec).unwrap().task.task;
        let at = asst_core::time::resolve(lisbon, nine);
        assert_eq!(task.unacknowledged_alarms(daemon.zone()), vec![at]);

        while events.try_recv().is_ok() {}
        daemon.set_zone(lisbon);
        assert!(events.try_recv().is_err(), "the same zone again is no news");
    }

    /// #62: the card and `--due` send the date beside the text.
    #[test]
    fn a_typed_reminder_is_for_the_date_sent_beside_the_text() {
        let zone: Tz = "America/New_York".parse().unwrap();
        let (daemon, _events) = in_zone(zone);
        let day = daemon.now_local().date_naive() + chrono::Duration::days(3);
        let at = |h, m| asst_core::time::resolve(zone, day.and_hms_opt(h, m, 0).unwrap());
        let rings = |text: &str, due: When| {
            let spec = AddSpec {
                text: text.into(),
                parse: true,
                list: Some("work".into()),
                due: Some(due),
                ..AddSpec::default()
            };
            let task = daemon.add(&spec).unwrap().task.task;
            task.unacknowledged_alarms(zone)
        };
        let three = When::local(day.and_hms_opt(15, 0, 0).unwrap(), zone);
        assert_eq!(rings("Dentist !9am", When::Date { date: day }), [at(9, 0)]);
        assert_eq!(rings("Dentist !9am", three.clone()), [at(9, 0)]);
        assert_eq!(rings("Dentist !30m", three.clone()), [at(14, 30)]);
        assert_eq!(rings("Dentist !", three), [at(15, 0)]);
    }

    /// A zone where it is noon now, so that 9am has gone by and 3pm has not
    /// whenever the test runs.
    fn noon_zone() -> Tz {
        use chrono::Timelike;
        // POSIX names count west of Greenwich as plus.
        let west = i64::from(Utc::now().hour()) - 12;
        format!("Etc/GMT{west:+}").parse().unwrap()
    }

    /// #62: due today, added after the time of its reminder.
    #[test]
    fn a_repeating_tasks_reminder_stays_on_its_day_and_does_not_ring_at_once() {
        let zone = noon_zone();
        let (daemon, _events) = in_zone(zone);
        let today = daemon.now_local().date_naive();
        let on = |days: i64, h, m| {
            let day = today + chrono::Duration::days(days);
            asst_core::time::resolve(zone, day.and_hms_opt(h, m, 0).unwrap())
        };
        let spec = |text: &str| AddSpec {
            text: text.into(),
            parse: true,
            list: Some("work".into()),
            ..AddSpec::default()
        };
        let due = Some(When::Date { date: today });
        for (from, spec, h, m) in [
            ("the text", spec("Pills every day !9am"), 9, 0),
            (
                "the Date button",
                AddSpec {
                    due: due.clone(),
                    rrule: Some("FREQ=DAILY".into()),
                    ..spec("Pills !9am")
                },
                9,
                0,
            ),
            (
                "--repeat",
                AddSpec {
                    due_text: Some("today".into()),
                    repeat_text: Some("every day".into()),
                    ..spec("Pills !30m")
                },
                8,
                30,
            ),
        ] {
            let task = daemon.add(&spec).unwrap().task;
            assert_eq!(task.task.alarm_instants(zone), [on(0, h, m)], "{from}");
            let copy = daemon.duplicate(&task.href).unwrap();
            for task in [&task, &copy] {
                let rings = task.task.unacknowledged_alarms(zone);
                assert!(
                    rings.is_empty(),
                    "{from}: silent here, copied, on the phone"
                );
            }
            let task = daemon.complete(&task.href).unwrap();
            assert_eq!(
                task.task.unacknowledged_alarms(zone),
                [on(1, h, m)],
                "{from}"
            );
        }
    }

    /// #62: a reminder that would be for a moment gone by.
    #[test]
    fn a_typed_reminder_gone_by_gives_way_to_the_default() {
        let zone = noon_zone();
        let (daemon, _events) = in_zone(zone);
        let today = daemon.now_local().date_naive();
        let at = |days: i64, h| {
            let day = today + chrono::Duration::days(days);
            asst_core::time::resolve(zone, day.and_hms_opt(h, 0, 0).unwrap())
        };
        let rings = |text: &str| {
            let spec = AddSpec {
                text: text.into(),
                parse: true,
                list: Some("work".into()),
                ..AddSpec::default()
            };
            daemon
                .add(&spec)
                .unwrap()
                .task
                .task
                .unacknowledged_alarms(zone)
        };
        assert!(rings("Milk today !30m").is_empty(), "nothing to ring for");
        assert_eq!(rings("Call today 3pm !1d"), [at(0, 15)]);
        assert_eq!(rings("Call today 3pm !9am"), [at(0, 15)]);
        assert_eq!(rings("Gym today !9am"), [at(1, 9)], "no time of its own");
        daemon.config.write().unwrap().alarm_before = 60;
        assert_eq!(rings("Call today 3pm !9am"), [at(0, 14)]);
        daemon.config.write().unwrap().alarm_at_due = false;
        assert!(rings("Call today 3pm !9am").is_empty());
    }

    /// What counts as today follows the zone. These two are 25 hours
    /// apart, so a day is today in one and still ahead in the other
    /// whenever the test runs.
    #[test]
    fn today_is_the_new_zones_today() {
        let behind: Tz = "Pacific/Pago_Pago".parse().unwrap();
        let ahead: Tz = "Pacific/Kiritimati".parse().unwrap();
        let (daemon, _events) = in_zone(behind);
        let spec = AddSpec {
            text: "Water the plants".into(),
            list: Some("work".into()),
            due: Some(When::Date {
                date: Utc::now().with_timezone(&ahead).date_naive(),
            }),
            ..AddSpec::default()
        };
        daemon.add(&spec).unwrap();
        let today = asst_core::api::query(asst_core::store::View::Today);
        assert!(daemon.tasks(&today).unwrap().is_empty(), "tomorrow here");

        daemon.set_zone(ahead);
        assert_eq!(daemon.tasks(&today).unwrap().len(), 1, "today there");
    }
}
