//! The SQLite cache: lists and tasks as last seen on the server, plus the
//! edits not yet sent. Every task keeps three things: `base` (the server's
//! copy), `edits` (what asst changed since), and `ics` (the two combined,
//! which is what gets shown and sent). Events are read-only: one copy, the
//! server's, kept as it came.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use rusqlite::{
    Connection, OptionalExtension, Row as SqlRow, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};

use crate::api::rescued_source;
use crate::caldav::RemoteList;
use crate::event::{Event, EventRing, EventView, Occurrence};
use crate::github::{Pair, ReplacedNotes, Sent, plain_lines};
use crate::ical::Ical;
use crate::task::{self, Edit, EditError, Task};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("no task matches {0:?}")]
    NotFound(String),
    #[error("{0:?} matches {1} tasks; use more of the id")]
    Ambiguous(String, usize),
    #[error("no list matches {0:?}")]
    NoList(String),
    #[error("list {0:?} is read-only")]
    ReadOnly(String),
    #[error(transparent)]
    Edit(#[from] EditError),
    #[error("stored data is corrupt: {0}")]
    Corrupt(String),
    #[error("backing up the database before a migration: {0}")]
    Backup(String),
}

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRow {
    pub href: String,
    pub name: String,
    pub color: Option<String>,
    pub order: Option<i64>,
    pub writable: bool,
    pub sync_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub href: String,
    pub list: String,
    pub etag: Option<String>,
    /// Not yet on the server as shown.
    pub pending: bool,
    pub task: Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Create,
    Update,
    Delete,
}

/// One task that has to go to the server.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub href: String,
    pub list: String,
    pub uid: String,
    pub etag: Option<String>,
    pub op: Op,
    pub body: String,
    /// How many of the stored edits `body` includes.
    pub sent_edits: usize,
}

/// A time block: actual tracked time (`planned = 0`) or a planned slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_uid: Option<String>,
    /// Epoch milliseconds.
    pub start: i64,
    /// Epoch milliseconds.
    pub end: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Human name (page title, Claude `ai_title`, file), when the event
    /// had one better than `label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Other projects that overlapped this run, as `lab 40% · mail 30%`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition: Option<String>,
    pub planned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    /// Overdue and due today.
    Today,
    /// Due after today.
    Upcoming,
    /// Everything open.
    Open,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub view: View,
    #[serde(default)]
    pub list: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// A linked repo, with what is known about it beyond the name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhLinkRow {
    pub repo: String,
    pub list: String,
    /// The repo's GitHub id, learned once; `None` until the first look.
    pub repo_id: Option<u64>,
    /// `None`: never looked at. `Some(0)`: looked at, not archived or
    /// disabled. Otherwise when (epoch seconds) it was first seen so.
    pub archived: Option<i64>,
    /// The name the repo had before the rename that the list has yet to
    /// follow, and when (epoch seconds) that rename was seen.
    pub follow_from: Option<String>,
    pub follow_at: Option<i64>,
}

/// A row of the decision log: what asst changed or decided about a link
/// by itself, and why, or a text that a sync replaced (`Replaced`), which has
/// no `repo`. `by` is `auto` or `cli`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRow {
    pub id: i64,
    pub at: i64,
    pub repo: String,
    pub list: Option<String>,
    pub kind: String,
    pub text: String,
    pub data: Option<String>,
    pub by: String,
}

/// A decision log row to write.
#[derive(Debug, Clone, Copy)]
pub struct NewLog<'a> {
    pub at: DateTime<Utc>,
    pub repo: &'a str,
    pub list: Option<&'a str>,
    pub kind: &'a str,
    pub text: &'a str,
    /// JSON for whatever an undo needs.
    pub data: Option<&'a str>,
    pub by: &'a str,
}

/// Which of a task's texts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextField {
    Title,
    #[default]
    Notes,
}

impl TextField {
    fn of(self, task: &Task) -> &str {
        match self {
            TextField::Title => &task.summary,
            TextField::Notes => task.description.as_deref().unwrap_or_default(),
        }
    }

    /// What an edit sets this text to, if it sets it.
    fn set_by(self, edit: &Edit) -> Option<&str> {
        match (self, edit) {
            (TextField::Title, Edit::Summary(text)) => Some(text),
            (TextField::Notes, Edit::Description(text)) => Some(text.as_deref().unwrap_or("")),
            _ => None,
        }
    }
}

/// A title or notes that a task lost, whole, as a row of the log keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replaced {
    pub field: TextField,
    pub uid: String,
    pub text: String,
}

/// The `data` of a `title-replaced` row.
#[derive(Serialize, Deserialize)]
struct ReplacedTitle {
    uid: String,
    title: String,
}

impl Replaced {
    const TITLE: &str = "title-replaced";

    /// `None` for a row that keeps no text.
    pub fn of(row: &LogRow) -> Option<Replaced> {
        if let Some(ReplacedNotes { uid, notes, .. }) = ReplacedNotes::of(row) {
            return Some(Replaced {
                field: TextField::Notes,
                uid,
                text: notes,
            });
        }
        let data = row.data.as_deref().filter(|_| row.kind == Self::TITLE)?;
        let ReplacedTitle { uid, title } = serde_json::from_str(data).ok()?;
        Some(Replaced {
            field: TextField::Title,
            uid,
            text: title,
        })
    }

    pub fn edit(&self) -> Edit {
        match self.field {
            TextField::Title => Edit::Summary(self.text.clone()),
            TextField::Notes => Edit::Description(Some(self.text.clone())),
        }
    }

    /// The kind and the data of its row.
    fn kept_as(&self) -> (&'static str, String) {
        let (uid, text) = (self.uid.clone(), self.text.clone());
        let (kind, data) = match self.field {
            TextField::Title => (
                Self::TITLE,
                serde_json::to_string(&ReplacedTitle { uid, title: text }),
            ),
            TextField::Notes => (
                ReplacedNotes::KIND,
                serde_json::to_string(&ReplacedNotes {
                    // No issue had a part in it.
                    number: 0,
                    uid,
                    notes: text,
                }),
            ),
        };
        (kind, data.expect("plain data"))
    }
}

/// How the wait of a link's list for its repo's new name ended.
#[derive(Debug, Clone, Copy)]
pub enum Ended<'a> {
    /// A row written when it began (the intent) says what became of it.
    Row {
        id: i64,
        kind: &'a str,
        text: &'a str,
    },
    /// Nothing was begun: this row is written.
    New(NewLog<'a>),
}

/// How many actual blocks carry a label, and how long they last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelTotal {
    pub label: String,
    pub blocks: usize,
    pub seconds: i64,
}

/// The decision log keeps this many rows of the repos, and as many of what
/// syncs with the server replaced, the newest of each: linking a big list
/// must not push out a text that nothing else has.
pub const GH_LOG_KEEP: i64 = 500;
/// More rows than the log can have.
pub const GH_LOG_ALL: u32 = 2 * GH_LOG_KEEP as u32;

/// The key in `meta` for the seconds in which the server has answered syncs.
pub(crate) const SERVER_TIME: &str = "server-time";
/// The most that the time between two answers counts for in it, in seconds, so
/// that a night asleep or offline does not count.
const LONGEST_ROUND: i64 = 5 * 60;
/// For how many of those seconds what waits here holds on for a list that
/// cannot be read, since the task may be in it.
const GIVE_UP_AFTER: i64 = 60 * 60;

pub struct Store {
    conn: Connection,
    zone: Tz,
    inbox: Option<String>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS lists (
  href TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  color TEXT,
  sort INTEGER,
  writable INTEGER NOT NULL DEFAULT 1,
  sync_token TEXT
);
CREATE TABLE IF NOT EXISTS tasks (
  href TEXT PRIMARY KEY,
  list TEXT NOT NULL REFERENCES lists(href) ON DELETE CASCADE,
  uid TEXT NOT NULL,
  etag TEXT,
  base TEXT NOT NULL,
  edits TEXT NOT NULL DEFAULT '[]',
  ics TEXT NOT NULL,
  deleted INTEGER NOT NULL DEFAULT 0,
  summary TEXT NOT NULL,
  description TEXT,
  status TEXT NOT NULL,
  priority INTEGER NOT NULL,
  due_at INTEGER,
  due_date TEXT,
  due_timed INTEGER,
  completed_at INTEGER,
  source TEXT,
  sort_order INTEGER,
  created_at INTEGER,
  json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS tasks_uid ON tasks(uid);
CREATE INDEX IF NOT EXISTS tasks_list ON tasks(list);
CREATE INDEX IF NOT EXISTS tasks_source ON tasks(source);
CREATE TABLE IF NOT EXISTS fired (href TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (href, at));
CREATE TABLE IF NOT EXISTS snoozed (href TEXT PRIMARY KEY, until INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS uploads (href TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS arrived (href TEXT PRIMARY KEY, at INTEGER NOT NULL);
DROP TABLE IF EXISTS todo_seen;
DROP TABLE IF EXISTS links;
CREATE TABLE IF NOT EXISTS gh_links (
  repo TEXT PRIMARY KEY,
  list TEXT NOT NULL UNIQUE,
  repo_id INTEGER,
  archived INTEGER,
  follow_from TEXT,
  follow_at INTEGER
);
CREATE TABLE IF NOT EXISTS gh_log (
  id INTEGER PRIMARY KEY,
  at INTEGER NOT NULL,
  repo TEXT NOT NULL,
  list TEXT,
  kind TEXT NOT NULL,
  text TEXT NOT NULL,
  data TEXT,
  by TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS gh_pairs (
  repo TEXT NOT NULL REFERENCES gh_links(repo) ON DELETE CASCADE,
  number INTEGER NOT NULL,
  uid TEXT NOT NULL,
  title TEXT NOT NULL,
  open INTEGER NOT NULL,
  body TEXT,
  priority INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (repo, number)
);
CREATE TABLE IF NOT EXISTS gh_sent (
  repo TEXT NOT NULL REFERENCES gh_links(repo) ON UPDATE CASCADE ON DELETE CASCADE,
  uid TEXT NOT NULL,
  request TEXT NOT NULL,
  PRIMARY KEY (repo, uid)
);
CREATE TABLE IF NOT EXISTS blocks (
  id INTEGER PRIMARY KEY,
  task_uid TEXT,
  start INTEGER NOT NULL,
  end INTEGER NOT NULL,
  label TEXT,
  detail TEXT,
  composition TEXT,
  planned INTEGER NOT NULL DEFAULT 0,
  source TEXT UNIQUE,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS blocks_task ON blocks(task_uid);
CREATE INDEX IF NOT EXISTS blocks_start ON blocks(start);
CREATE TABLE IF NOT EXISTS calendars (
  href TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  color TEXT,
  sort INTEGER,
  sync_token TEXT
);
CREATE TABLE IF NOT EXISTS events (
  href TEXT PRIMARY KEY,
  calendar TEXT NOT NULL REFERENCES calendars(href) ON DELETE CASCADE,
  etag TEXT NOT NULL,
  ics TEXT NOT NULL,
  start_at INTEGER NOT NULL,
  end_at INTEGER
);
CREATE INDEX IF NOT EXISTS events_calendar ON events(calendar);
CREATE INDEX IF NOT EXISTS events_start ON events(start_at);
";

/// The columns a link gained for the repo's identity, in the order they
/// were added.
const IDENTITY_COLUMNS: [(&str, &str); 4] = [
    ("repo_id", "INTEGER"),
    ("archived", "INTEGER"),
    ("follow_from", "TEXT"),
    ("follow_at", "INTEGER"),
];

/// Whether `table` has `column`.
fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        [table, column],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// A link made before repos had an identity has no `repo_id` and its
/// neighbours: CREATE TABLE IF NOT EXISTS leaves the old table as it is.
/// Every column starts out NULL, which means "not looked at yet"; nothing
/// is read from GitHub or Nextcloud and nothing is logged. The check runs
/// again inside the write lock, since asst, asstd and asst-gtk rebuild and
/// start independently and any of them may be the first to migrate.
fn add_identity_columns(conn: &Connection) -> Result<()> {
    if has_column(conn, "gh_links", "repo_id")? {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for (name, kind) in IDENTITY_COLUMNS {
        if !has_column(&tx, "gh_links", name)? {
            tx.execute_batch(&format!("ALTER TABLE gh_links ADD COLUMN {name} {kind}"))?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Where the copy of a database made before the identity columns goes.
fn identity_backup_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".pre-identity");
    PathBuf::from(name)
}

/// Before the first migration to the identity columns, keep a copy of the
/// database beside it as `<db>.pre-identity`: links and their pairs cannot
/// be rebuilt from either server. Taken once, when a `gh_links` table
/// exists without `repo_id` and the copy does not; a new database has
/// nothing to lose. asst never deletes it.
///
/// `VACUUM INTO` writes a consistent snapshot even while another process
/// has the file open in WAL mode. It goes to a name of this process's own
/// and is checked before it is linked into place, so a crash or a full disk
/// never leaves a half copy that later opens would take for the real one,
/// and two processes that start together keep whichever finished first.
/// A copy that cannot be made stops the open: the migration waits for it.
fn back_up_before_identity(conn: &Connection, db: &Path) -> Result<()> {
    let backup = identity_backup_path(db);
    let old_table =
        has_column(conn, "gh_links", "repo")? && !has_column(conn, "gh_links", "repo_id")?;
    if !old_table || backup.exists() {
        return Ok(());
    }
    let mut tmp = backup.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let copied = (|| -> Result<()> {
        conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy().as_ref()])?;
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
        let check: String =
            Connection::open_with_flags(&tmp, flags)?
                .query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(StoreError::Backup(format!("the copy is damaged: {check}")));
        }
        // A hard link fails when the name is taken, as a rename does not.
        match std::fs::hard_link(&tmp, &backup) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(_) if !backup.exists() => std::fs::rename(&tmp, &backup)
                .map_err(|e| StoreError::Backup(format!("{}: {e}", backup.display()))),
            Err(e) => Err(StoreError::Backup(format!("{}: {e}", backup.display()))),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    copied
}

const TASK_COLS: &str = "href, list, etag, (etag IS NULL OR edits != '[]' OR deleted = 1), json";

fn row_from_sql(r: &SqlRow) -> rusqlite::Result<(String, String, Option<String>, bool, String)> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

fn to_row(t: (String, String, Option<String>, bool, String)) -> Result<Row> {
    let task = serde_json::from_str(&t.4).map_err(|e| StoreError::Corrupt(e.to_string()))?;
    Ok(Row {
        href: t.0,
        list: t.1,
        etag: t.2,
        pending: t.3,
        task,
    })
}

impl Store {
    pub fn open(path: &Path, zone: Tz) -> Result<Store> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        back_up_before_identity(&conn, path)?;
        Store::init(conn, zone)
    }

    pub fn in_memory(zone: Tz) -> Result<Store> {
        Store::init(Connection::open_in_memory()?, zone)
    }

    fn init(conn: Connection, zone: Tz) -> Result<Store> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        // A store made before the GitHub merge carried body and priority:
        // CREATE TABLE IF NOT EXISTS leaves the old columns as they are.
        let has_body: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('gh_pairs') WHERE name = 'body'",
            [],
            |r| r.get(0),
        )?;
        if has_body == 0 {
            conn.execute_batch(
                "ALTER TABLE gh_pairs ADD COLUMN body TEXT;
                 ALTER TABLE gh_pairs ADD COLUMN priority INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        add_identity_columns(&conn)?;
        if !has_column(&conn, "blocks", "detail")? {
            conn.execute_batch("ALTER TABLE blocks ADD COLUMN detail TEXT;")?;
        }
        if !has_column(&conn, "blocks", "composition")? {
            conn.execute_batch("ALTER TABLE blocks ADD COLUMN composition TEXT;")?;
        }
        let mut store = Store {
            conn,
            zone,
            inbox: None,
        };
        store.set_zone(zone)?;
        Ok(store)
    }

    pub fn zone(&self) -> Tz {
        self.zone
    }

    /// Read times in `zone` from now on: at start, and when the machine
    /// moves to another zone while asstd runs (#34).
    pub fn set_zone(&mut self, zone: Tz) -> Result<()> {
        self.zone = zone;
        let stored: Option<String> = self.meta("zone")?;
        if stored.as_deref() != Some(zone.name()) {
            // Due dates are stored as local days; a new zone moves them.
            self.reindex()?;
            self.set_meta("zone", zone.name())?;
        }
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    fn reindex(&mut self) -> Result<()> {
        let rows: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare("SELECT href, ics FROM tasks")?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let tx = self.conn.transaction()?;
        for (href, ics) in rows {
            if let Some(t) = Task::from_ical(&Ical::parse(&ics)) {
                write_derived(&tx, &href, &t, self.zone)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // -- lists -------------------------------------------------------------

    pub fn lists(&self) -> Result<Vec<ListRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT href, name, color, sort, writable, sync_token FROM lists ORDER BY sort IS NULL, sort, name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ListRow {
                href: r.get(0)?,
                name: r.get(1)?,
                color: r.get(2)?,
                order: r.get(3)?,
                writable: r.get(4)?,
                sync_token: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_hrefs(&self) -> Result<HashSet<String>> {
        Ok(self.lists()?.into_iter().map(|l| l.href).collect())
    }

    /// A list by href, exact name, or unambiguous name prefix (any case).
    pub fn find_list(&self, key: &str) -> Result<ListRow> {
        match named(&self.lists()?, key) {
            Some(l) => Ok(l.clone()),
            None => Err(StoreError::NoList(key.to_string())),
        }
    }

    /// The name of the list that new tasks go to, as the config has it.
    pub fn set_inbox(&mut self, name: Option<String>) {
        self.inbox = name;
    }

    /// The list that a task goes to when none is named: the one the config
    /// names, else a list called Inbox, else the first that takes tasks.
    pub fn inbox(&self) -> Result<Option<String>> {
        Ok(inbox_of(&self.lists()?, self.inbox.as_deref()))
    }

    /// Take the server's list of lists. Returns the lists whose contents
    /// changed since the last pull (their token moved), and whether any list
    /// itself appeared, went, or was renamed.
    pub fn apply_lists(&mut self, remote: &[RemoteList]) -> Result<(Vec<ListRow>, bool)> {
        let known = self.list_hrefs()?;
        let (stale, changed) = self.take_lists(remote)?;
        let dropped = self.drop_lists(remote, &known, false, Utc::now())?;
        Ok((stale, dropped || changed))
    }

    /// The first half of `apply_lists`: the lists that are there.
    pub fn take_lists(&mut self, remote: &[RemoteList]) -> Result<(Vec<ListRow>, bool)> {
        let known: HashMap<String, ListRow> = self
            .lists()?
            .into_iter()
            .map(|l| (l.href.clone(), l))
            .collect();
        let tx = self.conn.transaction()?;
        let mut changed_meta = false;
        for l in remote {
            match known.get(&l.href) {
                Some(k)
                    if k.name == l.name
                        && k.color == l.color
                        && k.order == l.order
                        && k.writable == l.writable => {}
                _ => changed_meta = true,
            }
            tx.execute(
                "INSERT INTO lists(href, name, color, sort, writable) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(href) DO UPDATE SET name = excluded.name, color = excluded.color,
                   sort = excluded.sort, writable = excluded.writable",
                params![l.href, l.name, l.color, l.order, l.writable],
            )?;
        }
        tx.commit()?;
        let stale = self
            .lists()?
            .into_iter()
            .filter(|l| {
                let Some(server) = remote.iter().find(|r| r.href == l.href) else {
                    return false;
                };
                l.sync_token.is_none() || server.sync_token != l.sync_token
            })
            .collect();
        Ok((stale, changed_meta))
    }

    /// The second half of `apply_lists`: drop the lists that are not in the
    /// server's listing, with their tasks and the edits to them. Only those
    /// `known` before the listing was asked for: one that was made here while
    /// it was on its way is not in it.
    ///
    /// What waits for a task that the phone moved out of the list before that
    /// goes to where it is now; unless every other list was `read` after the
    /// listing, a list with such a task stays until that is known. A task that
    /// whoever deleted the list cannot have seen in it goes to the inbox, to be
    /// sent from there (#82): one that was never sent, or whose upload was
    /// answered after the last listing, since a list in Nextcloud's trash bin
    /// still takes files. With no list to go to, such a task keeps its own.
    /// Returns whether any list went.
    pub fn drop_lists(
        &mut self,
        remote: &[RemoteList],
        known: &HashSet<String>,
        read: bool,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let (here, gone): (Vec<ListRow>, Vec<ListRow>) = self
            .lists()?
            .into_iter()
            .filter(|l| known.contains(&l.href) || remote.iter().any(|r| r.href == l.href))
            .partition(|l| remote.iter().any(|r| r.href == l.href));
        for list in &here {
            // These uploads were answered, and their list is there.
            self.conn.execute(
                "DELETE FROM uploads WHERE href IN
                 (SELECT href FROM tasks WHERE list = ?1 AND etag IS NOT NULL)",
                [&list.href],
            )?;
        }
        let writable: Vec<ListRow> = here.into_iter().filter(|l| l.writable).collect();
        let inbox = inbox_of(&writable, self.inbox.as_deref());
        let mut dropped = false;
        for list in gone {
            let mut open = false;
            for href in self.waiting_in(&list.href)? {
                open |= !self.settle_gone(&href, read, now)? && !read;
            }
            if open {
                continue;
            }
            let tx = self.conn.transaction()?;
            let unseen = unseen_in(&tx, &list.href)?;
            match &inbox {
                Some(inbox) => move_unsent(&tx, &unseen, inbox, now, self.zone)?,
                None if !unseen.is_empty() => continue,
                None => {}
            }
            remove_list_rows(&tx, &list.href)?;
            tx.commit()?;
            dropped = true;
        }
        Ok(dropped)
    }

    /// The rows in a list that is gone in which something waits for a task
    /// that the server had there. An upload that was answered since the last
    /// listing does not count as such: the list was gone already.
    fn waiting_in(&self, list: &str) -> Result<Vec<String>> {
        self.conn.execute(
            "UPDATE tasks SET etag = NULL
             WHERE list = ?1 AND deleted = 0 AND href IN (SELECT href FROM uploads)",
            [list],
        )?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT href FROM tasks
             WHERE list = ?1 AND (href IN (SELECT href FROM uploads)
               OR (etag IS NOT NULL AND (deleted = 1 OR edits != '[]')))
             ORDER BY rowid",
        )?;
        let rows = stmt.query_map([list], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget every list with all that is in it, unsent or not: the account
    /// they were of is.
    pub fn forget_lists(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        let hrefs: Vec<String> = tx
            .prepare("SELECT href FROM lists")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for href in hrefs {
            remove_list_rows(&tx, &href)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Forget a list that was deleted from here, with its tasks and any
    /// edits to them still waiting to be sent. Returns whether it was known.
    pub fn remove_list(&mut self, href: &str) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let known = remove_list_rows(&tx, href)?;
        tx.commit()?;
        Ok(known)
    }

    pub fn set_token(&self, list: &str, token: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE lists SET sync_token = ?2 WHERE href = ?1",
            params![list, token],
        )?;
        Ok(())
    }

    // -- sync --------------------------------------------------------------

    /// href → etag for tasks the server has.
    pub fn etags(&self, list: &str) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT href, etag FROM tasks WHERE list = ?1 AND etag IS NOT NULL")?;
        let rows = stmt.query_map([list], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Store the server's copy of a resource. Unsent edits are re-applied on
    /// top of it, but for those the server copy already shows (a write whose
    /// response was lost). A row waiting to be deleted stays so, unless the
    /// resource is another task by now; when that delete is half of a move,
    /// the row it moved to takes this copy as well. A new task of ours that
    /// wanted the same file name gets another, and an unsent row of this very
    /// task in this list, which another client moved here too, becomes part of
    /// this one. Returns false when it is not a task.
    pub fn put_server(
        &mut self,
        list: &str,
        href: &str,
        etag: &str,
        data: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let ical = Ical::parse(data);
        let Some(server_task) = Task::from_ical(&ical) else {
            self.forget(href)?;
            return Ok(false);
        };
        let unsent: Option<String> = self
            .conn
            .query_row(
                "SELECT uid FROM tasks
                 WHERE href = ?1 AND uid != ?2 AND deleted = 0 AND etag IS NULL",
                [href, &server_task.uid],
                |r| r.get(0),
            )
            .optional()?;
        let new_name = unsent
            .map(|uid| free_name(list, &uid, |name| self.has_row(name)))
            .transpose()?;
        // The edits of a deleted or unsent task are not for the one that has
        // its file name.
        let existing = self.waiting(
            "href = ?1 AND (uid = ?2 OR (deleted = 0 AND etag IS NOT NULL))",
            [href, &server_task.uid],
        )?;
        // One row at most waits for this task's first upload elsewhere: the
        // one it was moved to from here, or one moved to this list.
        let moved_to = self.moved_to(href, &server_task.uid)?;
        let twin = self.waiting(
            "uid = ?2 AND href != ?1 AND deleted = 0 AND etag IS NULL AND list = ?3
             AND NOT EXISTS (SELECT 1 FROM tasks WHERE href = ?1 AND uid = ?2 AND deleted = 1)",
            [href, &server_task.uid, list],
        )?;
        let absorbed = twin.as_ref().map(|t| t.href.clone());
        let here: Vec<Waiting> = existing.into_iter().chain(twin).collect();
        let Rebased {
            edits,
            ics,
            task,
            lost,
        } = self.rebased(&ical, &here, now)?;
        let moved = moved_to
            .map(|to| {
                let there = std::slice::from_ref(&to);
                Ok::<_, StoreError>((self.rebased(&ical, there, now)?, to.href))
            })
            .transpose()?;
        let at = self.server_time()?;
        let tx = self.conn.transaction()?;
        if let Some(other) = new_name {
            for table in ["tasks", "fired", "snoozed", "arrived"] {
                tx.execute(
                    &format!("UPDATE OR REPLACE {table} SET href = ?2 WHERE href = ?1"),
                    [href, &other],
                )?;
            }
            tx.execute("DELETE FROM uploads WHERE href = ?1", [href])?;
        }
        if let Some(twin) = absorbed {
            tx.execute("DELETE FROM tasks WHERE href = ?1", [&twin])?;
            hand_over_reminders(&tx, &twin, href)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO arrived
             SELECT ?1, ?3 WHERE NOT EXISTS (SELECT 1 FROM tasks WHERE href = ?1 AND uid = ?2)",
            params![href, task.uid, at],
        )?;
        tx.execute(
            "INSERT INTO tasks(href, list, uid, etag, base, edits, ics, summary, status, priority, json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '', '', 0, '{}')
             ON CONFLICT(href) DO UPDATE SET list = excluded.list, uid = excluded.uid, etag = excluded.etag,
               base = excluded.base, edits = excluded.edits, ics = excluded.ics,
               deleted = tasks.deleted AND tasks.uid = excluded.uid",
            params![href, list, task.uid, etag, data, edits, ics],
        )?;
        write_derived(&tx, href, &task, self.zone)?;
        let to_go = "SELECT deleted FROM tasks WHERE href = ?1";
        let deleted: bool = tx.query_row(to_go, [href], |r| r.get(0))?;
        if !deleted {
            keep_texts(&tx, list, &task, &lost, now)?;
        }
        if let Some((there, to)) = moved {
            write_base(&tx, &to, data, &there.edits, &there.ics)?;
            write_derived(&tx, &to, &there.task, self.zone)?;
            keep_texts(&tx, list, &there.task, &there.lost, now)?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Whether the server's copy of this unsent task is here already, in
    /// another row of its list; if so, it takes the unsent one's edits.
    pub fn join_twin(&mut self, p: &Pending, now: DateTime<Utc>) -> Result<bool> {
        let twin: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT href, etag, base FROM tasks
                 WHERE uid = ?1 AND list = ?2 AND deleted = 0 AND etag IS NOT NULL",
                [&p.uid, &p.list],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match twin {
            Some((href, etag, base)) => self.put_server(&p.list, &href, &etag, &base, now),
            None => Ok(false),
        }
    }

    /// The unsent row that a deleted one was moved to, while both hold the
    /// same server copy. A row with another copy has edits in it that are
    /// nowhere else (it was sent before and moved on, or the version before
    /// #69 made it), so it must not be given the old file's.
    fn moved_to(&self, href: &str, uid: &str) -> Result<Option<Waiting>> {
        self.waiting(
            "uid = ?2 AND href != ?1 AND deleted = 0 AND etag IS NULL
             AND base = (SELECT base FROM tasks WHERE href = ?1 AND uid = ?2 AND deleted = 1)",
            [href, uid],
        )
    }

    /// Whether a row that waits to be deleted is the rest of a move that was
    /// not sent yet.
    pub fn was_moved(&self, p: &Pending) -> Result<bool> {
        Ok(self.moved_to(&p.href, &p.uid)?.is_some())
    }

    /// The list and href of the file that the task of a row has elsewhere, as
    /// far as is known here.
    pub fn sent_elsewhere(&self, p: &Pending) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT list, href FROM tasks
                 WHERE uid = ?1 AND href != ?2 AND deleted = 0 AND etag IS NOT NULL
                 ORDER BY rowid DESC LIMIT 1",
                [&p.uid, &p.href],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Forget a row whose file is gone from the server. A move there looks
    /// like a delete until the lists have been read (#80), so what waits here
    /// for the task goes to where it is now:
    ///
    /// - An unsent edit goes to the row that has `arrived` for the task.
    ///   When he has moved that one on since, it goes along.
    /// - So does a move, which then starts from there, or ends there when
    ///   both sides moved the task to one list. When he moved that row on to
    ///   another list than this one, both moves stay.
    /// - When none has and an old file of the task still waits to be deleted,
    ///   the phone moved the task back into that one: it stays.
    ///
    /// A new task that is found nowhere was never stored, and stays to be
    /// sent. Unless every list was `read` after the file was missed, a task
    /// found nowhere may still turn up, and a row that something waits in
    /// stays too. Returns whether the row went.
    pub fn settle_gone(&mut self, href: &str, read: bool, now: DateTime<Utc>) -> Result<bool> {
        let row: Option<(String, bool, bool)> = self
            .conn
            .query_row(
                "SELECT uid, deleted, deleted = 0 AND etag IS NULL FROM tasks WHERE href = ?1",
                [href],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((uid, deleted, new)) = row else {
            return Ok(false);
        };
        let waiting = match deleted {
            true => self.moved_to(href, &uid)?,
            false => self.waiting("href = ?1", [href])?,
        };
        let Some(waiting) = waiting else {
            self.forget(href)?;
            return Ok(true);
        };
        let mut found = self.waiting(
            "uid = ?2 AND href != ?1 AND deleted = 0
             AND (etag IS NOT NULL OR NOT ?3 OR list = (SELECT list FROM tasks WHERE href = ?1))
             AND href IN (SELECT href FROM arrived)
             AND list IN (SELECT href FROM lists WHERE writable = 1)",
            params![waiting.href, uid, deleted],
        )?;
        if found.is_none() && !read && (deleted || new || !waiting.edits.is_empty()) {
            return Ok(false);
        }
        if found.is_none() && new {
            self.not_uploaded(href)?;
            return Ok(false);
        }
        let went_back = found.is_none() && !deleted;
        if went_back {
            found = self.waiting(
                "uid = ?2 AND deleted = 1 AND etag IS NOT NULL AND NOT EXISTS
                 (SELECT 1 FROM tasks WHERE uid = ?2 AND href != ?1 AND deleted = 0)",
                [href, &uid],
            )?;
            // Its edits went along with the move, so they are the other's now.
            if let Some(old) = &mut found {
                old.edits.clear();
            }
        }
        let Some(found) = found else {
            self.forget(href)?;
            return Ok(true);
        };
        let same_list: bool = self.conn.query_row(
            "SELECT COUNT(DISTINCT list) = 1 FROM tasks WHERE href IN (?1, ?2)",
            [&waiting.href, &found.href],
            |r| r.get(0),
        )?;
        let moves_on = deleted && !same_list;
        let (from, to) = match moves_on {
            true => (found.href.clone(), waiting.href.clone()),
            false => (waiting.href.clone(), found.href.clone()),
        };
        let base = found.base.clone();
        let Rebased {
            edits,
            ics,
            task,
            lost,
        } = self.rebased(&Ical::parse(&base), &[waiting, found], now)?;
        let tx = self.conn.transaction()?;
        write_base(&tx, &to, &base, &edits, &ics)?;
        write_derived(&tx, &to, &task, self.zone)?;
        let in_list = "SELECT list FROM tasks WHERE href = ?1";
        let list: String = tx.query_row(in_list, [&to], |r| r.get(0))?;
        // What an old file says was here before the edits.
        if !went_back {
            keep_texts(&tx, &list, &task, &lost, now)?;
        }
        hand_over_reminders(&tx, &from, &to)?;
        match moves_on {
            true => mark_deleted(&tx, &from)?,
            false => forget_row(&tx, &from)?,
        }
        forget_row(&tx, href)?;
        tx.commit()?;
        Ok(true)
    }

    /// The server said what lists it has. Files that `arrived` too long ago
    /// are no longer where a task can have gone: whatever kept them there, a
    /// copy must not be taken for the task when that goes.
    pub fn reached(&self, now: DateTime<Utc>) -> Result<()> {
        const LAST: &str = "server-reached";
        let last = self.meta(LAST)?.and_then(|t| t.parse::<i64>().ok());
        let passed = last.map_or(0, |last| now.timestamp() - last);
        let time = self.server_time()? + passed.clamp(0, LONGEST_ROUND);
        let tx = self.conn.unchecked_transaction()?;
        self.set_meta(LAST, &now.timestamp().to_string())?;
        self.set_meta(SERVER_TIME, &time.to_string())?;
        tx.execute("DELETE FROM arrived WHERE at <= ?1", [time - GIVE_UP_AFTER])?;
        tx.commit()?;
        Ok(())
    }

    fn server_time(&self) -> Result<i64> {
        let time = self.meta(SERVER_TIME)?;
        Ok(time.and_then(|t| t.parse().ok()).unwrap_or(0))
    }

    /// This list is not known here as the server listed it. Returns whether
    /// that has been so for too long to go on waiting for it.
    pub fn unread(&self, list: &str) -> Result<bool> {
        let now = self.server_time()?;
        self.conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('unread:' || ?1, ?2)",
            params![list, now.to_string()],
        )?;
        let since = self.meta(&format!("unread:{list}"))?;
        let since = since.and_then(|t| t.parse().ok()).unwrap_or(now);
        Ok(now - since >= GIVE_UP_AFTER)
    }

    /// These lists are here as the server listed them, all as of one moment.
    /// A task that is in two of them is two, as far as anybody can tell: when
    /// one goes, it was not moved to where the other is. So a file stays among
    /// those that `arrived` only while its task has a row in another list, or
    /// an upload that was not answered and may turn out to be gone.
    pub fn read_as_listed(&self, lists: &HashSet<&str>) -> Result<()> {
        for list in lists {
            self.conn
                .execute("DELETE FROM meta WHERE key = 'unread:' || ?1", [list])?;
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT arrived.href, tasks.list, tasks.etag IS NULL AND tasks.href IN
               (SELECT href FROM uploads)
             FROM arrived LEFT JOIN tasks AS there ON there.href = arrived.href
               LEFT JOIN tasks ON tasks.uid = there.uid",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let rows: Vec<(String, Option<String>, Option<bool>)> =
            rows.collect::<rusqlite::Result<_>>()?;
        let open: HashSet<&String> = rows
            .iter()
            .filter(|(_, list, unanswered)| {
                let elsewhere = list.as_deref().is_some_and(|l| !lists.contains(l));
                elsewhere || *unanswered == Some(true)
            })
            .map(|(href, ..)| href)
            .collect();
        for (href, ..) in rows.iter().filter(|(href, ..)| !open.contains(href)) {
            self.conn
                .execute("DELETE FROM arrived WHERE href = ?1", [href])?;
        }
        Ok(())
    }

    /// The edits waiting in the newest row that fits: the one that a task went
    /// to last.
    fn waiting(&self, fits: &str, params: impl rusqlite::Params) -> Result<Option<Waiting>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT href, base, edits FROM tasks WHERE {fits} ORDER BY rowid DESC LIMIT 1"
        ))?;
        let row: Option<(String, String, String)> = stmt
            .query_row(params, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        row.map(|(href, base, edits)| {
            let edits =
                serde_json::from_str(&edits).map_err(|e| StoreError::Corrupt(e.to_string()))?;
            Ok(Waiting { href, base, edits })
        })
        .transpose()
    }

    /// A row's edits, object and task once the server has `ical`: the edits
    /// it does not show yet, on top of it.
    fn rebased(&self, ical: &Ical, waiting: &[Waiting], now: DateTime<Utc>) -> Result<Rebased> {
        let parsed = |ical: &Ical| {
            Task::from_ical(ical).ok_or_else(|| StoreError::Corrupt("not a task".into()))
        };
        let server = parsed(ical)?;
        let mut edits = Vec::new();
        for w in waiting {
            edits.extend(not_shown(&w.base, &w.edits, &server, now, self.zone));
        }
        let mut rebased = ical.clone();
        if task::apply(&mut rebased, &edits, now, self.zone).is_err() {
            // The edits no longer make sense on this copy: the server wins.
            // Only the stamp stays, which may keep the task off a public repo.
            edits.retain(|e| matches!(e, Edit::Source(_)));
            rebased = ical.clone();
            task::apply(&mut rebased, &edits, now, self.zone)?;
        }
        let edits = serde_json::to_string(&edits).expect("edits serialize");
        let task = parsed(&rebased)?;
        Ok(Rebased {
            edits,
            ics: rebased.to_string(),
            lost: unseen_texts(waiting, &server, &task),
            task,
        })
    }

    // -- events: read-only, the server's copy and nothing else ---------------

    pub fn calendars(&self) -> Result<Vec<ListRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT href, name, color, sort, sync_token FROM calendars ORDER BY sort IS NULL, sort, name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ListRow {
                href: r.get(0)?,
                name: r.get(1)?,
                color: r.get(2)?,
                order: r.get(3)?,
                writable: false,
                sync_token: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `apply_lists` for calendars: the ones whose token moved, and whether
    /// any appeared, went, or changed its name or color. A calendar gone from
    /// the server takes its events.
    pub fn apply_calendars(&mut self, remote: &[RemoteList]) -> Result<(Vec<ListRow>, bool)> {
        let known = self.calendars()?;
        let tx = self.conn.transaction()?;
        let mut changed = false;
        for c in remote {
            changed |= !known
                .iter()
                .any(|k| k.href == c.href && k.name == c.name && k.color == c.color);
            tx.execute(
                "INSERT INTO calendars(href, name, color, sort) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(href) DO UPDATE SET name = excluded.name, color = excluded.color,
                   sort = excluded.sort",
                params![c.href, c.name, c.color, c.order],
            )?;
        }
        for k in known
            .iter()
            .filter(|k| !remote.iter().any(|c| c.href == k.href))
        {
            tx.execute("DELETE FROM calendars WHERE href = ?1", [&k.href])?;
            changed = true;
        }
        tx.commit()?;
        let stale = self
            .calendars()?
            .into_iter()
            .filter(|k| {
                let server = remote
                    .iter()
                    .find(|c| c.href == k.href)
                    .and_then(|c| c.sync_token.as_ref());
                k.sync_token.is_none() || server.is_none() || server != k.sync_token.as_ref()
            })
            .collect();
        Ok((stale, changed))
    }

    pub fn set_calendar_token(&self, calendar: &str, token: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE calendars SET sync_token = ?2 WHERE href = ?1",
            params![calendar, token],
        )?;
        Ok(())
    }

    /// href → etag for the events of a calendar.
    pub fn event_etags(&self, calendar: &str) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT href, etag FROM events WHERE calendar = ?1")?;
        let rows = stmt.query_map([calendar], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Store the server's copy of a resource as it came. Returns false, and
    /// keeps nothing, when it holds no event a day can show (a VTODO in a
    /// collection of both). The times are kept only to find a day's events;
    /// `end_at` is absent for a series.
    pub fn put_event(&self, calendar: &str, href: &str, etag: &str, data: &str) -> Result<bool> {
        let Some(event) = Event::from_ical(&Ical::parse(data)) else {
            self.forget_event(href)?;
            return Ok(false);
        };
        let (start_at, end_at) = event.bounds(self.zone);
        self.conn.execute(
            "INSERT INTO events(href, calendar, etag, ics, start_at, end_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(href) DO UPDATE SET calendar = excluded.calendar, etag = excluded.etag,
               ics = excluded.ics, start_at = excluded.start_at, end_at = excluded.end_at",
            params![href, calendar, etag, data, start_at, end_at],
        )?;
        Ok(true)
    }

    pub fn forget_event(&self, href: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM events WHERE href = ?1", [href])?;
        Ok(())
    }

    /// The server's copy of an event, as it came.
    pub fn event_ics(&self, href: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT ics FROM events WHERE href = ?1", [href], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// What is on a local day: all-day events first, then by start, one
    /// entry per occurrence.
    pub fn events_on(&self, day: NaiveDate) -> Result<Vec<EventView>> {
        // A day of margin: the stored times of a date or a floating time
        // were worked out in the zone of that moment. `Event::on` decides.
        let start = crate::time::resolve(self.zone, day.and_time(chrono::NaiveTime::MIN));
        let from = (start - chrono::Duration::days(2)).timestamp_millis();
        let to = (start + chrono::Duration::days(3)).timestamp_millis();
        let rows = self.stored_events(
            "e.start_at < ?2 AND (e.end_at IS NULL OR e.end_at >= ?1)",
            params![from, to],
        )?;
        let mut out = Vec::new();
        for (href, event, calendar) in rows {
            out.extend(
                event
                    .on(day, self.zone)
                    .into_iter()
                    .map(|o| event_view(&href, &calendar, &event, o)),
            );
        }
        out.sort_by(|a, b| {
            (!a.all_day, a.start, &a.summary, &a.href)
                .cmp(&(!b.all_day, b.start, &b.summary, &b.href))
        });
        Ok(out)
    }

    /// The event alarms that ring from `from` up to but not including
    /// `to`, soonest first (`Event::alarms_between`).
    pub fn event_alarms(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<EventRing>> {
        // An alarm rings near its occurrence: one a week after an event
        // ended is not worth reading every event for.
        let ended = (from - chrono::Duration::days(7)).timestamp_millis();
        let rows = self.stored_events(
            "e.ics LIKE '%BEGIN:VALARM%' AND (e.end_at IS NULL OR e.end_at >= ?1)",
            params![ended],
        )?;
        let mut out = Vec::new();
        for (href, event, calendar) in rows {
            out.extend(
                event
                    .alarms_between(from, to, self.zone)
                    .into_iter()
                    .map(|r| EventRing {
                        at: r.at,
                        event: event_view(&href, &calendar, &event, r.occurrence),
                    }),
            );
        }
        out.sort_by(|a, b| (a.at, &a.event.href).cmp(&(b.at, &b.event.href)));
        Ok(out)
    }

    /// The stored events `filter` picks, with their calendars, read. One
    /// that holds no event any more is left out.
    fn stored_events(
        &self,
        filter: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<(String, Event, ListRow)>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT e.href, e.ics, c.href, c.name, c.color FROM events e
             JOIN calendars c ON c.href = e.calendar WHERE {filter}"
        ))?;
        let rows = stmt.query_map(params, |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                ListRow {
                    href: r.get(2)?,
                    name: r.get(3)?,
                    color: r.get(4)?,
                    order: None,
                    writable: false,
                    sync_token: None,
                },
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (href, ics, calendar) = row?;
            if let Some(event) = Event::from_ical(&Ical::parse(&ics)) {
                out.push((href, event, calendar));
            }
        }
        Ok(out)
    }

    pub fn forget(&self, href: &str) -> Result<()> {
        forget_row(&self.conn, href)
    }

    /// Everything that has to go, in the order to send it. Deletes are first,
    /// since the one of a moved task's old file has to come before the new
    /// file, and the row it is for can be the newer of the two.
    pub fn pending(&self) -> Result<Vec<Pending>> {
        self.pending_where("TRUE", [])
    }

    /// What of one row has to go, if anything still does.
    pub fn pending_at(&self, href: &str) -> Result<Option<Pending>> {
        Ok(self.pending_where("href = ?1", [href])?.pop())
    }

    fn pending_where(&self, fits: &str, params: impl rusqlite::Params) -> Result<Vec<Pending>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT href, list, uid, etag, ics, edits, deleted FROM tasks
             WHERE {fits} AND (etag IS NULL OR edits != '[]' OR deleted = 1)
             ORDER BY deleted DESC, rowid"
        ))?;
        let rows = stmt.query_map(params, |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, bool>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (href, list, uid, etag, ics, edits, deleted) = row?;
            let sent_edits = serde_json::from_str::<Vec<Edit>>(&edits)
                .map(|e| e.len())
                .unwrap_or(0);
            let op = if deleted {
                Op::Delete
            } else if etag.is_none() {
                Op::Create
            } else {
                Op::Update
            };
            out.push(Pending {
                href,
                list,
                uid,
                etag,
                op,
                body: ics,
                sent_edits,
            });
        }
        Ok(out)
    }

    /// A new file is about to be sent. Until its upload is answered and a
    /// listing then has its list, nobody here knows whether it is there.
    pub fn uploading(&self, href: &str) -> Result<()> {
        self.conn
            .execute("INSERT OR IGNORE INTO uploads VALUES (?1)", [href])?;
        Ok(())
    }

    /// The server did not take the file.
    pub fn not_uploaded(&self, href: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM uploads WHERE href = ?1", [href])?;
        Ok(())
    }

    /// Whether an upload of the file went out that was not answered.
    pub fn may_have_arrived(&self, p: &Pending) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT 1 FROM uploads WHERE href = ?1")?;
        Ok(p.etag.is_none() && stmt.exists([&p.href])?)
    }

    /// A create or update went through: `server` is now the base, and any
    /// edits made while it was in flight stay queued on top of it. That goes
    /// for the row the task was moved to in that time as well.
    pub fn pushed(
        &mut self,
        p: &Pending,
        etag: &str,
        server: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let sent = self.waiting("href = ?1", [&p.href])?;
        let moved = self.moved_to(&p.href, &p.uid)?;
        let mut rows = Vec::new();
        for Waiting { href, edits, .. } in sent.into_iter().chain(moved) {
            let remaining: Vec<Edit> = edits.into_iter().skip(p.sent_edits).collect();
            let mut ical = Ical::parse(server);
            task::apply(&mut ical, &remaining, now, self.zone)?;
            let task = Task::from_ical(&ical)
                .ok_or_else(|| StoreError::Corrupt(format!("{href} is not a task")))?;
            let edits = serde_json::to_string(&remaining).expect("serialize");
            rows.push((href, edits, ical.to_string(), task));
        }
        let tx = self.conn.transaction()?;
        for (href, edits, ics, task) in rows {
            tx.execute(
                "UPDATE tasks SET base = ?2, edits = ?3, ics = ?4 WHERE href = ?1",
                params![href, server, edits, ics],
            )?;
            write_derived(&tx, &href, &task, self.zone)?;
        }
        tx.execute(
            "UPDATE tasks SET etag = ?2 WHERE href = ?1",
            params![p.href, etag],
        )?;
        tx.commit()?;
        Ok(())
    }

    // -- local changes -------------------------------------------------------

    pub fn create(&mut self, list: &str, edits: &[Edit], now: DateTime<Utc>) -> Result<Row> {
        let l = self.find_list(list)?;
        if !l.writable {
            return Err(StoreError::ReadOnly(l.name));
        }
        let uid = uuid::Uuid::new_v4().to_string();
        let mut ical = task::new_ical(&uid, now);
        task::apply(&mut ical, edits, now, self.zone)?;
        // Not kept as edits: a file of this UID on the server proves that
        // they arrived, whatever it says by now.
        self.insert_new(&l.href, &ical)
    }

    pub fn edit(&mut self, href: &str, edits: &[Edit], now: DateTime<Utc>) -> Result<Row> {
        let edited = self.edited(href, edits, now)?;
        let tx = self.conn.transaction()?;
        write_edited(&tx, href, &edited, self.zone)?;
        tx.commit()?;
        self.get(href)?
            .ok_or_else(|| StoreError::NotFound(href.to_string()))
    }

    /// What `edits` make of a task, not yet written.
    fn edited(&self, href: &str, edits: &[Edit], now: DateTime<Utc>) -> Result<Edited> {
        let (list, ics, stored): (String, String, String) = self
            .conn
            .query_row(
                "SELECT list, ics, edits FROM tasks WHERE href = ?1 AND deleted = 0",
                [href],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(href.to_string()))?;
        if let Some(l) = self.lists()?.into_iter().find(|l| l.href == list)
            && !l.writable
        {
            return Err(StoreError::ReadOnly(l.name));
        }
        edited(list, &ics, &stored, edits, now, self.zone)
    }

    /// Complete a task. A repeating one moves on to its next occurrence and,
    /// as iOS does, leaves a completed copy of this one behind.
    pub fn complete(&mut self, href: &str, at: DateTime<Utc>) -> Result<Row> {
        let before = self
            .ics(href)?
            .ok_or_else(|| StoreError::NotFound(href.to_string()))?;
        let before = Ical::parse(&before);
        let edited = self.edited(href, &[Edit::Complete(at)], at)?;
        let copy = match task::completed_copy(&before, at) {
            Some(copy) if edited.task.is_open() => Some(self.unsent(&edited.list, &copy)?),
            _ => None,
        };
        let tx = self.conn.transaction()?;
        write_edited(&tx, href, &edited, self.zone)?;
        if let Some(copy) = &copy {
            insert_unsent(&tx, copy, self.zone)?;
        }
        tx.commit()?;
        self.get(href)?
            .ok_or_else(|| StoreError::NotFound(href.to_string()))
    }

    /// A copy of a task as a new one in the same list (see `task::duplicate`).
    pub fn duplicate(&mut self, href: &str, now: DateTime<Utc>) -> Result<Row> {
        let row = self
            .get(href)?
            .ok_or_else(|| StoreError::NotFound(href.to_string()))?;
        let list = self
            .lists()?
            .into_iter()
            .find(|l| l.href == row.list)
            .ok_or_else(|| StoreError::NoList(row.list.clone()))?;
        if !list.writable {
            return Err(StoreError::ReadOnly(list.name));
        }
        let ics = self
            .ics(href)?
            .ok_or_else(|| StoreError::NotFound(href.to_string()))?;
        let copy = task::duplicate(&Ical::parse(&ics), now)
            .ok_or_else(|| StoreError::Corrupt(format!("{href} is not a task")))?;
        self.insert_new(&row.list, &copy)
    }

    /// A whole object, new to the server.
    fn insert_new(&mut self, list: &str, ical: &Ical) -> Result<Row> {
        let new = self.unsent(list, ical)?;
        let tx = self.conn.transaction()?;
        insert_unsent(&tx, &new, self.zone)?;
        tx.commit()?;
        self.get(&new.href)?.ok_or(StoreError::NotFound(new.href))
    }

    /// An object as a new task of a list, with a file name of its own, not
    /// yet written.
    fn unsent(&self, list: &str, ical: &Ical) -> Result<Unsent> {
        let task = Task::from_ical(ical).ok_or_else(|| StoreError::Corrupt("not a task".into()))?;
        Ok(Unsent {
            href: free_name(list, &task.uid, |name| self.has_row(name))?,
            list: list.to_string(),
            task,
            base: ical.to_string(),
            edits: "[]".into(),
            ics: ical.to_string(),
        })
    }

    /// Whether a file name is taken, by a deleted task too: its row keeps the
    /// name until the server knows, and is not revived for a task that comes
    /// back, since its delete may be on the way already and would take the
    /// revived task along.
    pub fn has_row(&self, href: &str) -> Result<bool> {
        has_row(&self.conn, href)
    }

    /// Mark a task as deleted; its row goes once the server knows. That
    /// holds for one without an etag too: its upload may be under way, or
    /// have arrived with its answer lost.
    pub fn delete(&mut self, href: &str) -> Result<()> {
        mark_deleted(&self.conn, href)
    }

    /// Delete the completed tasks of one list, or of every list that can be
    /// written to. Returns how many.
    pub fn delete_completed(&mut self, list: Option<&str>) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE tasks SET deleted = 1
             WHERE deleted = 0 AND status IN ('completed', 'cancelled')
               AND (?1 IS NULL OR list = ?1) AND list IN (SELECT href FROM lists WHERE writable = 1)",
            params![list],
        )?)
    }

    /// Open and completed tasks in each list: href → (open, completed).
    pub fn counts(&self) -> Result<HashMap<String, (usize, usize)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT list, SUM(status IN ('needs-action', 'in-process')),
               SUM(status IN ('completed', 'cancelled'))
             FROM tasks WHERE deleted = 0 GROUP BY list",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (r.get::<_, i64>(1)? as usize, r.get::<_, i64>(2)? as usize),
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Move to another list: a new resource there with the same UID, and a
    /// delete here. CalDAV has MOVE, but not every client copes with it. The
    /// new row keeps apart what was edited here since the server's copy, so
    /// that it can still take what another client changed on the old one.
    pub fn move_to(&mut self, href: &str, list: &str) -> Result<Row> {
        let target = self.find_list(list)?;
        let row = self
            .get(href)?
            .ok_or_else(|| StoreError::NotFound(href.to_string()))?;
        if row.list == target.href {
            return Ok(row);
        }
        if !target.writable {
            return Err(StoreError::ReadOnly(target.name));
        }
        let (base, edits, ics): (String, String, String) = self.conn.query_row(
            "SELECT base, edits, ics FROM tasks WHERE href = ?1",
            [href],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let moved = Unsent {
            base,
            edits,
            ..self.unsent(&target.href, &Ical::parse(&ics))?
        };
        let tx = self.conn.transaction()?;
        insert_unsent(&tx, &moved, self.zone)?;
        mark_deleted(&tx, href)?;
        hand_over_reminders(&tx, href, &moved.href)?;
        // What waits elsewhere for a task that the phone moved finds it also
        // when he has moved it on.
        tx.execute(
            "INSERT OR REPLACE INTO arrived SELECT ?2, at FROM arrived WHERE href = ?1",
            [href, &moved.href],
        )?;
        tx.commit()?;
        self.get(&moved.href)?
            .ok_or(StoreError::NotFound(moved.href))
    }

    pub fn get(&self, href: &str) -> Result<Option<Row>> {
        let sql = format!("SELECT {TASK_COLS} FROM tasks WHERE href = ?1 AND deleted = 0");
        self.conn
            .query_row(&sql, [href], row_from_sql)
            .optional()?
            .map(to_row)
            .transpose()
    }

    pub fn ics(&self, href: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT ics FROM tasks WHERE href = ?1", [href], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// A task by href, full UID, or unambiguous UID prefix (any case).
    pub fn find(&self, id: &str) -> Result<Row> {
        let id = id.trim();
        if id.is_empty() {
            return Err(StoreError::NotFound(id.to_string()));
        }
        if let Some(row) = self.get(id)? {
            return Ok(row);
        }
        let sql =
            format!("SELECT {TASK_COLS} FROM tasks WHERE deleted = 0 AND lower(uid) = lower(?1)");
        if let Some(row) = self.conn.query_row(&sql, [id], row_from_sql).optional()? {
            return to_row(row);
        }
        let sql = format!(
            "SELECT {TASK_COLS} FROM tasks WHERE deleted = 0 AND substr(lower(uid), 1, length(?1)) = lower(?1) LIMIT 50"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows: Vec<_> = stmt
            .query_map([id], row_from_sql)?
            .collect::<rusqlite::Result<_>>()?;
        match rows.len() {
            0 => Err(StoreError::NotFound(id.to_string())),
            1 => to_row(rows.into_iter().next().expect("one")),
            n => Err(StoreError::Ambiguous(id.to_string(), n)),
        }
    }

    /// The task that was filed with this source, also when it was rescued
    /// since (`api::rescued_source`).
    pub fn by_source(&self, source: &str) -> Result<Option<Row>> {
        let sql = format!(
            "SELECT {TASK_COLS} FROM tasks WHERE deleted = 0 AND source IN (?1, ?2) LIMIT 1"
        );
        let rescued = rescued_source(Some(source));
        self.conn
            .query_row(&sql, params![source, rescued], row_from_sql)
            .optional()?
            .map(to_row)
            .transpose()
    }

    pub fn query(&self, q: &Query, today: NaiveDate) -> Result<Vec<Row>> {
        let today = today.format("%Y-%m-%d").to_string();
        let mut sql = format!("SELECT {TASK_COLS} FROM tasks WHERE deleted = 0");
        let open = "status IN ('needs-action', 'in-process')";
        match q.view {
            View::Today => sql.push_str(&format!(" AND {open} AND due_date <= ?1")),
            View::Upcoming => sql.push_str(&format!(" AND {open} AND due_date > ?1")),
            View::Open => sql.push_str(&format!(" AND {open} AND ?1 IS NOT NULL")),
            View::Completed => {
                sql.push_str(" AND status IN ('completed', 'cancelled') AND ?1 IS NOT NULL")
            }
        }
        sql.push_str(" AND (?2 IS NULL OR list = ?2)");
        sql.push_str(" AND (?3 IS NULL OR summary LIKE '%' || ?3 || '%' ESCAPE '\\' OR description LIKE '%' || ?3 || '%' ESCAPE '\\')");
        sql.push_str(match q.view {
            View::Completed => " ORDER BY completed_at DESC",
            _ => {
                " ORDER BY due_date IS NULL, due_date, due_timed = 0, due_at,
                   CASE WHEN priority BETWEEN 1 AND 9 THEN priority ELSE 10 END,
                   sort_order IS NULL, sort_order, created_at"
            }
        });
        sql.push_str(" LIMIT ?4");
        let list = match &q.list {
            Some(l) => Some(self.find_list(l)?.href),
            None => None,
        };
        let text = q.text.as_ref().map(|t| {
            t.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        });
        let limit = q.limit.unwrap_or(match q.view {
            View::Completed => 200,
            _ => 10_000,
        });
        let mut stmt = self.conn.prepare(&sql)?;
        let rows: Vec<_> = stmt
            .query_map(params![today, list, text, i64::from(limit)], row_from_sql)?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(to_row).collect()
    }

    pub fn uids(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT uid FROM tasks WHERE deleted = 0")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Open tasks with at least one location alarm.
    pub fn with_location_alarms(&self) -> Result<Vec<Row>> {
        let sql = format!(
            "SELECT {TASK_COLS} FROM tasks WHERE deleted = 0 AND status IN ('needs-action', 'in-process')
             AND json LIKE '%\"location_alarms\":%'"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows: Vec<_> = stmt
            .query_map([], row_from_sql)?
            .collect::<rusqlite::Result<_>>()?;
        let rows = rows.into_iter().map(to_row).collect::<Result<Vec<Row>>>()?;
        Ok(rows
            .into_iter()
            .filter(|r| !r.task.location_alarms.is_empty())
            .collect())
    }

    /// Open tasks with at least one alarm.
    pub fn with_alarms(&self) -> Result<Vec<Row>> {
        let sql = format!(
            "SELECT {TASK_COLS} FROM tasks WHERE deleted = 0 AND status IN ('needs-action', 'in-process')
             AND json LIKE '%\"alarms\":%'"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows: Vec<_> = stmt
            .query_map([], row_from_sql)?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(to_row).collect()
    }

    pub fn fired(&self, href: &str, at: DateTime<Utc>) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM fired WHERE href = ?1 AND at = ?2",
                params![href, at.timestamp()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn mark_fired(&self, href: &str, at: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO fired(href, at) VALUES (?1, ?2)",
            params![href, at.timestamp()],
        )?;
        Ok(())
    }

    pub fn prune_fired(&self, before: DateTime<Utc>) -> Result<()> {
        self.conn
            .execute("DELETE FROM fired WHERE at < ?1", [before.timestamp()])?;
        Ok(())
    }

    pub fn snooze(&self, href: &str, until: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO snoozed(href, until) VALUES (?1, ?2) ON CONFLICT(href) DO UPDATE SET until = excluded.until",
            params![href, until.timestamp()],
        )?;
        Ok(())
    }

    pub fn unsnooze(&self, href: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM snoozed WHERE href = ?1", [href])?;
        Ok(())
    }

    /// Forget a snooze that has rung, unless the task was snoozed again
    /// since: that one is still waiting.
    pub fn unsnooze_at(&self, href: &str, until: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "DELETE FROM snoozed WHERE href = ?1 AND until = ?2",
            params![href, until.timestamp()],
        )?;
        Ok(())
    }

    pub fn snoozed(&self) -> Result<Vec<(String, DateTime<Utc>)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT href, until FROM snoozed")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows
            .filter_map(|r| r.ok())
            .filter_map(|(h, t)| DateTime::from_timestamp(t, 0).map(|t| (h, t)))
            .collect())
    }

    // -- GitHub repos ---------------------------------------------------------

    /// (repo, list href) of every linked repo.
    pub fn gh_links(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT repo, list FROM gh_links ORDER BY repo")?;
        Ok(stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Every link with what is known about its repo.
    pub fn gh_link_rows(&self) -> Result<Vec<GhLinkRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, list, repo_id, archived, follow_from, follow_at FROM gh_links ORDER BY repo",
        )?;
        Ok(stmt
            .query_map([], |r| {
                Ok(GhLinkRow {
                    repo: r.get(0)?,
                    list: r.get(1)?,
                    repo_id: r
                        .get::<_, Option<i64>>(2)?
                        .and_then(|n| u64::try_from(n).ok()),
                    archived: r.get(3)?,
                    follow_from: r.get(4)?,
                    follow_at: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Tie a repo to a list, one repo per list. Tied to another list
    /// before, the repo's pairs go: they name that list's tasks. A link
    /// made anew starts without an id, which is learned on the next look.
    pub fn gh_link(&self, repo: &str, list: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM gh_links WHERE (repo = ?1 OR list = ?2) AND NOT (repo = ?1 AND list = ?2)",
            [repo, list],
        )?;
        self.conn.execute(
            "INSERT OR IGNORE INTO gh_links(repo, list) VALUES (?1, ?2)",
            [repo, list],
        )?;
        Ok(())
    }

    /// Remember the repo's id, once. Nothing is written, and this says so,
    /// when the link already has an id (it is never overwritten: that is
    /// what makes it the identity) or another link has this one.
    pub fn gh_learn_id(&self, repo: &str, id: u64) -> Result<bool> {
        // SQLite integers are signed; a GitHub id is nowhere near the end.
        let id = i64::try_from(id).map_err(|_| StoreError::Corrupt(format!("repo id {id}")))?;
        Ok(self.conn.execute(
            "UPDATE gh_links SET repo_id = ?2
             WHERE repo = ?1 AND repo_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM gh_links WHERE repo_id = ?2)",
            params![repo, id],
        )? > 0)
    }

    /// Record whether the repo is archived or disabled as of `at`. Seen so
    /// again, it keeps the time it was first seen; seen live, it is 0.
    pub fn gh_set_archived(&self, repo: &str, archived: bool, at: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "UPDATE gh_links SET archived = CASE
                 WHEN NOT ?2 THEN 0
                 WHEN archived > 0 THEN archived
                 ELSE ?3 END
             WHERE repo = ?1",
            params![repo, archived, at.timestamp().max(1)],
        )?;
        Ok(())
    }

    /// The repo is called `new` now: its link and pairs move with it and
    /// nothing is paired again. Its id and archived baseline stay, since
    /// they are the repo's, not the name's. In the same transaction,
    /// `follow_at` marks the list as having a rename to follow (from `old`,
    /// when). A second rename before the first was followed keeps the first
    /// `old`, since that is the name the list can still be called for, and
    /// takes the newer time, since that is the latest word of the repo.
    /// `log` is written. Fails, changing nothing, when `new` is linked.
    /// Returns whether there was a link to move.
    pub fn gh_rename(
        &self,
        old: &str,
        new: &str,
        follow_at: Option<DateTime<Utc>>,
        log: Option<&NewLog>,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        // The pairs name the link by repo, and move with it.
        tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;
        let moved = tx.execute("UPDATE gh_links SET repo = ?2 WHERE repo = ?1", [old, new])? > 0;
        tx.execute("UPDATE gh_pairs SET repo = ?2 WHERE repo = ?1", [old, new])?;
        if moved {
            if let Some(at) = follow_at {
                tx.execute(
                    "UPDATE gh_links SET follow_from = COALESCE(follow_from, ?2), follow_at = ?3
                     WHERE repo = ?1",
                    params![new, old, at.timestamp()],
                )?;
            }
            if let Some(row) = log {
                insert_log(&tx, row)?;
            }
        }
        tx.commit()?;
        Ok(moved)
    }

    /// The list has followed the rename, or will not: forget the marker.
    pub fn gh_clear_follow(&self, repo: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE gh_links SET follow_from = NULL, follow_at = NULL WHERE repo = ?1",
            [repo],
        )?;
        Ok(())
    }

    /// The list's wait for the repo's new name is over: the log says how and
    /// the marker goes, in one transaction. Apart, a crash between the two
    /// leaves a marker that is judged again against a list already done,
    /// and told as a second decision.
    pub fn gh_end_follow(&self, repo: &str, ended: Ended<'_>) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        match ended {
            Ended::Row { id, kind, text } => {
                tx.execute(
                    "UPDATE gh_log SET kind = ?2, text = ?3 WHERE id = ?1",
                    params![id, kind, text],
                )?;
            }
            Ended::New(row) => {
                insert_log(&tx, &row)?;
            }
        }
        tx.execute(
            "UPDATE gh_links SET follow_from = NULL, follow_at = NULL WHERE repo = ?1",
            [repo],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn gh_unlink(&self, repo: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM gh_links WHERE repo = ?1", [repo])?
            > 0)
    }

    // -- the decision log: no foreign key, so it outlives an unlink --------

    /// Write a row, which may push out an old one (`GH_LOG_KEEP`). Its id.
    pub fn gh_log_add(&self, row: &NewLog) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        let id = insert_log(&tx, row)?;
        tx.commit()?;
        Ok(id)
    }

    /// The newest rows first, of one repo or all.
    pub fn gh_log_recent(&self, repo: Option<&str>, limit: u32) -> Result<Vec<LogRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, at, repo, list, kind, text, data, by FROM gh_log
             WHERE ?1 IS NULL OR repo = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        Ok(stmt
            .query_map(params![repo, limit], |r| {
                Ok(LogRow {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    repo: r.get(2)?,
                    list: r.get(3)?,
                    kind: r.get(4)?,
                    text: r.get(5)?,
                    data: r.get(6)?,
                    by: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Write down a text that a task is about to lose; the id of its row.
    pub fn log_replaced(&self, list: &str, old: &Replaced, text: &str, by: &str) -> Result<i64> {
        let (kind, data) = old.kept_as();
        self.gh_log_add(&NewLog {
            at: Utc::now(),
            repo: "",
            list: Some(list),
            kind,
            text,
            data: Some(&data),
            by,
        })
    }

    /// The id of the log's newest row, 0 when it has none.
    pub fn log_end(&self) -> Result<i64> {
        let newest = "SELECT COALESCE(MAX(id), 0) FROM gh_log";
        Ok(self.conn.query_row(newest, [], |r| r.get(0))?)
    }

    /// The texts that syncs replaced since the log ended at `end`, with their
    /// rows, oldest first.
    pub fn replaced_since(&self, end: i64) -> Result<Vec<(i64, Replaced)>> {
        if self.log_end()? <= end {
            return Ok(Vec::new());
        }
        let mut rows = self.gh_log_recent(Some(""), GH_LOG_ALL)?;
        rows.retain(|r| r.id > end && r.by == "auto");
        rows.reverse();
        let texts = rows.iter().filter_map(|r| Some((r.id, Replaced::of(r)?)));
        Ok(texts.collect())
    }

    /// Change what a row says it is, e.g. an intent (`list-renaming`) that
    /// has been carried out (`list-renamed`). Whether the row was there.
    pub fn gh_log_retag(&self, id: i64, kind: &str, text: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE gh_log SET kind = ?2, text = ?3 WHERE id = ?1",
            params![id, kind, text],
        )? > 0)
    }

    /// Every task of a list, open and completed, in the order they were
    /// made: the GitHub sync pairs issues with both.
    pub fn list_tasks(&self, list: &str) -> Result<Vec<Row>> {
        let sql = format!(
            "SELECT {TASK_COLS} FROM tasks WHERE list = ?1 AND deleted = 0
             ORDER BY created_at, href"
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows: Vec<_> = stmt
            .query_map([list], row_from_sql)?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(to_row).collect()
    }

    pub fn gh_pairs(&self, repo: &str) -> Result<Vec<Pair>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT number, uid, title, open, body, priority FROM gh_pairs WHERE repo = ?1 ORDER BY number",
        )?;
        Ok(stmt
            .query_map([repo], |r| {
                Ok(Pair {
                    number: r.get(0)?,
                    uid: r.get(1)?,
                    title: r.get(2)?,
                    open: r.get(3)?,
                    body: r.get(4)?,
                    priority: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Pair an issue with a task, or remember what a pair agreed on now.
    pub fn gh_pair(&self, repo: &str, p: &Pair) -> Result<()> {
        self.conn.execute(
            "INSERT INTO gh_pairs(repo, number, uid, title, open, body, priority)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(repo, number) DO UPDATE SET uid = excluded.uid, title = excluded.title,
               open = excluded.open, body = excluded.body, priority = excluded.priority",
            params![repo, p.number, p.uid, p.title, p.open, p.body, p.priority],
        )?;
        Ok(())
    }

    /// GitHub is about to be asked for this: remember it until
    /// `gh_answered`, across a restart too. A task has one request at a time.
    pub fn gh_send(&self, repo: &str, sent: &Sent) -> Result<()> {
        let json = serde_json::to_string(sent).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        self.conn.execute(
            "INSERT OR REPLACE INTO gh_sent(repo, uid, request) VALUES (?1, ?2, ?3)",
            params![repo, sent.uid(), json],
        )?;
        Ok(())
    }

    /// What GitHub was asked for and has not answered. A request that cannot
    /// be read is left out: a pass does without it, and must not stop at it.
    pub fn gh_sent(&self, repo: &str) -> Result<Vec<Sent>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT request FROM gh_sent WHERE repo = ?1 ORDER BY uid")?;
        let rows: Vec<String> = stmt
            .query_map([repo], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows
            .iter()
            .filter_map(|json| serde_json::from_str(json).ok())
            .collect())
    }

    /// What became of the request about this task is known: forget it.
    pub fn gh_answered(&self, repo: &str, uid: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM gh_sent WHERE repo = ?1 AND uid = ?2",
            [repo, uid],
        )?;
        Ok(())
    }

    pub fn gh_unpair(&self, repo: &str, number: u32) -> Result<()> {
        self.conn.execute(
            "DELETE FROM gh_pairs WHERE repo = ?1 AND number = ?2",
            params![repo, number],
        )?;
        Ok(())
    }

    // --- time blocks (asst track) ---

    pub fn blocks_between(&self, start_ms: i64, end_ms: i64) -> Result<Vec<Block>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, task_uid, start, end, label, detail, composition, planned, source, created_at
             FROM blocks WHERE start < ?2 AND end > ?1 ORDER BY start",
        )?;
        let rows = stmt.query_map(params![start_ms, end_ms], |r| {
            Ok(Block {
                id: Some(r.get(0)?),
                task_uid: r.get(1)?,
                start: r.get(2)?,
                end: r.get(3)?,
                label: r.get(4)?,
                detail: r.get(5)?,
                composition: r.get(6)?,
                planned: r.get::<_, i64>(7)? != 0,
                source: r.get(8)?,
                created_at: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The labels of the actual blocks (`planned = 0`) of the database at
    /// `path`, longest first, for a tool that only reads them. The file is
    /// opened read-only and as it is: nothing is migrated, backed up or
    /// written, so this is safe beside an asstd of any version, and a
    /// database that has no blocks (or no file) has no labels.
    pub fn label_totals(path: &Path) -> Result<Vec<LabelTotal>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let has_blocks: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'blocks'",
            [],
            |r| r.get(0),
        )?;
        if has_blocks == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT label, COUNT(*), SUM(end - start) / 1000 FROM blocks
             WHERE planned = 0 AND label IS NOT NULL
             GROUP BY label ORDER BY SUM(end - start) DESC, label",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(LabelTotal {
                label: r.get(0)?,
                blocks: r.get::<_, i64>(1)?.try_into().unwrap_or(0),
                seconds: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Drop actual blocks overlapping [start, end) and insert `rows`.
    /// Window replace: late AFK data can move boundaries.
    pub fn replace_actual_blocks(
        &mut self,
        start_ms: i64,
        end_ms: i64,
        rows: &[Block],
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM blocks WHERE planned = 0 AND start < ?2 AND end > ?1",
            params![start_ms, end_ms],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO blocks(task_uid, start, end, label, detail, composition, planned, source, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8)
                 ON CONFLICT(source) DO UPDATE SET
                   task_uid = excluded.task_uid,
                   start = excluded.start,
                   end = excluded.end,
                   label = excluded.label,
                   detail = excluded.detail,
                   composition = excluded.composition,
                   created_at = excluded.created_at",
            )?;
            for b in rows {
                stmt.execute(params![
                    b.task_uid,
                    b.start,
                    b.end,
                    b.label,
                    b.detail,
                    b.composition,
                    b.source,
                    b.created_at
                ])?;
            }
        }
        tx.commit()?;
        Ok(rows.len())
    }

    pub fn delete_blocks_by_source_prefix(&self, prefix: &str) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM blocks WHERE source LIKE ?1",
            params![format!("{prefix}%")],
        )?)
    }
}

/// One occurrence of a stored event, as the window draws it.
fn event_view(href: &str, calendar: &ListRow, event: &Event, o: Occurrence) -> EventView {
    EventView {
        href: href.to_string(),
        calendar: calendar.href.clone(),
        calendar_name: calendar.name.clone(),
        color: calendar.color.clone(),
        summary: event.summary.clone(),
        location: event.location.clone(),
        all_day: o.all_day,
        start: o.start,
        end: o.end,
    }
}

/// A list by href, exact name, or unambiguous name prefix (any case).
fn named<'a>(lists: &'a [ListRow], key: &str) -> Option<&'a ListRow> {
    if let Some(l) = lists
        .iter()
        .find(|l| l.href == key || l.name.eq_ignore_ascii_case(key))
    {
        return Some(l);
    }
    let lower = key.to_lowercase();
    let mut matches = lists
        .iter()
        .filter(|l| l.name.to_lowercase().starts_with(&lower));
    matches.next().filter(|_| matches.next().is_none())
}

/// The list that a task goes to when none is named (`Store::inbox`).
fn inbox_of(lists: &[ListRow], name: Option<&str>) -> Option<String> {
    let writable = || lists.iter().filter(|l| l.writable);
    name.and_then(|name| named(lists, name))
        .or_else(|| writable().find(|l| l.name.eq_ignore_ascii_case("inbox")))
        .or_else(|| writable().next())
        .map(|l| l.href.clone())
}

/// Give a row another server copy with its edits on top. The rows that the
/// task was moved through on the way there get that copy too, since it is by
/// this that a changed file finds the row its task is in now (`moved_to`).
fn write_base(conn: &Connection, href: &str, base: &str, edits: &str, ics: &str) -> Result<()> {
    conn.execute(
        "UPDATE tasks SET base = ?2 FROM tasks AS now
         WHERE now.href = ?1 AND tasks.uid = now.uid AND tasks.base = now.base
           AND tasks.deleted = 1",
        [href, base],
    )?;
    conn.execute(
        "UPDATE tasks SET base = ?2, edits = ?3, ics = ?4, deleted = 0 WHERE href = ?1",
        params![href, base, edits, ics],
    )?;
    Ok(())
}

fn forget_row(conn: &Connection, href: &str) -> Result<()> {
    for table in ["tasks", "fired", "snoozed", "uploads", "arrived"] {
        conn.execute(&format!("DELETE FROM {table} WHERE href = ?1"), [href])?;
    }
    Ok(())
}

fn has_row(conn: &Connection, href: &str) -> Result<bool> {
    let mut stmt = conn.prepare_cached("SELECT 1 FROM tasks WHERE href = ?1")?;
    Ok(stmt.exists([href])?)
}

/// The href and UID of the tasks in a list that is gone which nobody has seen
/// there.
fn unseen_in(conn: &Connection, list: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT href, uid FROM tasks
         WHERE list = ?1 AND deleted = 0 AND etag IS NULL ORDER BY rowid",
    )?;
    let rows = stmt.query_map([list], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Put unsent tasks (href and UID) in another list, which he did not choose
/// for them and may have linked to a public repo: their stamps keep them off
/// it (`api::rescued_source`).
fn move_unsent(
    conn: &Connection,
    tasks: &[(String, String)],
    list: &str,
    now: DateTime<Utc>,
    zone: Tz,
) -> Result<()> {
    for (href, uid) in tasks {
        let to = free_name(list, uid, |name| has_row(conn, name))?;
        conn.execute(
            "UPDATE tasks SET href = ?2, list = ?3 WHERE href = ?1",
            [href, &to, list],
        )?;
        conn.execute(
            "UPDATE OR REPLACE arrived SET href = ?2 WHERE href = ?1",
            [href, &to],
        )?;
        hand_over_reminders(conn, href, &to)?;
        let (ics, stored, source): (String, String, Option<String>) = conn.query_row(
            "SELECT ics, edits, source FROM tasks WHERE href = ?1",
            [&to],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if let Some(stamp) = rescued_source(source.as_deref()) {
            let stamp = [Edit::Source(Some(stamp))];
            let held = edited(list.to_string(), &ics, &stored, &stamp, now, zone)?;
            write_edited(conn, &to, &held, zone)?;
        }
        log::warn!("the list of {href} was deleted elsewhere before it was there: now {to}");
    }
    Ok(())
}

/// A list's row and everything hanging off it. Returns whether it existed.
fn remove_list_rows(conn: &Connection, href: &str) -> Result<bool> {
    let in_list = "SELECT href FROM tasks WHERE list = ?1";
    for table in ["fired", "snoozed", "uploads", "arrived"] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE href IN ({in_list})"),
            [href],
        )?;
    }
    conn.execute("DELETE FROM tasks WHERE list = ?1", [href])?;
    conn.execute("DELETE FROM gh_links WHERE list = ?1", [href])?;
    conn.execute(
        "DELETE FROM meta WHERE key IN ('full-sync:' || ?1, 'unread:' || ?1)",
        [href],
    )?;
    Ok(conn.execute("DELETE FROM lists WHERE href = ?1", [href])? > 0)
}

/// The edits of a row that the server may not have, and the copy they were
/// made on.
struct Waiting {
    href: String,
    base: String,
    edits: Vec<Edit>,
}

/// What a row holds once the server has another copy.
struct Rebased {
    edits: String,
    ics: String,
    task: Task,
    /// The server's texts that the edits replace.
    lost: Vec<Replaced>,
}

/// The title and notes on the server that the edits in `waiting` replace,
/// making the task `shown`, though whoever made those edits had not seen
/// them: the copy they were made on has another. A text that was typed here
/// is not one of these. It got there with an upload whose answer was lost.
fn unseen_texts(waiting: &[Waiting], server: &Task, shown: &Task) -> Vec<Replaced> {
    // A server may add a trailing blank or write the line ends its own way.
    let same = |a: &str, b: &str| plain_lines(a).trim_end() == plain_lines(b).trim_end();
    let mut lost = Vec::new();
    for field in [TextField::Title, TextField::Notes] {
        let there = field.of(server);
        if there.trim().is_empty() || same(there, field.of(shown)) {
            continue;
        }
        let typed = |w: &Waiting| -> Vec<String> {
            let texts = w.edits.iter().filter_map(|e| field.set_by(e));
            texts.map(str::to_string).collect()
        };
        let unseen = |w: &Waiting| {
            let base = Task::from_ical(&Ical::parse(&w.base));
            !typed(w).is_empty() && base.is_some_and(|b| !same(there, field.of(&b)))
        };
        let from_here = waiting.iter().flat_map(typed).any(|t| same(&t, there));
        if !from_here && waiting.iter().any(unseen) {
            lost.push(Replaced {
                field,
                uid: server.uid.clone(),
                text: there.to_string(),
            });
        }
    }
    lost
}

/// Write the texts that `task` in `list` loses to the log, from where they
/// can be put back (#83).
fn keep_texts(
    conn: &Connection,
    list: &str,
    task: &Task,
    lost: &[Replaced],
    now: DateTime<Utc>,
) -> Result<()> {
    for old in lost {
        let (kind, data) = old.kept_as();
        let text = match old.field {
            TextField::Title => format!(
                "the title {:?}, changed elsewhere, gave way to {:?} from here",
                old.text, task.summary
            ),
            TextField::Notes => format!(
                "the notes of {:?}, changed elsewhere, gave way to those from here",
                task.summary
            ),
        };
        insert_log(
            conn,
            &NewLog {
                at: now,
                repo: "",
                list: Some(list),
                kind,
                text: &text,
                data: Some(&data),
                by: "auto",
            },
        )?;
    }
    Ok(())
}

/// A task as an edit leaves it: its row's list, and what the row will hold.
struct Edited {
    list: String,
    task: Task,
    edits: String,
    ics: String,
}

/// What `edits` make of a row with this list, object and unsent edits.
fn edited(
    list: String,
    ics: &str,
    stored: &str,
    edits: &[Edit],
    now: DateTime<Utc>,
    zone: Tz,
) -> Result<Edited> {
    let mut ical = Ical::parse(ics);
    task::apply(&mut ical, edits, now, zone)?;
    let task = Task::from_ical(&ical).ok_or_else(|| StoreError::Corrupt("not a task".into()))?;
    let mut all: Vec<Edit> =
        serde_json::from_str(stored).map_err(|e| StoreError::Corrupt(e.to_string()))?;
    all.extend_from_slice(edits);
    Ok(Edited {
        list,
        task,
        edits: serde_json::to_string(&all).expect("serialize"),
        ics: ical.to_string(),
    })
}

fn write_edited(conn: &Connection, href: &str, e: &Edited, zone: Tz) -> Result<()> {
    conn.execute(
        "UPDATE tasks SET edits = ?2, ics = ?3 WHERE href = ?1",
        params![href, e.edits, e.ics],
    )?;
    write_derived(conn, href, &e.task, zone)
}

/// The row of a task the server has not seen.
struct Unsent {
    href: String,
    list: String,
    task: Task,
    base: String,
    edits: String,
    ics: String,
}

fn insert_unsent(conn: &Connection, new: &Unsent, zone: Tz) -> Result<()> {
    conn.execute(
        "INSERT INTO tasks(href, list, uid, etag, base, edits, ics, summary, status, priority, json)
         VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, '', '', 0, '{}')",
        params![new.href, new.list, new.task.uid, new.base, new.edits, new.ics],
    )?;
    write_derived(conn, &new.href, &new.task, zone)
}

fn mark_deleted(conn: &Connection, href: &str) -> Result<()> {
    match conn.execute("UPDATE tasks SET deleted = 1 WHERE href = ?1", [href])? {
        0 => Err(StoreError::NotFound(href.to_string())),
        _ => Ok(()),
    }
}

/// Which reminders of a task rang and until when it is snoozed, from the row
/// it was in to the one it is in now.
fn hand_over_reminders(conn: &Connection, from: &str, to: &str) -> Result<()> {
    for table in ["fired", "snoozed"] {
        conn.execute(
            &format!("UPDATE OR REPLACE {table} SET href = ?2 WHERE href = ?1"),
            [from, to],
        )?;
    }
    Ok(())
}

/// The first name for a new file that is not taken: `<uid>.ics`, then
/// `<uid>-2.ics` and on.
fn free_name(list: &str, uid: &str, taken: impl Fn(&str) -> Result<bool>) -> Result<String> {
    let stem = format!("{list}{}", file_safe(uid));
    let mut name = format!("{stem}.ics");
    let mut n = 1;
    while taken(&name)? {
        n += 1;
        name = format!("{stem}-{n}.ics");
    }
    Ok(name)
}

fn file_safe(uid: &str) -> String {
    uid.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Insert a log row and trim its kind to the newest `GH_LOG_KEEP`.
fn insert_log(conn: &Connection, row: &NewLog) -> Result<i64> {
    conn.execute(
        "INSERT INTO gh_log(at, repo, list, kind, text, data, by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            row.at.timestamp(),
            row.repo,
            row.list,
            row.kind,
            row.text,
            row.data,
            row.by
        ],
    )?;
    let id = conn.last_insert_rowid();
    conn.execute(
        "DELETE FROM gh_log WHERE (repo = '') = (?1 = '') AND id NOT IN
         (SELECT id FROM gh_log WHERE (repo = '') = (?1 = '') ORDER BY id DESC LIMIT ?2)",
        params![row.repo, GH_LOG_KEEP],
    )?;
    Ok(id)
}

fn write_derived(conn: &Connection, href: &str, t: &Task, zone: Tz) -> Result<()> {
    let due_at = t.due.as_ref().map(|d| d.instant(zone).timestamp());
    let due_date = t
        .due
        .as_ref()
        .map(|d| d.local_date(zone).format("%Y-%m-%d").to_string());
    conn.execute(
        "UPDATE tasks SET uid = ?2, summary = ?3, description = ?4, status = ?5, priority = ?6, due_at = ?7,
           due_date = ?8, due_timed = ?9, completed_at = ?10, source = ?11, sort_order = ?12,
           created_at = ?13, json = ?14
         WHERE href = ?1",
        params![
            href,
            t.uid,
            t.summary,
            t.description,
            t.status.as_str(),
            i64::from(t.priority),
            due_at,
            due_date,
            t.due.as_ref().map(|d| d.has_time()),
            t.completed.map(|c| c.timestamp()),
            t.source,
            t.sort_order,
            t.created.map(|c| c.timestamp()),
            serde_json::to_string(t).expect("task serializes"),
        ],
    )?;
    Ok(())
}

/// The `edits` that the server copy does not show yet. A request holds the
/// edits made before it was sent, so when its answer was lost, only the ones
/// after it still have to go. That is asked of each field by itself: another
/// client may have changed one since, and a completion must not be done again
/// because the title is another.
fn not_shown(base: &str, edits: &[Edit], server: &Task, now: DateTime<Utc>, zone: Tz) -> Vec<Edit> {
    let mut expected = Ical::parse(base);
    let mut left = Vec::new();
    for (i, edit) in edits.iter().enumerate() {
        if task::apply(&mut expected, std::slice::from_ref(edit), now, zone).is_err() {
            left.extend_from_slice(&edits[i..]);
            break;
        }
        left.push(edit.clone());
        let Some(expected) = Task::from_ical(&expected) else {
            continue;
        };
        // Every field is asked again, since a new date or a completion moves
        // the reminders too; so reminders set after one that stays, stay.
        let mut moves_reminders = false;
        left.retain(|e| {
            let sets_reminders = matches!(e, Edit::Alarms(_) | Edit::AcknowledgePast(_));
            let stays =
                !already_applied(&expected, server, e) || (moves_reminders && sets_reminders);
            moves_reminders |= stays && matches!(e, Edit::Due(_) | Edit::Complete(_));
            stays
        });
    }
    left
}

/// Does the server copy already show what this edit would do? The date, the
/// rule and the status go together, since a completion changes all three.
fn already_applied(expected: &Task, server: &Task, edit: &Edit) -> bool {
    match edit {
        Edit::Summary(_) => expected.summary == server.summary,
        Edit::Description(_) => expected.description == server.description,
        Edit::Priority(_) => expected.priority == server.priority,
        Edit::Due(_) | Edit::Rrule(_) | Edit::Complete(_) | Edit::Reopen => {
            expected.status == server.status
                && expected.due == server.due
                && expected.rrule == server.rrule
        }
        Edit::Alarms(_) => {
            let triggers = |t: &Task| {
                t.alarms
                    .iter()
                    .map(|a| a.trigger.clone())
                    .collect::<Vec<_>>()
            };
            triggers(expected) == triggers(server)
        }
        Edit::AcknowledgePast(_) => expected.alarms == server.alarms,
        Edit::LocationAlarms(_) => expected.location_alarms == server.location_alarms,
        Edit::Parent(_) => expected.parent == server.parent,
        Edit::Source(_) => expected.source == server.source,
        Edit::SortOrder(_) => expected.sort_order == server.sort_order,
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::github::Asked;
    use crate::time::{Trigger, When};

    fn ny() -> Tz {
        "America/New_York".parse().unwrap()
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 14, 16, 0, 0).unwrap()
    }

    fn list(href: &str, name: &str, token: &str) -> RemoteList {
        RemoteList {
            href: href.into(),
            name: name.into(),
            color: None,
            order: None,
            sync_token: Some(token.into()),
            ctag: None,
            writable: true,
        }
    }

    const SERVER: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//iOS 18.6//EN\r\nBEGIN:VTODO\r\n\
UID:ABC-123\r\nSUMMARY:Buy milk\r\nDUE;VALUE=DATE:20260914\r\nX-APPLE-SORT-ORDER:3\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";

    fn store() -> Store {
        let mut s = Store::in_memory(ny()).unwrap();
        s.apply_lists(&[
            list("/cal/inbox/", "Inbox", "t1"),
            list("/cal/work/", "Work", "t1"),
        ])
        .unwrap();
        s
    }

    #[test]
    fn lists_report_what_needs_a_pull() {
        let mut s = store();
        s.set_token("/cal/inbox/", Some("t1")).unwrap();
        s.set_token("/cal/work/", Some("t1")).unwrap();
        let (stale, changed) = s
            .apply_lists(&[
                list("/cal/inbox/", "Inbox", "t1"),
                list("/cal/work/", "Work", "t2"),
            ])
            .unwrap();
        assert_eq!(
            stale.iter().map(|l| l.href.as_str()).collect::<Vec<_>>(),
            vec!["/cal/work/"]
        );
        assert!(!changed);
        let (_, changed) = s
            .apply_lists(&[list("/cal/inbox/", "Inbox", "t1")])
            .unwrap();
        assert!(changed);
        assert_eq!(s.lists().unwrap().len(), 1);
        assert_eq!(s.find_list("inb").unwrap().name, "Inbox");
    }

    #[test]
    fn server_copy_then_local_edit_then_push() {
        let mut s = store();
        assert!(
            s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
                .unwrap()
        );
        assert!(s.pending().unwrap().is_empty());

        let row = s
            .edit(
                "/cal/inbox/a.ics",
                &[Edit::Summary("Buy oat milk".into())],
                now(),
            )
            .unwrap();
        assert!(row.pending);
        let pending = s.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].op, Op::Update);
        assert!(pending[0].body.contains(
            "SUMMARY:Buy oat milk\r\nDUE;VALUE=DATE:20260914\r\nX-APPLE-SORT-ORDER:3\r\n"
        ));

        // Another edit lands while the first is in flight.
        s.edit("/cal/inbox/a.ics", &[Edit::Priority(1)], now())
            .unwrap();
        s.pushed(&pending[0], "\"e2\"", &pending[0].body, now())
            .unwrap();
        let after = s.pending().unwrap();
        assert_eq!(after.len(), 1, "the priority edit is still queued");
        assert_eq!(after[0].sent_edits, 1);
        assert!(after[0].body.contains("PRIORITY:1"));
        assert_eq!(after[0].etag.as_deref(), Some("\"e2\""));
    }

    #[test]
    fn a_newer_server_copy_keeps_unsent_edits() {
        let mut s = store();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        s.edit("/cal/inbox/a.ics", &[Edit::Priority(1)], now())
            .unwrap();
        let changed_elsewhere = SERVER.replace("Buy milk", "Buy milk and eggs");
        s.put_server(
            "/cal/inbox/",
            "/cal/inbox/a.ics",
            "\"e3\"",
            &changed_elsewhere,
            now(),
        )
        .unwrap();
        let row = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert_eq!(row.task.summary, "Buy milk and eggs");
        assert_eq!(row.task.priority, 1);
        assert!(row.pending);
    }

    #[test]
    fn a_lost_response_does_not_complete_a_recurring_task_twice() {
        let mut s = store();
        let daily = SERVER.replace(
            "X-APPLE-SORT-ORDER:3\r\n",
            "X-APPLE-SORT-ORDER:3\r\nRRULE:FREQ=DAILY\r\n",
        );
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", &daily, now())
            .unwrap();
        let row = s
            .edit("/cal/inbox/a.ics", &[Edit::Complete(now())], now())
            .unwrap();
        assert_eq!(
            row.task.due,
            Some(When::Date {
                date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap()
            })
        );
        // The PUT reached the server but its answer didn't reach us; the next
        // pull brings back our own write.
        let written = s.pending().unwrap()[0].body.clone();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e2\"", &written, now())
            .unwrap();
        let row = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert!(!row.pending);
        assert_eq!(
            row.task.due,
            Some(When::Date {
                date: NaiveDate::from_ymd_opt(2026, 9, 15).unwrap()
            })
        );
    }

    /// A daily task due on the 14th, completed here, and the body that was
    /// sent for that: the answer to it never came.
    fn completed_without_an_answer() -> (Store, String) {
        let mut s = store();
        let daily = SERVER.replace(
            "X-APPLE-SORT-ORDER:3\r\n",
            "X-APPLE-SORT-ORDER:3\r\nRRULE:FREQ=DAILY\r\n",
        );
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", &daily, now())
            .unwrap();
        s.edit("/cal/inbox/a.ics", &[Edit::Complete(now())], now())
            .unwrap();
        let sent = s.pending().unwrap()[0].body.clone();
        (s, sent)
    }

    fn due_day(row: &Row) -> u32 {
        chrono::Datelike::day(&row.task.due.as_ref().unwrap().local_date(ny()))
    }

    #[test]
    fn an_edit_after_a_lost_response_does_not_repeat_the_completion_before_it() {
        let (mut s, sent) = completed_without_an_answer();
        s.edit("/cal/inbox/a.ics", &[Edit::Priority(1)], now())
            .unwrap();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e2\"", &sent, now())
            .unwrap();
        let row = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert_eq!((due_day(&row), row.task.priority), (15, 1));
        let pending = s.pending().unwrap();
        assert_eq!(pending[0].sent_edits, 1, "only the priority is unsent");
        assert!(pending[0].body.contains("PRIORITY:1"));

        // Completed once more: the next occurrence, not the one after it.
        let (mut s, sent) = completed_without_an_answer();
        s.edit("/cal/inbox/a.ics", &[Edit::Complete(now())], now())
            .unwrap();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e2\"", &sent, now())
            .unwrap();
        let row = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert_eq!(due_day(&row), 16);
        assert!(row.pending);
    }

    /// The answer was lost, and by the next pull the phone has acknowledged
    /// the reminder, or the new date itself did.
    #[test]
    fn an_acknowledged_reminder_shows_that_the_edit_arrived() {
        const HREF: &str = "/cal/inbox/a.ics";
        let on = |day| When::Date {
            date: NaiveDate::from_ymd_opt(2026, 9, day).unwrap(),
        };
        let nine = |day| Utc.with_ymd_and_hms(2026, 9, day, 13, 0, 0).unwrap();
        let daily = SERVER.replace("END:VTODO", "RRULE:FREQ=DAILY\r\nEND:VTODO");
        // It is noon on the 14th, so nine o'clock that day has gone by.
        for (day, set) in [
            (
                15,
                vec![Edit::Alarms(vec![Trigger::Absolute { at: nine(15) }])],
            ),
            (
                14,
                vec![
                    Edit::Due(Some(on(12))),
                    Edit::Alarms(vec![Trigger::Absolute { at: nine(12) }]),
                    Edit::Due(Some(on(14))),
                ],
            ),
        ] {
            let mut s = store();
            s.put_server("/cal/inbox/", HREF, "\"e1\"", &daily, now())
                .unwrap();
            s.edit(HREF, &set, now()).unwrap();
            let sent = s.pending().unwrap()[0].body.clone();
            let shown = if sent.contains("ACKNOWLEDGED:") {
                sent
            } else {
                sent.replace("END:VALARM", "ACKNOWLEDGED:20260915T130100Z\r\nEND:VALARM")
            };
            s.put_server("/cal/inbox/", HREF, "\"e2\"", &shown, now())
                .unwrap();
            let task = s.get(HREF).unwrap().unwrap().task;
            assert!(s.pending().unwrap().is_empty(), "nothing is sent again");
            assert_eq!(task.alarm_instants(ny()), [nine(day)]);
            assert!(task.unacknowledged_alarms(ny()).is_empty());
        }
    }

    #[test]
    fn an_edit_the_server_copy_does_not_show_is_never_dropped() {
        // The request never arrived, and the phone set the priority that the
        // second edit sets too: the completion before it still has to go.
        let (mut s, sent) = completed_without_an_answer();
        s.edit("/cal/inbox/a.ics", &[Edit::Priority(1)], now())
            .unwrap();
        let phone = SERVER.replace(
            "X-APPLE-SORT-ORDER:3\r\n",
            "X-APPLE-SORT-ORDER:3\r\nRRULE:FREQ=DAILY\r\nPRIORITY:1\r\n",
        );
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e2\"", &phone, now())
            .unwrap();
        let row = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert_eq!((due_day(&row), row.task.priority), (15, 1));
        assert!(row.pending);

        // It arrived, and the phone renamed the task since: both stay.
        let (mut s, _) = completed_without_an_answer();
        s.edit("/cal/inbox/a.ics", &[Edit::Priority(1)], now())
            .unwrap();
        let renamed = sent.replace("Buy milk", "Buy milk and eggs");
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e3\"", &renamed, now())
            .unwrap();
        let row = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert_eq!((due_day(&row), row.task.priority), (15, 1));
        assert_eq!(row.task.summary, "Buy milk and eggs");
    }

    #[test]
    fn create_find_query_delete() {
        let mut s = store();
        let due = When::Date {
            date: NaiveDate::from_ymd_opt(2026, 9, 13).unwrap(),
        };
        let row = s
            .create(
                "inbox",
                &[
                    Edit::Summary("Overdue thing".into()),
                    Edit::Due(Some(due)),
                    Edit::Source(Some("steno:x/1".into())),
                ],
                now(),
            )
            .unwrap();
        s.create("work", &[Edit::Summary("Someday".into())], now())
            .unwrap();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();

        let today = NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        let q = |view, list: Option<&str>, text: Option<&str>| Query {
            view,
            list: list.map(str::to_string),
            text: text.map(str::to_string),
            limit: None,
        };
        let names = |rows: Vec<Row>| rows.into_iter().map(|r| r.task.summary).collect::<Vec<_>>();
        assert_eq!(
            names(s.query(&q(View::Today, None, None), today).unwrap()),
            vec!["Overdue thing", "Buy milk"]
        );
        assert_eq!(
            names(s.query(&q(View::Open, Some("work"), None), today).unwrap()),
            vec!["Someday"]
        );
        assert_eq!(
            names(s.query(&q(View::Open, None, Some("mil")), today).unwrap()),
            vec!["Buy milk"]
        );
        assert_eq!(s.find(&row.task.uid[..6]).unwrap().href, row.href);
        assert_eq!(s.find("abc-1").unwrap().task.summary, "Buy milk");
        assert!(matches!(s.find("zzz"), Err(StoreError::NotFound(_))));
        assert_eq!(s.by_source("steno:x/1").unwrap().unwrap().href, row.href);

        // Gone from here at once; each waits for the server to know.
        s.delete(&row.href).unwrap();
        assert!(s.get(&row.href).unwrap().is_none());
        s.delete("/cal/inbox/a.ics").unwrap();
        assert!(s.get("/cal/inbox/a.ics").unwrap().is_none());
        assert!(s.by_source("steno:x/1").unwrap().is_none());
        assert!(s.find(&row.task.uid).is_err());
        let deletes: Vec<String> = s
            .pending()
            .unwrap()
            .into_iter()
            .filter(|p| p.op == Op::Delete)
            .map(|p| p.href)
            .collect();
        assert_eq!(deletes, [row.href.as_str(), "/cal/inbox/a.ics"]);
        assert!(matches!(
            s.delete("/cal/inbox/none.ics"),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn a_snooze_that_rang_is_forgotten_unless_it_was_renewed() {
        let s = store();
        let href = "/cal/work/a.ics";
        let first = now();
        let again = first + chrono::Duration::minutes(10);
        s.snooze(href, first).unwrap();
        // Snoozed again while the first one was being shown.
        s.snooze(href, again).unwrap();
        s.unsnooze_at(href, first).unwrap();
        assert_eq!(s.snoozed().unwrap(), [(href.to_string(), again)]);
        s.unsnooze_at(href, again).unwrap();
        assert!(s.snoozed().unwrap().is_empty());
    }

    #[test]
    fn a_list_gone_from_the_server_takes_the_tasks_that_were_in_it() {
        let mut s = store();
        s.put_server("/cal/work/", "/cal/work/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        let other = SERVER.replace("ABC-123", "DEF-456");
        s.put_server("/cal/work/", "/cal/work/b.ics", "\"e1\"", &other, now())
            .unwrap();
        s.edit("/cal/work/a.ics", &[Edit::Priority(1)], now())
            .unwrap();
        s.delete("/cal/work/b.ics").unwrap();
        let fresh = s
            .create("work", &[Edit::Summary("New".into())], now())
            .unwrap();
        s.create("inbox", &[Edit::Summary("Stays".into())], now())
            .unwrap();
        s.snooze("/cal/work/a.ics", now()).unwrap();
        s.mark_fired(&fresh.href, now()).unwrap();
        s.gh_link("jaehho/asst", "/cal/work/").unwrap();
        s.set_meta("full-sync:/cal/work/", "1").unwrap();
        assert_eq!(s.pending().unwrap().len(), 4);

        // The phone may have moved the edited one out of the list first.
        let left = [list("/cal/inbox/", "Inbox", "t1")];
        s.apply_lists(&left).unwrap();
        assert_eq!(s.get("/cal/work/a.ics").unwrap().unwrap().task.priority, 1);
        let known = s.list_hrefs().unwrap();
        assert!(s.drop_lists(&left, &known, true, now()).unwrap());
        let pending = s.pending().unwrap();
        assert!(pending.iter().all(|p| p.list == "/cal/inbox/"));
        let titles = pending.iter().map(|p| s.find(&p.uid).unwrap().task.summary);
        assert_eq!(titles.collect::<Vec<_>>(), ["New", "Stays"]);
        let rows: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM tasks WHERE list = '/cal/work/'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
        assert!(s.snoozed().unwrap().is_empty());
        let kept = s.find(&fresh.task.uid).unwrap().href;
        assert!(s.fired(&kept, now()).unwrap());
        assert!(!s.fired(&fresh.href, now()).unwrap());
        assert!(s.gh_links().unwrap().is_empty());
        assert_eq!(s.meta("full-sync:/cal/work/").unwrap(), None);

        assert!(s.remove_list("/cal/inbox/").unwrap());
        assert!(!s.remove_list("/cal/inbox/").unwrap());
        assert!(s.pending().unwrap().is_empty());
    }

    #[test]
    fn an_unsent_task_goes_to_the_inbox_the_config_names_or_stays_where_it_is() {
        let work = list("/cal/work/", "Work", "t1");
        let read_only = RemoteList {
            writable: false,
            ..list("/cal/shared/", "Shared", "t1")
        };
        let later = list("/cal/later/", "Later", "t1");
        let mut s = Store::in_memory(ny()).unwrap();
        s.set_inbox(Some("Later".into()));
        s.apply_lists(std::slice::from_ref(&work)).unwrap();
        let title = [Edit::Summary("New".into())];
        let new = s.create("Work", &title, now()).unwrap();
        s.put_server("/cal/work/", "/cal/work/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        s.apply_lists(&[work, read_only.clone()]).unwrap();

        for _ in 0..2 {
            s.apply_lists(std::slice::from_ref(&read_only)).unwrap();
            assert_eq!(s.find(&new.task.uid).unwrap().href, new.href);
        }
        let inbox = list("/cal/inbox/", "Inbox", "t1");
        s.apply_lists(&[inbox, read_only, later]).unwrap();
        assert_eq!(s.find(&new.task.uid).unwrap().list, "/cal/later/");
        assert!(s.find("ABC-123").is_err());
        assert!(s.find_list("Work").is_err());

        s.forget_lists().unwrap();
        assert!(s.lists().unwrap().is_empty());
        assert!(s.pending().unwrap().is_empty());
    }

    #[test]
    fn pairs_follow_their_link() {
        let mut s = store();
        let one = s
            .create("/cal/work/", &[Edit::Summary("One".into())], now())
            .unwrap();
        let done = s
            .create("/cal/work/", &[Edit::Summary("Two".into())], now())
            .unwrap();
        s.complete(&done.href, now()).unwrap();
        // Both halves of the list, open and completed
        let titles: Vec<(String, bool)> = s
            .list_tasks("/cal/work/")
            .unwrap()
            .into_iter()
            .map(|r| (r.task.summary.clone(), r.task.is_open()))
            .collect();
        assert_eq!(titles.len(), 2);
        assert!(titles.contains(&("One".into(), true)));
        assert!(titles.contains(&("Two".into(), false)));

        let pair = |title: &str, open: bool| Pair {
            number: 7,
            uid: one.task.uid.clone(),
            title: title.into(),
            open,
            body: None,
            priority: 0,
        };
        s.gh_link("jaehho/asst", "/cal/work/").unwrap();
        s.gh_pair("jaehho/asst", &pair("One", true)).unwrap();
        // Pairing again updates what was agreed
        s.gh_pair("jaehho/asst", &pair("Uno", false)).unwrap();
        assert_eq!(s.gh_pairs("jaehho/asst").unwrap(), [pair("Uno", false)]);
        // Linking the same list again keeps them; another list drops them
        s.gh_link("jaehho/asst", "/cal/work/").unwrap();
        assert_eq!(s.gh_pairs("jaehho/asst").unwrap().len(), 1);
        s.gh_link("jaehho/asst", "/cal/inbox/").unwrap();
        assert!(s.gh_pairs("jaehho/asst").unwrap().is_empty());
        assert_eq!(
            s.gh_links().unwrap(),
            [("jaehho/asst".to_string(), "/cal/inbox/".to_string())]
        );
        // A renamed repo keeps its link and pairs
        s.gh_pair("jaehho/asst", &pair("One", true)).unwrap();
        s.gh_rename("jaehho/asst", "jaehho/assistant", None, None)
            .unwrap();
        assert_eq!(
            s.gh_links().unwrap(),
            [("jaehho/assistant".to_string(), "/cal/inbox/".to_string())]
        );
        assert_eq!(s.gh_pairs("jaehho/assistant").unwrap(), [pair("One", true)]);
        assert!(s.gh_pairs("jaehho/asst").unwrap().is_empty());
        s.gh_rename("jaehho/assistant", "jaehho/asst", None, None)
            .unwrap();
        // Unlinking forgets them too
        s.gh_pair("jaehho/asst", &pair("One", true)).unwrap();
        s.gh_unpair("jaehho/asst", 7).unwrap();
        assert!(s.gh_pairs("jaehho/asst").unwrap().is_empty());
        s.gh_pair("jaehho/asst", &pair("One", true)).unwrap();
        assert!(s.gh_unlink("jaehho/asst").unwrap());
        assert!(!s.gh_unlink("jaehho/asst").unwrap());
        assert!(s.gh_pairs("jaehho/asst").unwrap().is_empty());
    }

    #[test]
    fn a_duplicate_is_a_new_task_waiting_to_be_sent() {
        let mut s = store();
        let sourced = SERVER.replace(
            "X-APPLE-SORT-ORDER:3\r\n",
            "X-APPLE-SORT-ORDER:3\r\nX-ASST-SOURCE:mail:1\r\n",
        );
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", &sourced, now())
            .unwrap();
        let copy = s.duplicate("/cal/inbox/a.ics", now()).unwrap();
        assert_ne!(copy.href, "/cal/inbox/a.ics");
        assert_eq!(copy.list, "/cal/inbox/");
        assert!(copy.pending);
        assert_eq!(copy.task.summary, "Buy milk");
        assert_eq!(copy.task.source, None);
        let ops: Vec<(String, Op)> = s
            .pending()
            .unwrap()
            .into_iter()
            .map(|p| (p.href, p.op))
            .collect();
        assert_eq!(ops, vec![(copy.href.clone(), Op::Create)]);
        let original = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert!(!original.pending);
        assert_eq!(s.by_source("mail:1").unwrap().unwrap().href, original.href);

        s.apply_lists(&[RemoteList {
            writable: false,
            ..list("/cal/inbox/", "Inbox", "t1")
        }])
        .unwrap();
        assert!(matches!(
            s.duplicate("/cal/inbox/a.ics", now()),
            Err(StoreError::ReadOnly(_))
        ));
    }

    #[test]
    fn a_lost_response_to_a_reorder_is_recognized() {
        let mut s = store();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        s.edit("/cal/inbox/a.ics", &[Edit::SortOrder(Some(10))], now())
            .unwrap();
        let written = s.pending().unwrap()[0].body.clone();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e2\"", &written, now())
            .unwrap();
        let row = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert!(!row.pending);
        assert_eq!(row.task.sort_order, Some(10));
    }

    #[test]
    fn moving_creates_there_and_deletes_here() {
        let mut s = store();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        let moved = s.move_to("/cal/inbox/a.ics", "Work").unwrap();
        assert_eq!(moved.href, "/cal/work/ABC-123.ics");
        let ops: Vec<(String, Op)> = s
            .pending()
            .unwrap()
            .into_iter()
            .map(|p| (p.href, p.op))
            .collect();
        assert!(ops.contains(&("/cal/inbox/a.ics".into(), Op::Delete)));
        assert!(ops.contains(&("/cal/work/ABC-123.ics".into(), Op::Create)));
        assert_eq!(s.find("ABC-123").unwrap().list, "/cal/work/");
    }

    #[test]
    fn a_zone_change_moves_local_due_dates() {
        let dir = std::env::temp_dir().join(format!("asst-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("asst.db");
        {
            let mut s = Store::open(&path, ny()).unwrap();
            s.apply_lists(&[list("/cal/inbox/", "Inbox", "t1")])
                .unwrap();
            let late = SERVER.replace("DUE;VALUE=DATE:20260914", "DUE:20260915T023000Z");
            s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", &late, now())
                .unwrap();
            let today = NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
            let q = crate::api::query(View::Today);
            assert_eq!(
                s.query(&q, today).unwrap().len(),
                1,
                "22:30 on the 14th in New York"
            );
        }
        let s = Store::open(&path, "Asia/Seoul".parse().unwrap()).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        let q = crate::api::query(View::Today);
        assert_eq!(
            s.query(&q, today).unwrap().len(),
            0,
            "11:30 on the 15th in Seoul"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The same move without a restart: timedated says the zone changed
    /// while asstd runs (#34).
    #[test]
    fn a_zone_change_while_open_moves_local_due_dates() {
        let mut s = store();
        let late = SERVER.replace("DUE;VALUE=DATE:20260914", "DUE:20260915T023000Z");
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", &late, now())
            .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        let q = crate::api::query(View::Today);
        assert_eq!(s.query(&q, today).unwrap().len(), 1, "22:30 in New York");

        s.set_zone("Asia/Seoul".parse().unwrap()).unwrap();
        assert_eq!(s.zone().name(), "Asia/Seoul");
        assert_eq!(s.query(&q, today).unwrap().len(), 0, "the 15th in Seoul");
        assert_eq!(s.meta("zone").unwrap().as_deref(), Some("Asia/Seoul"));
    }

    /// Have the next statement of this kind on a task fail, as when the
    /// program ends right before it.
    fn cut_at(s: &Store, statement: &str) {
        s.conn
            .execute_batch(&format!(
                "CREATE TRIGGER cut BEFORE {statement} ON tasks
                 BEGIN SELECT RAISE(ABORT, 'cut'); END"
            ))
            .unwrap();
    }

    fn uncut(s: &Store) {
        s.conn.execute_batch("DROP TRIGGER cut").unwrap();
    }

    #[test]
    fn a_move_cut_short_leaves_the_task_where_it_was() {
        let mut s = store();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        let tasks = |s: &Store, list: &str| s.list_tasks(list).unwrap().len();
        cut_at(&s, "UPDATE OF deleted");
        assert!(s.move_to("/cal/inbox/a.ics", "Work").is_err());
        uncut(&s);
        let both = (tasks(&s, "/cal/inbox/"), tasks(&s, "/cal/work/"));
        assert_eq!(both, (1, 0));
        s.move_to("/cal/inbox/a.ics", "Work").unwrap();
        let both = (tasks(&s, "/cal/inbox/"), tasks(&s, "/cal/work/"));
        assert_eq!(both, (0, 1));
    }

    #[test]
    fn a_task_moved_by_the_version_before_keeps_its_edits() {
        let mut s = store();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        s.edit("/cal/inbox/a.ics", &[Edit::Priority(1)], now())
            .unwrap();
        let moved = s.move_to("/cal/inbox/a.ics", "Work").unwrap();
        // That version did not keep the edits apart from the copy.
        s.conn
            .execute(
                "UPDATE tasks SET base = ics, edits = '[]' WHERE href = ?1",
                [&moved.href],
            )
            .unwrap();
        let renamed = SERVER.replace("Buy milk", "Renamed on the phone");
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e2\"", &renamed, now())
            .unwrap();
        assert_eq!(s.get(&moved.href).unwrap().unwrap().task, moved.task);
    }

    #[test]
    fn a_task_moved_on_keeps_what_it_was_sent_with() {
        let mut s = store();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        let first = s.move_to("/cal/inbox/a.ics", "Work").unwrap();
        s.edit(&first.href, &[Edit::Priority(1)], now()).unwrap();
        // The first file is still there: its list refuses the delete.
        let sent = s.pending_at(&first.href).unwrap().unwrap();
        s.pushed(&sent, "\"w1\"", &sent.body, now()).unwrap();
        let second = s.move_to(&first.href, "Inbox").unwrap();
        let renamed = SERVER.replace("Buy milk", "Renamed by its owner");
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e2\"", &renamed, now())
            .unwrap();
        assert_eq!(s.get(&second.href).unwrap().unwrap().task, second.task);
    }

    #[test]
    fn a_task_moved_during_an_upload_goes_on_from_what_was_stored() {
        let mut s = store();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        s.edit(
            "/cal/inbox/a.ics",
            &[Edit::Summary("Buy bread".into())],
            now(),
        )
        .unwrap();
        let sent = s.pending_at("/cal/inbox/a.ics").unwrap().unwrap();
        let moved = s.move_to("/cal/inbox/a.ics", "Work").unwrap();
        s.edit(&moved.href, &[Edit::Priority(1)], now()).unwrap();
        // Without an ETag in the answer the file is read back, and by then
        // the phone may have changed it.
        let stored = SERVER
            .replace("Buy milk", "Buy bread")
            .replace("DUE;", "DESCRIPTION:Rye\r\nDUE;");
        s.pushed(&sent, "\"e2\"", &stored, now()).unwrap();
        let left = s.pending_at(&moved.href).unwrap().unwrap();
        assert_eq!(left.sent_edits, 1, "the priority");
        let task = Task::from_ical(&Ical::parse(&left.body)).unwrap();
        assert_eq!(task, s.get(&moved.href).unwrap().unwrap().task);
        assert_eq!(
            (&*task.summary, task.description.as_deref(), task.priority),
            ("Buy bread", Some("Rye"), 1)
        );
    }

    #[test]
    fn a_moved_task_keeps_its_snooze_and_the_reminders_that_rang() {
        let mut s = store();
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", SERVER, now())
            .unwrap();
        s.snooze("/cal/inbox/a.ics", now()).unwrap();
        s.mark_fired("/cal/inbox/a.ics", now()).unwrap();
        let moved = s.move_to("/cal/inbox/a.ics", "Work").unwrap().href;
        assert_eq!(s.snoozed().unwrap(), [(moved.clone(), now())]);
        assert!(s.fired(&moved, now()).unwrap());
        // The old file's delete goes through.
        s.forget("/cal/inbox/a.ics").unwrap();
        assert_eq!(s.snoozed().unwrap(), [(moved, now())]);
    }

    #[test]
    fn a_completion_cut_short_changes_nothing() {
        let mut s = store();
        let daily = SERVER.replace("END:VTODO", "RRULE:FREQ=DAILY\r\nEND:VTODO");
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e1\"", &daily, now())
            .unwrap();
        cut_at(&s, "INSERT");
        assert!(s.complete("/cal/inbox/a.ics", now()).is_err());
        uncut(&s);
        assert!(s.pending().unwrap().is_empty());
        let row = s.get("/cal/inbox/a.ics").unwrap().unwrap();
        assert_eq!(due_day(&row), 14);
        let row = s.complete("/cal/inbox/a.ics", now()).unwrap();
        assert_eq!(due_day(&row), 15);
        assert_eq!(s.list_tasks("/cal/inbox/").unwrap().len(), 2);
    }

    #[test]
    fn a_new_task_new_name_another_one_under_its_file_name() {
        let mut s = store();
        let title = Edit::Summary("Mine".into());
        let new = s.create("Inbox", &[title], now()).unwrap();
        s.snooze(&new.href, now()).unwrap();
        s.mark_fired(&new.href, now()).unwrap();
        // The next name is another task's too.
        let second = new.href.replace(".ics", "-2.ics");
        for (href, uid) in [(&second, "OTHER-2"), (&new.href, "OTHER-1")] {
            let other = SERVER.replace("ABC-123", uid);
            s.put_server("/cal/inbox/", href, "\"e1\"", &other, now())
                .unwrap();
            let row = s.get(href).unwrap().unwrap();
            assert_eq!((row.task.uid.as_str(), row.pending), (uid, false));
        }
        let mine = s.find(&new.task.uid).unwrap();
        assert_eq!(mine.href, new.href.replace(".ics", "-3.ics"));
        assert_eq!(mine.task, new.task);
        let pending = s.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            (&pending[0].href, &pending[0].op),
            (&mine.href, &Op::Create)
        );
        // Its reminder's state goes with it.
        assert_eq!(s.snoozed().unwrap(), [(mine.href.clone(), now())]);
        assert!(s.fired(&mine.href, now()).unwrap());
        assert!(!s.fired(&new.href, now()).unwrap());
    }

    #[test]
    fn completed_tasks_go_together() {
        let mut s = store();
        let done = SERVER.replace("SUMMARY:Buy milk", "SUMMARY:Bought\r\nSTATUS:COMPLETED");
        let other = |uid: &str| done.replace("ABC-123", uid);
        s.put_server("/cal/inbox/", "/cal/inbox/a.ics", "\"e\"", SERVER, now())
            .unwrap();
        s.put_server("/cal/inbox/", "/cal/inbox/b.ics", "\"e\"", &done, now())
            .unwrap();
        s.put_server("/cal/work/", "/cal/work/c.ics", "\"e\"", &other("C"), now())
            .unwrap();
        let local = s
            .create("/cal/work/", &[Edit::Summary("Draft".into())], now())
            .unwrap();
        s.complete(&local.href, now()).unwrap();
        let counts = s.counts().unwrap();
        assert_eq!(counts["/cal/inbox/"], (1, 1));
        assert_eq!(counts["/cal/work/"], (0, 2));

        assert_eq!(s.delete_completed(Some("/cal/inbox/")).unwrap(), 1);
        assert_eq!(s.counts().unwrap()["/cal/inbox/"], (1, 0));
        assert_eq!(s.delete_completed(None).unwrap(), 2);
        assert!(!s.counts().unwrap().contains_key("/cal/work/"));
        let deletes: Vec<String> = s
            .pending()
            .unwrap()
            .into_iter()
            .filter(|p| p.op == Op::Delete)
            .map(|p| p.href)
            .collect();
        assert_eq!(
            deletes,
            ["/cal/inbox/b.ics", "/cal/work/c.ics", local.href.as_str()]
        );
    }

    // -- repo identity: migration, backup, marker, log -----------------------

    /// A scratch directory that goes with the test.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("asst-store-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn db(&self) -> PathBuf {
            self.0.join("asst.db")
        }

        /// What is in the directory, by name.
        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A database as the build before the identity columns left it: links
    /// with only a repo and a list, and their pairs.
    fn old_database(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE gh_links (repo TEXT PRIMARY KEY, list TEXT NOT NULL UNIQUE);
             CREATE TABLE gh_pairs (
               repo TEXT NOT NULL REFERENCES gh_links(repo) ON DELETE CASCADE,
               number INTEGER NOT NULL,
               uid TEXT NOT NULL,
               title TEXT NOT NULL,
               open INTEGER NOT NULL,
               body TEXT,
               priority INTEGER NOT NULL DEFAULT 0,
               PRIMARY KEY (repo, number)
             );
             INSERT INTO gh_links VALUES ('jaehho/lab', '/cal/lab/'), ('jaehho/asst', '/cal/asst/');
             INSERT INTO gh_pairs VALUES
               ('jaehho/lab', 1, 'u1', 'One', 1, NULL, 0),
               ('jaehho/lab', 2, 'u2', 'Two', 0, 'notes', 5),
               ('jaehho/asst', 7, 'u7', 'Seven', 1, NULL, 0);",
        )
        .unwrap();
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn read_only(path: &Path) -> Connection {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
    }

    fn at(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, day, 12, 0, 0).unwrap()
    }

    fn new_log<'a>(repo: &'a str, kind: &'a str, text: &'a str) -> NewLog<'a> {
        NewLog {
            at: at(18),
            repo,
            list: Some("/cal/work/"),
            kind,
            text,
            data: None,
            by: "auto",
        }
    }

    #[test]
    fn an_old_database_gains_the_identity_columns_and_a_backup() {
        let dir = Scratch::new("migrate");
        old_database(&dir.db());
        let backup = identity_backup_path(&dir.db());
        assert!(!backup.exists());

        let s = Store::open(&dir.db(), ny()).unwrap();
        // Everything that was there is there, and nothing is known yet
        assert_eq!(
            s.gh_links().unwrap(),
            [
                ("jaehho/asst".to_string(), "/cal/asst/".to_string()),
                ("jaehho/lab".to_string(), "/cal/lab/".to_string()),
            ]
        );
        let rows = s.gh_link_rows().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.repo_id.is_none()
            && r.archived.is_none()
            && r.follow_from.is_none()
            && r.follow_at.is_none()));
        let pairs = s.gh_pairs("jaehho/lab").unwrap();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[1].body.as_deref(), Some("notes"));
        assert_eq!(pairs[1].priority, 5);
        assert_eq!(s.gh_pairs("jaehho/asst").unwrap().len(), 1);
        // The migration reads nobody and says nothing
        assert!(s.gh_log_recent(None, 10).unwrap().is_empty());

        // The copy was taken before the columns were added
        let copy = read_only(&backup);
        assert_eq!(count(&copy, "gh_links"), 2);
        assert_eq!(count(&copy, "gh_pairs"), 3);
        assert!(!has_column(&copy, "gh_links", "repo_id").unwrap());
        drop(copy);
        assert_eq!(
            dir.files(),
            [
                "asst.db",
                "asst.db-shm",
                "asst.db-wal",
                "asst.db.pre-identity"
            ]
        );

        // Opening again, with something learned in between, changes nothing
        // about the copy: it is the only record of the way things were
        let before = std::fs::read(&backup).unwrap();
        assert!(s.gh_learn_id("jaehho/lab", 42).unwrap());
        drop(s);
        let s = Store::open(&dir.db(), ny()).unwrap();
        assert_eq!(s.gh_link_rows().unwrap()[1].repo_id, Some(42));
        assert_eq!(std::fs::read(&backup).unwrap(), before);
        // Not even when it has gone: a migrated database has nothing to save
        drop(s);
        std::fs::remove_file(&backup).unwrap();
        Store::open(&dir.db(), ny()).unwrap();
        assert!(!backup.exists());
    }

    #[test]
    fn a_new_database_has_nothing_to_back_up() {
        let dir = Scratch::new("fresh");
        let s = Store::open(&dir.db(), ny()).unwrap();
        assert!(s.gh_link_rows().unwrap().is_empty());
        assert!(has_column(&s.conn, "gh_links", "repo_id").unwrap());
        assert!(!identity_backup_path(&dir.db()).exists());
        drop(s);
        let s = Store::open(&dir.db(), ny()).unwrap();
        drop(s);
        assert!(!identity_backup_path(&dir.db()).exists());
        // And a store in memory never takes one
        let m = Store::in_memory(ny()).unwrap();
        assert!(has_column(&m.conn, "gh_links", "repo_id").unwrap());
        assert!(has_column(&m.conn, "gh_links", "follow_at").unwrap());
    }

    #[test]
    fn a_copy_already_there_is_never_replaced_and_a_half_copy_never_counts() {
        // A copy the owner made by hand stays, whatever it is
        let dir = Scratch::new("kept");
        old_database(&dir.db());
        let backup = identity_backup_path(&dir.db());
        std::fs::write(&backup, "mine").unwrap();
        let s = Store::open(&dir.db(), ny()).unwrap();
        assert!(has_column(&s.conn, "gh_links", "repo_id").unwrap());
        assert_eq!(std::fs::read(&backup).unwrap(), b"mine");
        drop(s);

        // The leftover of a copy that died half way is not the copy: it is
        // in the way of the next try only until that one starts over
        let dir = Scratch::new("half");
        old_database(&dir.db());
        let backup = identity_backup_path(&dir.db());
        let mut half = backup.as_os_str().to_owned();
        half.push(format!(".tmp{}", std::process::id()));
        std::fs::write(&half, "not a database").unwrap();
        drop(Store::open(&dir.db(), ny()).unwrap());
        let copy = read_only(&backup);
        assert_eq!(count(&copy, "gh_links"), 2);
        assert_eq!(count(&copy, "gh_pairs"), 3);
        assert!(!PathBuf::from(&half).exists());
    }

    #[test]
    fn a_copy_that_cannot_be_made_stops_the_migration() {
        let dir = Scratch::new("nocopy");
        old_database(&dir.db());
        let backup = identity_backup_path(&dir.db());
        // Something in the way of the copy's working name
        let mut blocked = backup.as_os_str().to_owned();
        blocked.push(format!(".tmp{}", std::process::id()));
        let blocked = PathBuf::from(blocked);
        std::fs::create_dir(&blocked).unwrap();

        // The open says so, and the database is as it was: no columns, no
        // copy, nothing migrated without something to go back to
        assert!(Store::open(&dir.db(), ny()).is_err());
        assert!(!has_column(&read_only(&dir.db()), "gh_links", "repo_id").unwrap());
        assert!(!backup.exists());

        // Once it can be made, the migration goes ahead
        std::fs::remove_dir(&blocked).unwrap();
        let s = Store::open(&dir.db(), ny()).unwrap();
        assert!(has_column(&s.conn, "gh_links", "repo_id").unwrap());
        assert!(backup.exists());
    }

    /// The statements of the build before this one, verbatim.
    fn old_build(conn: &Connection) {
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        let links: Vec<(String, String)> = conn
            .prepare_cached("SELECT repo, list FROM gh_links ORDER BY repo")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(!links.is_empty());
        conn.execute(
            "DELETE FROM gh_links WHERE (repo = ?1 OR list = ?2) AND NOT (repo = ?1 AND list = ?2)",
            ["jaehho/new", "/cal/new/"],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO gh_links(repo, list) VALUES (?1, ?2)",
            ["jaehho/new", "/cal/new/"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gh_pairs(repo, number, uid, title, open, body, priority)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(repo, number) DO UPDATE SET uid = excluded.uid, title = excluded.title,
               open = excluded.open, body = excluded.body, priority = excluded.priority",
            params!["jaehho/new", 1, "u", "T", true, None::<String>, 0],
        )
        .unwrap();
        // A rename
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute_batch("PRAGMA defer_foreign_keys = ON").unwrap();
        tx.execute(
            "UPDATE gh_links SET repo = ?2 WHERE repo = ?1",
            ["jaehho/lab", "jaehho/lab2"],
        )
        .unwrap();
        tx.execute(
            "UPDATE gh_pairs SET repo = ?2 WHERE repo = ?1",
            ["jaehho/lab", "jaehho/lab2"],
        )
        .unwrap();
        tx.commit().unwrap();
        // An unlink takes its pairs
        conn.execute("DELETE FROM gh_links WHERE repo = ?1", ["jaehho/asst"])
            .unwrap();
    }

    #[test]
    fn the_old_build_still_runs_on_the_migrated_database() {
        let dir = Scratch::new("downgrade");
        old_database(&dir.db());
        let s = Store::open(&dir.db(), ny()).unwrap();
        assert!(s.gh_learn_id("jaehho/lab", 42).unwrap());
        assert!(s.gh_learn_id("jaehho/asst", 43).unwrap());
        s.gh_set_archived("jaehho/lab", true, at(17)).unwrap();
        s.gh_rename("jaehho/lab", "jaehho/lab-x", Some(at(17)), None)
            .unwrap();
        s.gh_rename("jaehho/lab-x", "jaehho/lab", None, None)
            .unwrap();

        // The downgraded build opens the file and works as it always did
        let old = Connection::open(dir.db()).unwrap();
        old.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        old_build(&old);

        // What it did is there, and what it knows nothing of was left as
        // it was: the id went with the renamed repo, the new link has none
        let rows = s.gh_link_rows().unwrap();
        let by = |repo: &str| rows.iter().find(|r| r.repo == repo).cloned();
        let lab = by("jaehho/lab2").unwrap();
        assert_eq!(
            (lab.repo_id, lab.archived),
            (Some(42), Some(at(17).timestamp()))
        );
        // (the second of the two renames above set none, so the first stays)
        assert_eq!(lab.follow_from.as_deref(), Some("jaehho/lab"));
        let new = by("jaehho/new").unwrap();
        assert_eq!(
            (new.repo_id, new.archived, new.follow_from),
            (None, None, None)
        );
        assert!(by("jaehho/asst").is_none());
        assert_eq!(s.gh_pairs("jaehho/lab2").unwrap().len(), 2);
        assert!(s.gh_pairs("jaehho/asst").unwrap().is_empty());
        // The new build learns what the old one left blank, and nothing else
        assert!(s.gh_learn_id("jaehho/new", 44).unwrap());
        assert!(!s.gh_learn_id("jaehho/lab2", 99).unwrap());
    }

    #[test]
    fn what_was_sent_outlives_a_restart_and_ends_with_the_link() {
        let dir = Scratch::new("sent");
        let pair = |title: &str| Pair {
            number: 1,
            uid: "u1".into(),
            title: title.into(),
            open: true,
            body: Some("notes".into()),
            priority: 5,
        };
        let sent = Sent {
            at: at(18),
            asked: Asked::Change {
                from: pair("One"),
                to: pair("Uno"),
            },
        };
        let s = Store::open(&dir.db(), ny()).unwrap();
        for repo in ["jaehho/lab", "jaehho/asst"] {
            s.gh_link(repo, &format!("/cal/{repo}/")).unwrap();
            s.gh_send(repo, &sent).unwrap();
        }
        drop(s);

        let s = Store::open(&dir.db(), ny()).unwrap();
        assert_eq!(s.gh_sent("jaehho/lab").unwrap()[0], sent);
        s.gh_rename("jaehho/lab", "jaehho/lab-x", None, None)
            .unwrap();
        // The build before this one renames and unlinks too, and knows
        // nothing of the table
        let old = Connection::open(dir.db()).unwrap();
        old.pragma_update(None, "foreign_keys", "ON").unwrap();
        old.execute(
            "UPDATE gh_links SET repo = ?2 WHERE repo = ?1",
            ["jaehho/lab-x", "jaehho/lab2"],
        )
        .unwrap();
        old.execute("DELETE FROM gh_links WHERE repo = ?1", ["jaehho/asst"])
            .unwrap();
        assert_eq!(s.gh_sent("jaehho/lab2").unwrap(), [sent]);
        assert!(s.gh_sent("jaehho/asst").unwrap().is_empty());

        // A request of a later build that this one cannot read is none
        old.execute("UPDATE gh_sent SET request = '{\"at\":1}'", [])
            .unwrap();
        assert!(s.gh_sent("jaehho/lab2").unwrap().is_empty());
        s.gh_answered("jaehho/lab2", "u1").unwrap();
        assert_eq!(count(&old, "gh_sent"), 0);
    }

    #[test]
    fn an_old_build_running_during_the_migration_keeps_going() {
        let dir = Scratch::new("running");
        old_database(&dir.db());
        // asstd of the old build, started before asst migrated the file
        let old = Connection::open(dir.db()).unwrap();
        old.pragma_update(None, "journal_mode", "WAL").unwrap();
        old.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let first = || -> Vec<String> {
            old.prepare_cached("SELECT repo, list FROM gh_links ORDER BY repo")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(first().len(), 2);

        drop(Store::open(&dir.db(), ny()).unwrap());

        // Its prepared statement meets a table with more columns
        assert_eq!(first().len(), 2);
        old_build(&old);
        assert_eq!(first(), ["jaehho/lab2", "jaehho/new"]);
    }

    #[test]
    fn a_rename_moves_the_link_keeps_the_id_and_marks_the_list() {
        let s = store();
        s.gh_link("jaehho/champalimaud", "/cal/work/").unwrap();
        let pair = Pair {
            number: 3,
            uid: "u".into(),
            title: "T".into(),
            open: true,
            body: None,
            priority: 0,
        };
        s.gh_pair("jaehho/champalimaud", &pair).unwrap();
        assert!(s.gh_learn_id("jaehho/champalimaud", 1379104005).unwrap());
        s.gh_set_archived("jaehho/champalimaud", true, at(10))
            .unwrap();

        let log = new_log(
            "jaehho/lab",
            "repo-renamed",
            "jaehho/champalimaud is now jaehho/lab",
        );
        assert!(
            s.gh_rename(
                "jaehho/champalimaud",
                "jaehho/lab",
                Some(at(18)),
                Some(&log)
            )
            .unwrap()
        );
        assert_eq!(
            s.gh_link_rows().unwrap(),
            [GhLinkRow {
                repo: "jaehho/lab".into(),
                list: "/cal/work/".into(),
                repo_id: Some(1379104005),
                archived: Some(at(10).timestamp()),
                follow_from: Some("jaehho/champalimaud".into()),
                follow_at: Some(at(18).timestamp()),
            }]
        );
        assert_eq!(s.gh_pairs("jaehho/lab").unwrap(), [pair]);
        assert!(s.gh_pairs("jaehho/champalimaud").unwrap().is_empty());
        let rows = s.gh_log_recent(None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (
                rows[0].repo.as_str(),
                rows[0].kind.as_str(),
                rows[0].by.as_str()
            ),
            ("jaehho/lab", "repo-renamed", "auto")
        );
        assert_eq!(rows[0].list.as_deref(), Some("/cal/work/"));

        // A rename with no marker (found after the fact) leaves the one
        // that is there; clearing it is its own step
        s.gh_rename("jaehho/lab", "jaehho/lab2", None, None)
            .unwrap();
        let row = &s.gh_link_rows().unwrap()[0];
        assert_eq!(row.follow_from.as_deref(), Some("jaehho/champalimaud"));
        s.gh_clear_follow("jaehho/lab2").unwrap();
        let row = &s.gh_link_rows().unwrap()[0];
        assert_eq!((row.follow_from.clone(), row.follow_at), (None, None));
        assert_eq!(row.repo_id, Some(1379104005));
        // A second rename before the list followed the first keeps the
        // name the list is called for, and the newer time
        s.gh_rename("jaehho/lab2", "jaehho/lab3", Some(at(19)), None)
            .unwrap();
        s.gh_rename("jaehho/lab3", "jaehho/lab4", Some(at(20)), None)
            .unwrap();
        let row = &s.gh_link_rows().unwrap()[0];
        assert_eq!(row.repo, "jaehho/lab4");
        assert_eq!(row.follow_from.as_deref(), Some("jaehho/lab2"));
        assert_eq!(row.follow_at, Some(at(20).timestamp()));
    }

    #[test]
    fn the_end_of_a_wait_and_its_row_are_one_write() {
        let s = store();
        s.gh_link("jaehho/lab", "/cal/work/").unwrap();
        let wait = |s: &Store| {
            s.gh_rename("jaehho/lab", "jaehho/lab2", Some(at(18)), None)
                .unwrap();
            s.gh_log_add(&NewLog {
                at: at(18),
                repo: "jaehho/lab2",
                list: Some("/cal/work/"),
                kind: "list-renaming",
                text: "renaming",
                data: None,
                by: "auto",
            })
            .unwrap()
        };
        let intent = wait(&s);
        // The marker cannot be cleared: the row must not say it ended
        s.conn
            .execute_batch(
                "CREATE TRIGGER keep_marker BEFORE UPDATE OF follow_from ON gh_links
                 BEGIN SELECT RAISE(ABORT, 'no'); END;",
            )
            .unwrap();
        let ended = Ended::Row {
            id: intent,
            kind: "list-renamed",
            text: "renamed",
        };
        assert!(s.gh_end_follow("jaehho/lab2", ended).is_err());
        assert_eq!(s.gh_log_recent(None, 5).unwrap()[0].kind, "list-renaming");
        assert!(s.gh_link_rows().unwrap()[0].follow_from.is_some());
        let new = NewLog {
            at: at(19),
            repo: "jaehho/lab2",
            list: None,
            kind: "list-kept",
            text: "kept",
            data: None,
            by: "auto",
        };
        assert!(s.gh_end_follow("jaehho/lab2", Ended::New(new)).is_err());
        assert_eq!(s.gh_log_recent(None, 5).unwrap().len(), 1, "no row either");

        // Allowed, both happen: a row begun is changed, or one is written
        s.conn.execute_batch("DROP TRIGGER keep_marker").unwrap();
        s.gh_end_follow("jaehho/lab2", ended).unwrap();
        let log = s.gh_log_recent(None, 5).unwrap();
        assert_eq!((log.len(), log[0].kind.as_str()), (1, "list-renamed"));
        assert_eq!(log[0].text, "renamed");
        assert!(s.gh_link_rows().unwrap()[0].follow_from.is_none());
        s.gh_rename("jaehho/lab2", "jaehho/lab3", Some(at(20)), None)
            .unwrap();
        s.gh_end_follow("jaehho/lab3", Ended::New(new)).unwrap();
        let log = s.gh_log_recent(None, 5).unwrap();
        assert_eq!((log.len(), log[0].kind.as_str()), (2, "list-kept"));
        let row = &s.gh_link_rows().unwrap()[0];
        assert_eq!((row.follow_from.clone(), row.follow_at), (None, None));
    }

    #[test]
    fn a_rename_that_cannot_happen_changes_nothing() {
        let s = store();
        s.gh_link("jaehho/a", "/cal/work/").unwrap();
        s.gh_link("jaehho/b", "/cal/inbox/").unwrap();
        s.gh_learn_id("jaehho/a", 1).unwrap();
        let before = s.gh_link_rows().unwrap();
        let log = new_log("jaehho/b", "repo-renamed", "x");
        // b is linked already: the link, the marker and the row all stay
        assert!(
            s.gh_rename("jaehho/a", "jaehho/b", Some(at(18)), Some(&log))
                .is_err()
        );
        assert_eq!(s.gh_link_rows().unwrap(), before);
        assert!(s.gh_log_recent(None, 10).unwrap().is_empty());
        // Nothing linked under that name: nothing to mark or to say
        assert!(
            !s.gh_rename("jaehho/none", "jaehho/c", Some(at(18)), Some(&log))
                .unwrap()
        );
        assert_eq!(s.gh_link_rows().unwrap(), before);
        assert!(s.gh_log_recent(None, 10).unwrap().is_empty());
    }

    #[test]
    fn a_link_made_anew_starts_without_an_id() {
        let s = store();
        s.gh_link("jaehho/a", "/cal/work/").unwrap();
        s.gh_learn_id("jaehho/a", 1).unwrap();
        s.gh_set_archived("jaehho/a", true, at(10)).unwrap();
        // The same link again is the link it was
        s.gh_link("jaehho/a", "/cal/work/").unwrap();
        let row = s.gh_link_rows().unwrap().remove(0);
        assert_eq!(
            (row.repo_id, row.archived),
            (Some(1), Some(at(10).timestamp()))
        );
        // Another repo for the list replaces it, and is not that repo
        s.gh_link("jaehho/b", "/cal/work/").unwrap();
        let rows = s.gh_link_rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].repo.as_str(), rows[0].repo_id, rows[0].archived),
            ("jaehho/b", None, None)
        );
        // The repo for another list is a new link too
        s.gh_link("jaehho/b", "/cal/inbox/").unwrap();
        assert_eq!(s.gh_link_rows().unwrap()[0].repo_id, None);
    }

    #[test]
    fn an_id_is_learned_once_and_belongs_to_one_link() {
        let s = store();
        s.gh_link("jaehho/a", "/cal/work/").unwrap();
        s.gh_link("jaehho/b", "/cal/inbox/").unwrap();
        let id_of = |repo: &str| {
            s.gh_link_rows()
                .unwrap()
                .into_iter()
                .find(|r| r.repo == repo)
                .unwrap()
                .repo_id
        };
        assert!(s.gh_learn_id("jaehho/a", 1).unwrap());
        // Never overwritten, whatever GitHub says later
        assert!(!s.gh_learn_id("jaehho/a", 2).unwrap());
        assert!(!s.gh_learn_id("jaehho/a", 1).unwrap());
        assert_eq!(id_of("jaehho/a"), Some(1));
        // An id another link holds is not taken
        assert!(!s.gh_learn_id("jaehho/b", 1).unwrap());
        assert_eq!(id_of("jaehho/b"), None);
        assert!(s.gh_learn_id("jaehho/b", 2).unwrap());
        assert!(!s.gh_learn_id("jaehho/nobody", 3).unwrap());
        // The largest id SQLite can hold, and none it cannot
        s.gh_link("jaehho/c", "/cal/c/").unwrap();
        assert!(s.gh_learn_id("jaehho/c", i64::MAX as u64).unwrap());
        assert_eq!(id_of("jaehho/c"), Some(i64::MAX as u64));
        s.gh_link("jaehho/d", "/cal/d/").unwrap();
        assert!(s.gh_learn_id("jaehho/d", u64::MAX).is_err());
        assert_eq!(id_of("jaehho/d"), None);
    }

    #[test]
    fn the_archived_baseline_keeps_when_it_was_first_seen() {
        let s = store();
        s.gh_link("jaehho/a", "/cal/work/").unwrap();
        let archived = || s.gh_link_rows().unwrap()[0].archived;
        assert_eq!(archived(), None);
        s.gh_set_archived("jaehho/a", false, at(10)).unwrap();
        assert_eq!(archived(), Some(0));
        s.gh_set_archived("jaehho/a", true, at(11)).unwrap();
        assert_eq!(archived(), Some(at(11).timestamp()));
        // Seen again later, it has been archived since the first time
        s.gh_set_archived("jaehho/a", true, at(12)).unwrap();
        assert_eq!(archived(), Some(at(11).timestamp()));
        s.gh_set_archived("jaehho/a", false, at(13)).unwrap();
        assert_eq!(archived(), Some(0));
        s.gh_set_archived("jaehho/a", true, at(14)).unwrap();
        assert_eq!(archived(), Some(at(14).timestamp()));
        // A link that is not there takes nothing
        s.gh_set_archived("jaehho/nobody", true, at(14)).unwrap();
        assert_eq!(s.gh_link_rows().unwrap().len(), 1);
    }

    #[test]
    fn the_log_outlives_an_unlink_and_keeps_the_newest_500() {
        let s = store();
        s.gh_link("jaehho/a", "/cal/work/").unwrap();
        let first = s
            .gh_log_add(&new_log("jaehho/a", "list-renaming", "intent"))
            .unwrap();
        s.gh_log_add(&new_log("jaehho/b", "repo-archived", "b"))
            .unwrap();
        s.gh_log_add(&NewLog {
            list: None,
            data: Some(r#"{"from":"x"}"#),
            by: "cli",
            ..new_log("jaehho/a", "list-kept", "kept")
        })
        .unwrap();
        // An unlink takes the link and its pairs, not what was said of it
        assert!(s.gh_unlink("jaehho/a").unwrap());
        let all = s.gh_log_recent(None, 10).unwrap();
        assert_eq!(
            all.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(),
            ["list-kept", "repo-archived", "list-renaming"]
        );
        let mine = s.gh_log_recent(Some("jaehho/a"), 10).unwrap();
        assert_eq!(mine.len(), 2);
        assert_eq!(mine[0].data.as_deref(), Some(r#"{"from":"x"}"#));
        assert_eq!((mine[0].list.clone(), mine[0].by.as_str()), (None, "cli"));
        assert_eq!(s.gh_log_recent(None, 1).unwrap().len(), 1);

        // An intent that was carried out says so
        assert!(s.gh_log_retag(first, "list-renamed", "done").unwrap());
        let row = s
            .gh_log_recent(Some("jaehho/a"), 10)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            (row.kind.as_str(), row.text.as_str()),
            ("list-renamed", "done")
        );
        assert_eq!(row.id, first);
        assert!(!s.gh_log_retag(9999, "x", "y").unwrap());

        // The log is not for ever
        for n in 0..510 {
            s.gh_log_add(&new_log("jaehho/c", "repo-archived", &format!("row {n}")))
                .unwrap();
        }
        let kept = s.gh_log_recent(None, 1000).unwrap();
        assert_eq!(kept.len(), 500);
        assert_eq!(kept[0].text, "row 509");
        assert_eq!(kept[499].text, "row 10");
    }

    #[test]
    fn a_text_from_the_phone_and_the_rows_of_the_repos_do_not_push_each_other_out() {
        let s = store();
        let old = Replaced {
            field: TextField::Notes,
            uid: "A".into(),
            text: "Needed".into(),
        };
        let row = s.log_replaced("/cal/work/", &old, "x", "auto").unwrap();
        let first = s.gh_log_add(&new_log("jaehho/a", "repo-archived", "first"));
        let first = first.unwrap();
        for _ in 1..500 {
            s.gh_log_add(&new_log("jaehho/a", "repo-archived", "more"))
                .unwrap();
            s.log_replaced("/cal/work/", &old, "x", "auto").unwrap();
        }
        let ids = |s: &Store| -> Vec<i64> {
            let rows = s.gh_log_recent(None, 2000).unwrap();
            rows.iter().map(|r| r.id).collect()
        };
        assert_eq!(ids(&s).len(), 1000);
        assert!(ids(&s).contains(&row) && ids(&s).contains(&first));
        s.gh_log_add(&new_log("jaehho/b", "repo-archived", "one more"))
            .unwrap();
        assert!(ids(&s).contains(&row) && !ids(&s).contains(&first));
        assert_eq!(s.replaced_since(0).unwrap().len(), 500);
    }

    #[test]
    fn block_labels_are_read_without_touching_the_database() {
        let dir = Scratch::new("labels");
        // No file: no labels, and none is made
        assert!(Store::label_totals(&dir.db()).unwrap().is_empty());
        assert!(dir.files().is_empty());

        let mut s = Store::open(&dir.db(), ny()).unwrap();
        let hour = 3_600_000;
        let block = |source: &str, label: Option<&str>, from: i64, hours: i64| Block {
            id: None,
            task_uid: None,
            start: from * hour,
            end: (from + hours) * hour,
            label: label.map(str::to_string),
            detail: None,
            composition: None,
            planned: false,
            source: Some(source.to_string()),
            created_at: 0,
        };
        s.replace_actual_blocks(
            0,
            i64::MAX,
            &[
                block("a", Some("lab"), 0, 2),
                block("b", Some("lab"), 3, 1),
                block("c", Some("champalimaud"), 5, 4),
                block("d", Some("dotfiles"), 10, 1),
                block("e", None, 12, 1),
            ],
        )
        .unwrap();
        // A plan is not time spent
        s.conn
            .execute(
                "INSERT INTO blocks(start, end, label, planned, created_at)
                 VALUES (0, 36000000, 'lab', 1, 0)",
                [],
            )
            .unwrap();
        drop(s);

        let before = std::fs::read(dir.db()).unwrap();
        let total = |label: &str, blocks, hours: i64| LabelTotal {
            label: label.into(),
            blocks,
            seconds: hours * 3600,
        };
        assert_eq!(
            Store::label_totals(&dir.db()).unwrap(),
            [
                total("champalimaud", 1, 4),
                total("lab", 2, 3),
                total("dotfiles", 1, 1)
            ]
        );
        assert_eq!(std::fs::read(dir.db()).unwrap(), before, "not one byte");

        // A database from before blocks and identity is read as it is
        let old = Scratch::new("labels-old");
        old_database(&old.db());
        let before = std::fs::read(old.db()).unwrap();
        assert!(Store::label_totals(&old.db()).unwrap().is_empty());
        assert_eq!(std::fs::read(old.db()).unwrap(), before);
        assert!(
            !identity_backup_path(&old.db()).exists(),
            "nothing migrated"
        );
        let conn = read_only(&old.db());
        assert!(!has_column(&conn, "gh_links", "repo_id").unwrap());
    }

    #[test]
    #[ignore = "needs ASST_TEST_DB, a copy of the live asst.db (sqlite3 asst.db '.backup copy.db')"]
    fn a_copy_of_the_live_database_migrates() {
        let path = PathBuf::from(
            std::env::var("ASST_TEST_DB").expect("ASST_TEST_DB names a copy of asst.db"),
        );
        let copy = read_only(&path);
        let was_old = !has_column(&copy, "gh_links", "repo_id").unwrap();
        let (links, pairs) = (count(&copy, "gh_links"), count(&copy, "gh_pairs"));
        drop(copy);
        println!(
            "before: {links} links, {pairs} pairs, identity columns there: {}",
            !was_old
        );

        let backup = identity_backup_path(&path);
        let had_backup = backup.exists();
        let s = Store::open(&path, ny()).unwrap();
        let rows = s.gh_link_rows().unwrap();
        assert_eq!(rows.len() as i64, links);
        assert_eq!(count(&s.conn, "gh_pairs"), pairs);
        assert!(s.gh_log_recent(None, 10).unwrap().is_empty());
        if was_old {
            assert!(
                rows.iter()
                    .all(|r| r.repo_id.is_none() && r.archived.is_none())
            );
            assert!(backup.exists() || had_backup);
        }
        println!(
            "after: {} links, {pairs} pairs, all ids unknown: {}",
            rows.len(),
            rows.iter().all(|r| r.repo_id.is_none())
        );

        // The second open is a no-op
        let kept = std::fs::read(&backup).ok();
        drop(s);
        let s = Store::open(&path, ny()).unwrap();
        assert_eq!(s.gh_link_rows().unwrap(), rows);
        assert_eq!(count(&s.conn, "gh_pairs"), pairs);
        assert_eq!(std::fs::read(&backup).ok(), kept);
        if !had_backup && was_old {
            let copy = read_only(&backup);
            assert_eq!(
                (count(&copy, "gh_links"), count(&copy, "gh_pairs")),
                (links, pairs)
            );
        }
    }

    #[test]
    fn an_event_alarm_comes_with_its_occurrence_and_calendar() {
        let mut s = Store::in_memory(ny()).unwrap();
        s.apply_calendars(&[list("/cal/personal/", "Personal", "t1")])
            .unwrap();
        let ics = |uid: &str, alarm: &str| {
            format!(
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nSUMMARY:Dentist\r\nLOCATION:Main St\r\n\
DTSTART:20260914T140000Z\r\nDTEND:20260914T150000Z\r\n{alarm}END:VEVENT\r\nEND:VCALENDAR\r\n"
            )
        };
        let alarm = "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\n";
        s.put_event(
            "/cal/personal/",
            "/cal/personal/a.ics",
            "e1",
            &ics("a", alarm),
        )
        .unwrap();
        s.put_event("/cal/personal/", "/cal/personal/b.ics", "e1", &ics("b", ""))
            .unwrap();
        let at = |h, m| Utc.with_ymd_and_hms(2026, 9, 14, h, m, 0).unwrap();

        let rings = s.event_alarms(at(13, 0), at(14, 0)).unwrap();
        assert_eq!(rings.len(), 1, "only the event with an alarm");
        assert_eq!(rings[0].at, at(13, 45));
        let e = &rings[0].event;
        assert_eq!(
            (
                e.href.as_str(),
                e.summary.as_str(),
                e.calendar_name.as_str()
            ),
            ("/cal/personal/a.ics", "Dentist", "Personal")
        );
        assert_eq!(e.location.as_deref(), Some("Main St"));
        assert_eq!(e.start, at(14, 0).timestamp_millis());
        assert!(s.event_alarms(at(13, 46), at(20, 0)).unwrap().is_empty());
    }
}
