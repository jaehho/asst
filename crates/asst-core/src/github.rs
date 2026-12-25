//! A list linked to a GitHub repo: each open issue is a task, each open task
//! an issue. Which issue is which task is kept in the store, with the title
//! and state both sides last agreed on; a pass compares each side with that
//! base, so it works the same whichever side changed, and a push that
//! failed is simply found again next time. `plan` decides, the daemon does.
//! `judge` and `follow_list_name` decide the same way about the repo itself:
//! whether it is still the one linked, and whether its list follows a rename.
//! `publishable` decides what a repo anyone can read may be given.

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use http::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use http::{Method, Request, StatusCode};
use serde::{Deserialize, Serialize};

use crate::caldav::{self, RemoteError};
use crate::store::LogRow;
use crate::task::{priority_from_level, priority_level};

/// An issue or a task as the sync sees it: `id` is the issue's number or the
/// task's uid. A task's `body` is its description and its `labels` are empty;
/// an issue's `priority` is read off its `P1`–`P3` labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item<Id> {
    pub id: Id,
    pub title: String,
    pub open: bool,
    pub body: Option<String>,
    pub priority: u8,
    pub labels: Vec<String>,
    /// `None` for a task.
    pub opened: Option<Opened>,
}

/// When an issue was opened, on GitHub's clock, and by whom: an account that
/// is gone has no name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opened {
    pub at: DateTime<Utc>,
    pub by: Option<String>,
}

pub type Issue = Item<u32>;
pub type Ref = Item<String>;

/// An issue's text with the line ends a task's has (`ical::escape_text`
/// writes any kind as one): GitHub keeps what was sent, and its own editor
/// sends CR LF.
pub fn plain_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// The issue label of a raw priority, as the window shows it; "none" has none.
fn label_of(priority: u8) -> Option<&'static str> {
    match priority_level(priority) {
        1 => Some("P1"),
        2 => Some("P2"),
        3 => Some("P3"),
        _ => None,
    }
}

/// The raw priority an issue's labels carry; the strongest wins if several do.
fn priority_of(labels: &[String]) -> u8 {
    for (p, label) in [(1, "P1"), (5, "P2"), (9, "P3")] {
        if labels.iter().any(|l| l == label) {
            return p;
        }
    }
    0
}

/// The labels an issue should carry for `priority`: its other labels kept,
/// the P1–P3 ones replaced.
fn labels_for(labels: &[String], priority: u8) -> Vec<String> {
    let mut out: Vec<String> = labels
        .iter()
        .filter(|l| !matches!(l.as_str(), "P1" | "P2" | "P3"))
        .cloned()
        .collect();
    if let Some(p) = label_of(priority) {
        out.push(p.to_string());
    }
    out
}

/// An issue and its task, with what the two last agreed on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pair {
    pub number: u32,
    pub uid: String,
    pub title: String,
    pub open: bool,
    pub body: Option<String>,
    pub priority: u8,
}

/// What GitHub was asked for, kept until it answers. When the answer is
/// lost, GitHub may have done it or not, and its issues have to tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    pub at: DateTime<Utc>,
    pub asked: Asked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Asked {
    /// Open an issue for this task, as it was then. GitHub numbers issues
    /// upwards, so no issue up to `after`, the highest known then, is it.
    Open { task: Ref, after: u32 },
    /// Change a pair's issue: the pair as it was, and as it is when GitHub
    /// has done it.
    Change { from: Pair, to: Pair },
}

impl Sent {
    /// The task it was about.
    pub fn uid(&self) -> &str {
        match &self.asked {
            Asked::Open { task, .. } => &task.id,
            Asked::Change { from, .. } => &from.uid,
        }
    }
}

/// A listing this soon after a request that was not answered can be from
/// before GitHub was done with it.
const SETTLES_WITHIN: chrono::Duration = chrono::Duration::minutes(1);

/// An issue opened this long before or after a request to open one is not
/// what came of it. A request is given up after 30 seconds, so the rest is
/// for the two clocks to differ by, and is what Kerberos allows them. With a
/// clock further off a lost issue is opened a second time, which can be seen
/// and undone; a wider window would take more of what other people open.
const OPENED_WITHIN: chrono::Duration = chrono::Duration::minutes(5);

/// Whether the issue was opened by `me` when `s` was sent. `me` is `None`
/// when GitHub does not say whose the token is; the time decides then.
fn opened_by(i: &Issue, s: &Sent, me: Option<&str>) -> bool {
    i.opened.as_ref().is_some_and(|o| {
        (o.at - s.at).abs() < OPENED_WITHIN && (me.is_none() || o.by.as_deref() == me)
    })
}

/// What an issue listing says of requests whose answers were lost.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Pairs as they would be had the answers come.
    pub pairs: Vec<Pair>,
    /// Tasks whose request cannot be told yet: leave them for a later pass.
    pub waiting: HashSet<String>,
}

/// Read the listing for what became of each request in `sent`. All of them
/// but the ones still `waiting` are to be forgotten after this: kept, one
/// would make a change made on GitHub later look like asst's own.
///
/// A field is agreed on only where the issue says exactly what it was sent,
/// so an issue changed by someone since still counts as moved. A new issue
/// is known by the title and the notes it was sent with, both, by its author
/// (`me`, whose token it is), by the time and by a number that was not in use
/// yet: any other issue can be someone else's, or one that was closed with an
/// earlier task of that title, and is paired by `plan` or not at all. The
/// task may have been renamed, completed or deleted by then, which is what
/// the merge with the pair made here is for. A pair that
/// is not the one the request was made from has been through a merge since,
/// by a build that keeps no requests, and stands.
pub fn settle(
    sent: &[Sent],
    issues: &[Issue],
    pairs: &[Pair],
    now: DateTime<Utc>,
    me: Option<&str>,
) -> Settled {
    let mut out = Settled::default();
    for s in sent {
        let early = (now - s.at).abs() < SETTLES_WITHIN;
        match &s.asked {
            Asked::Open { task: t, after } => {
                if pairs.iter().any(|p| p.uid == t.id) {
                    continue;
                }
                let came_of_it = |i: &&Issue| {
                    let mut taken = pairs.iter().chain(&out.pairs);
                    (i.id > *after && i.title == t.title && i.body == t.body)
                        && opened_by(i, s, me)
                        && !taken.any(|p| p.number == i.id)
                };
                // It can have been closed on GitHub since
                let open = issues.iter().filter(|i| i.open).find(came_of_it);
                match open.or_else(|| issues.iter().find(came_of_it)) {
                    Some(i) => out.pairs.push(opened(t, i)),
                    None if early => {
                        out.waiting.insert(t.id.clone());
                    }
                    None => {}
                }
            }
            Asked::Change { from, to } => {
                if !pairs.contains(from) {
                    continue;
                }
                let listed = issues.iter().find(|i| i.id == from.number);
                match listed.map(|i| said(from, to, i)) {
                    Some(settled) if settled == *to || !early => out.pairs.push(settled),
                    _ if early => {
                        out.waiting.insert(from.uid.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

/// The pair of a task and the issue that was opened for it as it was then. A
/// label can be missing, since GitHub drops those of someone who may not set
/// them, so the priority is agreed on only when the issue has it.
fn opened(task: &Ref, issue: &Issue) -> Pair {
    Pair {
        number: issue.id,
        uid: task.id.clone(),
        title: issue.title.clone(),
        open: true,
        body: issue.body.clone(),
        priority: match label_of(issue.priority) == label_of(task.priority) {
            true => task.priority,
            false => 0,
        },
    }
}

/// `from`, with each field `to` has where the issue says so.
fn said(from: &Pair, to: &Pair, i: &Issue) -> Pair {
    fn either<T: Clone + PartialEq>(from: &T, to: &T, issue: &T) -> T {
        if issue == to { to } else { from }.clone()
    }
    Pair {
        number: from.number,
        uid: from.uid.clone(),
        title: either(&from.title, &to.title, &i.title),
        open: either(&from.open, &to.open, &i.open),
        body: either(&from.body, &to.body, &i.body),
        priority: match label_of(i.priority) == label_of(to.priority) {
            true => to.priority,
            false => from.priority,
        },
    }
}

/// Whether an error is GitHub's answer that it did not do what was asked. A
/// lost connection is no answer, and a failure on GitHub's side (a 5xx) can
/// come after the change was made.
pub fn refused(e: &RemoteError) -> bool {
    match e {
        RemoteError::Network(_) | RemoteError::Protocol(_) => false,
        RemoteError::Status(n) => *n < 500,
        _ => true,
    }
}

impl Settled {
    /// Take back what was found of requests to open an issue, for when it
    /// could not be asked whose the issues are: their tasks wait. The issues
    /// that may be theirs, which are to get no task of their own meanwhile.
    pub fn leave_new(&mut self, sent: &[Sent]) -> HashSet<u32> {
        let new: HashSet<&str> = sent
            .iter()
            .filter(|s| matches!(s.asked, Asked::Open { .. }))
            .map(Sent::uid)
            .collect();
        self.waiting.extend(new.iter().map(|uid| uid.to_string()));
        let found = |p: &mut Pair| new.contains(p.uid.as_str());
        self.pairs.extract_if(.., found).map(|p| p.number).collect()
    }
}

/// What to change on one side; `None` leaves that field. The issue's labels
/// are given whole, its other labels already kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Change {
    pub title: Option<String>,
    pub open: Option<bool>,
    pub body: Option<Option<String>>,
    pub priority: Option<u8>,
    pub labels: Option<Vec<String>>,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.open.is_none()
            && self.body.is_none()
            && self.priority.is_none()
            && self.labels.is_none()
    }
}

/// What a `notes-replaced` row of the log keeps (its `data`): the notes a
/// task had, whole, before others took their place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacedNotes {
    /// The issue the task was paired with.
    pub number: u32,
    pub uid: String,
    pub notes: String,
}

impl ReplacedNotes {
    pub const KIND: &str = "notes-replaced";

    /// `None` for a row of any other kind.
    pub fn of(row: &LogRow) -> Option<ReplacedNotes> {
        let data = row.data.as_deref().filter(|_| row.kind == Self::KIND)?;
        serde_json::from_str(data).ok()
    }
}

/// Change the task and the issue, then remember what the two agree on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merge {
    pub task: Change,
    pub issue: Change,
    /// What the issue says now. With `task` done, the task differs from it
    /// only in what `issue` has yet to say, so this is the pair until GitHub
    /// has taken that: the next pass finds the same change to send, and
    /// nothing more to do to the task.
    pub seen: Pair,
    pub agreed: Pair,
    /// The task's notes, when `task` replaces them and GitHub never had
    /// them: nothing else keeps them.
    pub replaced: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// A pair where a side moved, or an open issue and an open task with the
    /// same title, to be paired.
    Merge(Box<Merge>),
    /// The task left the list: close the issue as not planned, unpair.
    CloseIssue { number: u32, uid: String },
    /// The issue left GitHub (deleted, transferred): complete the task, a
    /// repeating one for good, and unpair.
    CompleteTask { number: u32, uid: String },
    /// Both sides are done with each other; nothing to change.
    Unpair { number: u32, uid: String },
    /// An open issue with no task: make one, pair them.
    NewTask {
        number: u32,
        title: String,
        body: Option<String>,
        priority: u8,
    },
    /// An open task with no issue: open one, pair them.
    NewIssue {
        uid: String,
        title: String,
        body: Option<String>,
        priority: u8,
    },
}

impl Op {
    /// The task whose state the op was planned on.
    pub fn task(&self) -> Option<&str> {
        match self {
            Op::Merge(m) => Some(&m.agreed.uid),
            Op::CloseIssue { uid, .. }
            | Op::CompleteTask { uid, .. }
            | Op::Unpair { uid, .. }
            | Op::NewIssue { uid, .. } => Some(uid),
            Op::NewTask { .. } => None,
        }
    }
}

/// Whether a task may be published as an issue on the repo. A private repo
/// takes every task. A repo anyone can read takes only what was typed into
/// the list (in asst, on the phone, or an issue's own task): a task another
/// app filed there, such as a meeting's to-do from steno, chose the list
/// for its project, not for where the list is published.
pub fn publishable(private: bool, source: Option<&str>) -> bool {
    private
        || matches!(
            crate::api::origin_of(source, false),
            "asst" | "phone" | "github"
        )
}

/// Everything one pass changes, from every issue of the repo (a full
/// listing, pull requests left out), every task of the list, and the pairs.
pub fn plan(issues: &[Issue], tasks: &[Ref], pairs: &[Pair]) -> Vec<Op> {
    plan_holding(issues, tasks, pairs, &HashSet::new())
}

/// `plan`, keeping the tasks in `held` off the repo: none of them opens an
/// issue or is paired with one by title, so nothing of theirs is
/// published, and each stays a task. A pair made before is kept and merged
/// as before; holding a task back never closes or unpairs anything.
pub fn plan_holding(
    issues: &[Issue],
    tasks: &[Ref],
    pairs: &[Pair],
    held: &HashSet<&str>,
) -> Vec<Op> {
    let mut ops = Vec::new();
    let paired_numbers: HashSet<u32> = pairs.iter().map(|p| p.number).collect();
    let paired_uids: HashSet<&str> = pairs.iter().map(|p| p.uid.as_str()).collect();
    for p in pairs {
        let issue = issues.iter().find(|i| i.id == p.number);
        let task = tasks.iter().find(|t| t.id == p.uid);
        let op = match (issue, task) {
            (Some(i), Some(t)) => {
                // A pair made before issues were read this way can still
                // have the other line ends, which are no change of the issue.
                let base = Pair {
                    body: p.body.as_deref().map(plain_lines),
                    ..p.clone()
                };
                let m = merge(&base, i, t);
                let moved = !m.task.is_empty() || !m.issue.is_empty() || m.agreed != *p;
                moved.then(|| Op::Merge(Box::new(m)))
            }
            (Some(i), None) if i.open => Some(Op::CloseIssue {
                number: p.number,
                uid: p.uid.clone(),
            }),
            (None, Some(t)) if t.open => Some(Op::CompleteTask {
                number: p.number,
                uid: p.uid.clone(),
            }),
            (Some(_), None) | (None, _) => Some(Op::Unpair {
                number: p.number,
                uid: p.uid.clone(),
            }),
        };
        ops.extend(op);
    }
    let mut free: Vec<&Ref> = tasks
        .iter()
        .filter(|t| t.open && !paired_uids.contains(t.id.as_str()) && !held.contains(t.id.as_str()))
        .collect();
    let unpaired: Vec<&Issue> = issues
        .iter()
        .filter(|i| i.open && !paired_numbers.contains(&i.id))
        .collect();
    // Tasks can share a title. Every issue whose notes tell which of them it
    // is takes that one before any issue takes one by title alone, or the
    // tasks would get each other's notes.
    let mut take = |fits: &dyn Fn(&Ref) -> bool| {
        let at = free.iter().position(|t| fits(t))?;
        Some(free.remove(at))
    };
    let by_notes: Vec<Option<&Ref>> = unpaired
        .iter()
        .map(|i| take(&|t| t.title == i.title && t.body == i.body))
        .collect();
    // Notes that another task of the title has, done, held or paired as it may
    // be, are not this one's: by title alone they would replace its own.
    let anothers = |i: &Issue| {
        (tasks.iter()).any(|t| t.title == i.title && t.body == i.body && t.body.is_some())
    };
    for (i, by_notes) in unpaired.into_iter().zip(by_notes) {
        let by_title = || take(&|t| t.title == i.title && !anothers(i));
        match by_notes.or_else(by_title) {
            Some(t) => {
                // The title is all they agree on. Notes in the base would
                // make the side without any look like it cleared them.
                let base = Pair {
                    number: i.id,
                    uid: t.id.clone(),
                    title: i.title.clone(),
                    open: true,
                    body: None,
                    priority: 0,
                };
                ops.push(Op::Merge(Box::new(merge(&base, i, t))));
            }
            None => ops.push(Op::NewTask {
                number: i.id,
                title: i.title.clone(),
                body: i.body.clone(),
                priority: i.priority,
            }),
        }
    }
    ops.extend(free.into_iter().map(|t| Op::NewIssue {
        uid: t.id.clone(),
        title: t.title.clone(),
        body: t.body.clone(),
        priority: t.priority,
    }));
    ops
}

/// A pair's three-way merge, field by field: a side that moved from the
/// base wins, the issue when both did. Priorities are compared by their
/// label: Nextcloud's own app sets numbers that share one, and a task keeps
/// its number while the label is the same.
fn merge(p: &Pair, i: &Issue, t: &Ref) -> Merge {
    fn pick<T: Clone + PartialEq>(base: &T, issue: &T, task: &T) -> T {
        if issue != base { issue } else { task }.clone()
    }
    fn side<Id>(now: &Item<Id>, to: &Pair) -> Change {
        Change {
            title: (now.title != to.title).then(|| to.title.clone()),
            open: (now.open != to.open).then_some(to.open),
            body: (now.body != to.body).then(|| to.body.clone()),
            priority: (label_of(now.priority) != label_of(to.priority)).then_some(to.priority),
            labels: None,
        }
    }
    let level = priority_level;
    let agreed = Pair {
        number: p.number,
        uid: p.uid.clone(),
        title: pick(&p.title, &i.title, &t.title),
        open: pick(&p.open, &i.open, &t.open),
        body: pick(&p.body, &i.body, &t.body),
        priority: priority_from_level(pick(
            &level(p.priority),
            &level(i.priority),
            &level(t.priority),
        )),
    };
    let task = side(t, &agreed);
    let mut issue = side(i, &agreed);
    if issue.priority.is_some() {
        issue.labels = Some(labels_for(&i.labels, agreed.priority));
    }
    let replaced = (t.body.clone())
        .filter(|b| task.body.is_some() && t.body != p.body && !b.trim().is_empty());
    Merge {
        task,
        issue,
        seen: Pair {
            number: p.number,
            uid: p.uid.clone(),
            title: i.title.clone(),
            open: i.open,
            body: i.body.clone(),
            priority: i.priority,
        },
        agreed,
        replaced,
    }
}

/// What one look at a repo means for its link, given what is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Still the repo that is linked, nothing changed.
    Fine,
    /// Nothing is stored for this link yet and the name found the repo:
    /// remember its id (and its archived flag, without a log row).
    LearnId(u64),
    /// The repo is called `to` now. `witnessed` is that the link had an id
    /// and the record under it changed: this is an event. Without an id the
    /// old name merely redirects, the move is found after the fact, and the
    /// caller learns the record's id as it moves the link.
    Renamed { to: String, witnessed: bool },
    /// Archived or disabled since the last look.
    Archived,
    /// No longer archived or disabled.
    Unarchived,
    /// The name belongs to another repo (`found` is its id) than the one
    /// whose id is stored: deleted and made again, or the name was reused.
    /// Nothing on that repo is the linked project's.
    Replaced { found: u64 },
    /// The look settles nothing: no finding, no change.
    Unknown,
}

/// Judge one look at the repo linked as `linked`, whose stored id (if any)
/// and archived baseline (`None`: never observed) are given. One finding
/// per look, the one that matters most: another repo, then a new name, then
/// the archived flag.
///
/// A redirect names only an id, not the repo's new name, so a `Moved` alone
/// is not enough to rename by. The caller follows it with a look by that id
/// and judges the record, which is the "301 then record" case: with an id
/// stored, a `Moved` to another one is `Replaced` all the same.
pub fn judge(
    stored_id: Option<u64>,
    linked: &str,
    archived: Option<bool>,
    seen: &Observed,
) -> Verdict {
    let info = match seen {
        Observed::Record(info, _) => info,
        // The record behind the ETag is the one already judged.
        Observed::Unchanged if stored_id.is_some() => return Verdict::Fine,
        Observed::Moved { id } => {
            return match stored_id {
                Some(stored) if stored != *id => Verdict::Replaced { found: *id },
                _ => Verdict::Unknown,
            };
        }
        Observed::Unchanged | Observed::Missing | Observed::Denied { .. } | Observed::Failed => {
            return Verdict::Unknown;
        }
    };
    if let Some(stored) = stored_id
        && stored != info.id
    {
        return Verdict::Replaced { found: info.id };
    }
    if !info.full_name.eq_ignore_ascii_case(linked) {
        return Verdict::Renamed {
            to: info.full_name.clone(),
            witnessed: stored_id.is_some(),
        };
    }
    if stored_id.is_none() {
        return Verdict::LearnId(info.id);
    }
    let retired = info.archived || info.disabled;
    match archived {
        Some(false) if retired => Verdict::Archived,
        Some(true) if !retired => Verdict::Unarchived,
        // No baseline yet: first sight, stored without a finding.
        _ => Verdict::Fine,
    }
}

/// What asstd holds itself to when it looks after a link. They are here,
/// not in the daemon, so that `asst projects --json` says the numbers the
/// daemon uses and not a copy of them.
pub mod limits {
    /// Lists renamed by following a repo, in any hour, at most; a rename
    /// past it waits for the next pass.
    pub const RENAMES_PER_HOUR: usize = 3;
    /// A rename the list has not followed is given up on after this long.
    pub const MARKER_EXPIRES_DAYS: i64 = 30;
    /// A refusal that says nothing about when to come back (no
    /// `Retry-After`, no rate-limit reset) is waited out this long.
    pub const REFUSED_WAIT_MINUTES: i64 = 15;
    /// The longest a refusal's own wait is taken at: a rate limit resets
    /// within the hour, and a header that asks for more (or a clock that
    /// is off) must not park a link for days.
    pub const LONGEST_WAIT_MINUTES: i64 = 60;
    /// A repo whose id GitHub cannot find is asked for by its name this
    /// often at most, to tell a name taken by another repo from a repo that
    /// is gone.
    pub const NAME_LOOKUP_MINUTES: i64 = 60;
    /// A repo GitHub cannot find for this long gets a hint at `asst unlink`.
    pub const UNLINK_HINT_DAYS: i64 = 14;
}

/// Whether a renamed repo renames its list too (`follow_rename` in
/// `config.toml`): `List` only for a list named exactly for the old repo,
/// `Off` reports it and leaves the list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FollowRename {
    #[default]
    List,
    Off,
}

impl FollowRename {
    /// As `config.toml` and `asst settings` spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            FollowRename::List => "list",
            FollowRename::Off => "off",
        }
    }
}

/// Why a list keeps its name when its repo is renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepWhy {
    /// The list is not named exactly for the old repo: someone named it.
    Custom,
    /// The list already has the new repo's name.
    AlreadyNamed,
    /// Only the owner changed; the repo's name, and so the list's, did not.
    SameName,
    /// Another list has the new name (in any case).
    Clash,
    /// A shared list the user cannot write.
    ReadOnly,
    /// `config.inbox` is a list name; renaming it would lose the inbox.
    Inbox,
    /// `follow_rename = "off"`.
    Off,
    /// The new repo name has no name part to give a list.
    Empty,
}

/// The name part of `owner/repo`.
pub fn short(repo: &str) -> &str {
    repo.split_once('/').map_or(repo, |(_, name)| name)
}

/// The name the list takes when its repo `old` is now `new`, or why it
/// keeps its own. The list follows only if it is named exactly (byte for
/// byte) for the old repo; `other_names` are the other lists' names, and
/// the new name may not be any of them in any case, since Nextcloud lets
/// two lists share one. The first reason that applies is the one given:
/// `Off`, `Empty` and `SameName` (nothing to do or to say), then
/// `AlreadyNamed` and `Custom` (the list is not the repo's to rename), then
/// `Inbox`, `ReadOnly` and `Clash` (it is, but cannot be renamed).
pub fn follow_list_name(
    list_name: &str,
    old: &str,
    new: &str,
    other_names: &[impl AsRef<str>],
    is_inbox: bool,
    writable: bool,
    setting: FollowRename,
) -> Result<String, KeepWhy> {
    let (old, new) = (short(old), short(new));
    if setting == FollowRename::Off {
        return Err(KeepWhy::Off);
    }
    if old.is_empty() || new.is_empty() {
        return Err(KeepWhy::Empty);
    }
    if old.eq_ignore_ascii_case(new) {
        return Err(KeepWhy::SameName);
    }
    if list_name.to_lowercase() == new.to_lowercase() {
        return Err(KeepWhy::AlreadyNamed);
    }
    if list_name != old {
        return Err(KeepWhy::Custom);
    }
    if is_inbox {
        return Err(KeepWhy::Inbox);
    }
    if !writable {
        return Err(KeepWhy::ReadOnly);
    }
    if other_names
        .iter()
        .any(|n| n.as_ref().to_lowercase() == new.to_lowercase())
    {
        return Err(KeepWhy::Clash);
    }
    Ok(new.to_string())
}

/// `owner/repo`, as GitHub allows the two names.
pub fn valid_repo(repo: &str) -> bool {
    let name = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    matches!(repo.split_once('/'), Some((owner, name_)) if name(owner) && name(name_))
}

// ---------------------------------------------------------------------------
// The REST API.

const API: &str = "https://api.github.com";

pub struct GitHub {
    auth: HeaderValue,
    base: String,
    /// A shorter wait than the 30 seconds every request gets, so a test
    /// can see a timeout.
    #[cfg(any(test, feature = "testing"))]
    timeout: Option<Duration>,
}

/// A repository, named or numbered: the name changes with a rename, the id
/// does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target<'a> {
    Name(&'a str),
    Id(u64),
}

/// What a repository's record says, as far as asst reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    pub id: u64,
    pub full_name: String,
    pub archived: bool,
    pub disabled: bool,
    /// GitHub's `private`: readable only by those let in. False is
    /// public, and anyone can read its issues.
    pub private: bool,
}

/// One look at a repository: what GitHub answered, not what it means (that
/// is `judge`'s). An answer that settles nothing (a refusal, an error page, a
/// body that is not a record) stays one of the last three, never a finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    /// 200, with the record and its ETag.
    Record(RepoInfo, Option<String>),
    /// 304: the record is as it was when the ETag was given.
    Unchanged,
    /// 301 to `/repositories/<id>`: the name belongs to that repository now.
    Moved { id: u64 },
    /// 404 or 410. GitHub also says 404 to a private repo the token cannot
    /// see, so this is never evidence that the repository is gone.
    Missing,
    /// 403 or 429. `retry` is how long GitHub asked to wait, if it did: the
    /// `Retry-After` header, else until the window resets when none is left.
    Denied { retry: Option<Duration> },
    /// 5xx or an answer that is not a record. A dropped connection or a
    /// timeout is an `Err`, not this.
    Failed,
}

#[derive(Deserialize)]
struct RawRepo {
    id: u64,
    full_name: String,
    // Both are required: a record without them says nothing about either,
    // and a missing flag read as `false` would look like an un-archive.
    archived: bool,
    disabled: bool,
    // Required too: a record that does not say is no verdict, rather than
    // a guess either way about who can read the issues.
    private: bool,
}

#[derive(Deserialize)]
struct RawLabel {
    name: String,
}

#[derive(Deserialize)]
struct RawUser {
    login: String,
}

#[derive(Deserialize)]
struct RawIssue {
    number: u32,
    title: String,
    state: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    labels: Vec<RawLabel>,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    user: Option<RawUser>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

impl RawIssue {
    fn issue(self) -> Issue {
        let labels: Vec<String> = self.labels.into_iter().map(|l| l.name).collect();
        Issue {
            id: self.number,
            title: self.title,
            open: self.state == "open",
            // An empty body is no body, or the merge would chase its tail.
            body: (self.body)
                .filter(|b| !b.trim().is_empty())
                .map(|b| plain_lines(&b)),
            priority: priority_of(&labels),
            labels,
            opened: self.created_at.map(|at| Opened {
                at,
                by: self.user.map(|u| u.login),
            }),
        }
    }
}

impl GitHub {
    pub fn new(token: &str) -> Result<GitHub, RemoteError> {
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| RemoteError::Protocol("the GitHub token has invalid characters".into()))?;
        auth.set_sensitive(true);
        Ok(GitHub {
            auth,
            base: API.into(),
            #[cfg(any(test, feature = "testing"))]
            timeout: None,
        })
    }

    /// A client for another server, e.g. `testing::FakeGitHub`. Only tests
    /// have it: nothing the daemon runs can send the token elsewhere.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_base(token: &str, base: &str) -> Result<GitHub, RemoteError> {
        Ok(GitHub {
            base: base.trim_end_matches('/').into(),
            ..GitHub::new(token)?
        })
    }

    /// Give up on a request after `limit` instead of 30 seconds.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_timeout(self, limit: Duration) -> GitHub {
        GitHub {
            timeout: Some(limit),
            ..self
        }
    }

    // ponytail: each request builds its own client (and reads the system
    // certificates); keep one if polling many repos gets slow.
    async fn call(
        &self,
        method: Method,
        url: &str,
        body: Option<serde_json::Value>,
        etag: Option<&str>,
    ) -> Result<(StatusCode, http::HeaderMap, Vec<u8>), RemoteError> {
        let out = self.raw(method, url, body, etag).await?;
        match out.0 {
            s if s.is_success() || s == StatusCode::NOT_MODIFIED => Ok(out),
            s => Err(caldav::status_error(s)),
        }
    }

    /// `call` without judging the status.
    async fn raw(
        &self,
        method: Method,
        url: &str,
        body: Option<serde_json::Value>,
        etag: Option<&str>,
    ) -> Result<(StatusCode, http::HeaderMap, Vec<u8>), RemoteError> {
        let mut req = Request::builder()
            .method(method)
            .uri(url)
            .header(AUTHORIZATION, self.auth.clone())
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(e) = etag {
            req = req.header("If-None-Match", e);
        }
        let req = req
            .body(body.map(|b| b.to_string()).unwrap_or_default())
            .map_err(|e| RemoteError::Protocol(e.to_string()))?;
        #[cfg(any(test, feature = "testing"))]
        if let Some(limit) = self.timeout {
            // Built before the clock starts: reading the system certificates
            // can use up a short limit on a busy machine, and then no request
            // is ever sent (#30).
            let client = caldav::https_client()?;
            let sent = caldav::send_on(&client, req, caldav::USER_AGENT_VALUE);
            return tokio::time::timeout(limit, sent)
                .await
                .map_err(|_| RemoteError::Network("timed out".into()))?;
        }
        caldav::send(req).await
    }

    /// One look at a repository: by name, or by the id a rename leaves
    /// alone. With the `etag` of an earlier record, GitHub answers 304
    /// while it is unchanged, which it does not count against the rate
    /// limit. A dropped connection, a timeout and a rejected token are
    /// errors, as for every call here; every other answer is an `Observed`.
    pub async fn repo(
        &self,
        target: Target<'_>,
        etag: Option<&str>,
    ) -> Result<Observed, RemoteError> {
        let url = match target {
            Target::Name(name) => format!("{}/repos/{name}", self.base),
            Target::Id(id) => format!("{}/repositories/{id}", self.base),
        };
        let (status, headers, body) = self.raw(Method::GET, &url, None, etag).await?;
        observe(status, &headers, &body, epoch_secs())
    }

    /// Where `repo` is called now, if it was renamed or moved to another
    /// owner. GitHub answers the old name with a redirect to the
    /// repository's id, and the id's record has the name.
    pub async fn renamed(&self, repo: &str) -> Result<Option<String>, RemoteError> {
        let Observed::Moved { id } = self.repo(Target::Name(repo), None).await? else {
            return Ok(None);
        };
        match self.repo(Target::Id(id), None).await? {
            Observed::Record(info, _) => Ok(valid_repo(&info.full_name)
                .then_some(info.full_name)
                .filter(|n| n != repo)),
            Observed::Missing => Err(RemoteError::NotFound),
            Observed::Denied { .. } => Err(RemoteError::Status(403)),
            Observed::Unchanged | Observed::Moved { .. } | Observed::Failed => Err(
                RemoteError::Protocol("a redirect to a repository GitHub will not describe".into()),
            ),
        }
    }

    /// Every issue of `repo`, open and closed, pull requests left out, and
    /// the first page's ETag; `None` when `etag` still matches it.
    pub async fn issues(
        &self,
        repo: &str,
        etag: Option<&str>,
    ) -> Result<Option<(Vec<Issue>, Option<String>)>, RemoteError> {
        let mut url = format!(
            "{}/repos/{repo}/issues?state=all&sort=updated&direction=desc&per_page=100",
            self.base
        );
        let mut out = Vec::new();
        let mut first_etag = None;
        let mut first = true;
        loop {
            let (status, headers, body) = self
                .call(Method::GET, &url, None, etag.filter(|_| first))
                .await?;
            if status == StatusCode::NOT_MODIFIED {
                return Ok(None);
            }
            if first {
                first_etag = headers
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                first = false;
            }
            let page: Vec<RawIssue> = parse(&body)?;
            out.extend(
                page.into_iter()
                    .filter(|r| r.pull_request.is_none())
                    .map(RawIssue::issue),
            );
            match headers
                .get("link")
                .and_then(|v| v.to_str().ok())
                .and_then(next_page)
            {
                Some(next) => url = next,
                None => return Ok(Some((out, first_etag))),
            }
        }
    }

    pub async fn create(
        &self,
        repo: &str,
        title: &str,
        body: Option<&str>,
        priority: u8,
    ) -> Result<Issue, RemoteError> {
        let url = format!("{}/repos/{repo}/issues", self.base);
        let mut body_json = serde_json::json!({ "title": title });
        if let Some(b) = body.filter(|b| !b.trim().is_empty()) {
            body_json["body"] = b.into();
        }
        if let Some(p) = label_of(priority) {
            body_json["labels"] = serde_json::json!([p]);
        }
        let (_, _, body) = self.call(Method::POST, &url, Some(body_json), None).await?;
        Ok(parse::<RawIssue>(&body)?.issue())
    }

    /// Change an issue's title, body, labels or state. Closing says why:
    /// `completed`, or `not_planned` for a task deleted rather than done.
    pub async fn update(
        &self,
        repo: &str,
        number: u32,
        change: &Change,
        not_planned: bool,
    ) -> Result<(), RemoteError> {
        let url = format!("{}/repos/{repo}/issues/{number}", self.base);
        let mut body = serde_json::Map::new();
        if let Some(t) = &change.title {
            body.insert("title".into(), t.clone().into());
        }
        if let Some(b) = &change.body {
            // An empty body clears the issue's.
            body.insert("body".into(), b.clone().unwrap_or_default().into());
        }
        if let Some(labels) = &change.labels {
            body.insert("labels".into(), serde_json::json!(labels));
        }
        match change.open {
            Some(true) => {
                body.insert("state".into(), "open".into());
            }
            Some(false) => {
                body.insert("state".into(), "closed".into());
                let why = if not_planned {
                    "not_planned"
                } else {
                    "completed"
                };
                body.insert("state_reason".into(), why.into());
            }
            None => {}
        }
        self.call(Method::PATCH, &url, Some(body.into()), None)
            .await?;
        Ok(())
    }

    /// Whose token this is; `None` when GitHub does not say, as it does not
    /// for an app's. A rate limit is an error, a 403 too.
    pub async fn login(&self) -> Result<Option<String>, RemoteError> {
        let url = format!("{}/user", self.base);
        let (status, headers, body) = self.raw(Method::GET, &url, None, None).await?;
        match status.as_u16() {
            200 => Ok(Some(parse::<RawUser>(&body)?.login)),
            403 if retry_after(&headers, epoch_secs()).is_none() => Ok(None),
            404 => Ok(None),
            _ => Err(caldav::status_error(status)),
        }
    }

    /// Whether the issue is still in `repo`: a transferred one answers
    /// with a redirect, a deleted one 404 or 410.
    pub async fn exists(&self, repo: &str, number: u32) -> Result<bool, RemoteError> {
        let url = format!("{}/repos/{repo}/issues/{number}", self.base);
        match self.call(Method::GET, &url, None, None).await {
            Ok((s, _, _)) => Ok(s == StatusCode::OK),
            Err(RemoteError::NotFound | RemoteError::Status(301)) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, RemoteError> {
    serde_json::from_slice(body).map_err(|e| RemoteError::Protocol(e.to_string()))
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The answer to a repository lookup, read. `now` is the time in epoch
/// seconds, for a rate limit that says when it resets and not how long.
fn observe(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now: u64,
) -> Result<Observed, RemoteError> {
    Ok(match status.as_u16() {
        200 => match parse::<RawRepo>(body) {
            Ok(r) if valid_repo(&r.full_name) => Observed::Record(
                RepoInfo {
                    id: r.id,
                    full_name: r.full_name,
                    archived: r.archived,
                    disabled: r.disabled,
                    private: r.private,
                },
                header(headers, "etag").map(str::to_string),
            ),
            _ => {
                log::info!("GitHub's repository record is not one asst can read");
                Observed::Failed
            }
        },
        304 => Observed::Unchanged,
        301 => match header(headers, "location").and_then(repository_id) {
            Some(id) => Observed::Moved { id },
            None => {
                log::info!("GitHub redirected a repository to somewhere that is not an id");
                Observed::Failed
            }
        },
        404 | 410 => Observed::Missing,
        403 | 429 => Observed::Denied {
            retry: retry_after(headers, now),
        },
        // As for every other call: the daemon asks for the token again.
        401 => return Err(RemoteError::Unauthorized),
        n => {
            log::info!("GitHub answered {n} for a repository");
            Observed::Failed
        }
    })
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// How long a refusal asks to wait: `Retry-After` when it has one, else
/// until the window resets when no requests are left in it. A 403 that
/// shows only the window's headers (the token cannot see the repo) says
/// nothing about waiting.
fn retry_after(headers: &HeaderMap, now: u64) -> Option<Duration> {
    let number = |name| header(headers, name).and_then(|v| v.trim().parse::<u64>().ok());
    if let Some(secs) = number("retry-after") {
        return Some(Duration::from_secs(secs));
    }
    (number("x-ratelimit-remaining") == Some(0))
        .then(|| number("x-ratelimit-reset"))
        .flatten()
        .map(|reset| Duration::from_secs(reset.saturating_sub(now)))
}

/// The id in a redirect's `Location`: `…/repositories/<id>/…`.
fn repository_id(location: &str) -> Option<u64> {
    let rest = location.split_once("/repositories/")?.1;
    let digits = rest.split(['/', '?']).next()?;
    digits.parse().ok()
}

/// The `rel="next"` URL of a `Link` header.
fn next_page(link: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        rel.contains("rel=\"next\"").then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(number: u32, title: &str, open: bool) -> Issue {
        Item {
            id: number,
            title: title.into(),
            open,
            body: None,
            priority: 0,
            labels: vec![],
            opened: None,
        }
    }

    fn task(uid: &str, title: &str, open: bool) -> Ref {
        Item {
            id: uid.into(),
            title: title.into(),
            open,
            body: None,
            priority: 0,
            labels: vec![],
            opened: None,
        }
    }

    fn pair(number: u32, uid: &str, title: &str, open: bool) -> Pair {
        Pair {
            number,
            uid: uid.into(),
            title: title.into(),
            open,
            body: None,
            priority: 0,
        }
    }

    fn merged(task: Change, issue: Change, title: &str, open: bool) -> Op {
        merged_as(task, issue, pair(1, "a", title, open))
    }

    /// The merge that ends in `agreed`: the issue says that already, but for
    /// what `issue` changes, which was open, "Fix it" and empty before.
    fn merged_as(task: Change, issue: Change, agreed: Pair) -> Op {
        let mut seen = agreed.clone();
        if issue.title.is_some() {
            seen.title = "Fix it".into();
        }
        if issue.open.is_some() {
            seen.open = true;
        }
        if issue.body.is_some() {
            seen.body = None;
        }
        if issue.priority.is_some() {
            seen.priority = 0;
        }
        Op::Merge(Box::new(Merge {
            task,
            issue,
            seen,
            agreed,
            replaced: None,
        }))
    }

    fn title(t: &str) -> Change {
        Change {
            title: Some(t.into()),
            ..Change::default()
        }
    }

    fn state(open: bool) -> Change {
        Change {
            open: Some(open),
            ..Change::default()
        }
    }

    #[test]
    fn an_agreed_pair_is_left_alone() {
        let base = [pair(1, "a", "Fix it", true)];
        assert_eq!(
            plan(
                &[issue(1, "Fix it", true)],
                &[task("a", "Fix it", true)],
                &base
            ),
            []
        );
    }

    #[test]
    fn the_side_that_moved_wins() {
        let base = [pair(1, "a", "Fix it", true)];
        // Retitled on GitHub
        assert_eq!(
            plan(
                &[issue(1, "Fix", true)],
                &[task("a", "Fix it", true)],
                &base
            ),
            [merged(title("Fix"), Change::default(), "Fix", true)]
        );
        // Completed here
        assert_eq!(
            plan(
                &[issue(1, "Fix it", true)],
                &[task("a", "Fix it", false)],
                &base
            ),
            [merged(Change::default(), state(false), "Fix it", false)]
        );
        // Each side moved a different field: both go across
        assert_eq!(
            plan(
                &[issue(1, "Fix", true)],
                &[task("a", "Fix it", false)],
                &base
            ),
            [merged(title("Fix"), state(false), "Fix", false)]
        );
        // Both moved one field: the issue wins
        assert_eq!(
            plan(
                &[issue(1, "GitHub", true)],
                &[task("a", "Here", true)],
                &base
            ),
            [merged(title("GitHub"), Change::default(), "GitHub", true)]
        );
        // Both moved to the same place: only the base catches up
        assert_eq!(
            plan(&[issue(1, "Fix", false)], &[task("a", "Fix", false)], &base),
            [merged(Change::default(), Change::default(), "Fix", false)]
        );
    }

    #[test]
    fn a_side_gone_ends_the_pair() {
        let base = [pair(1, "a", "One", true), pair(2, "b", "Two", true)];
        // Task deleted: close its issue; closed already: just unpair
        assert_eq!(
            plan(&[issue(1, "One", true), issue(2, "Two", false)], &[], &base),
            [
                Op::CloseIssue {
                    number: 1,
                    uid: "a".into()
                },
                Op::Unpair {
                    number: 2,
                    uid: "b".into()
                }
            ]
        );
        // Issue gone: complete the open task; a completed one just unpairs
        assert_eq!(
            plan(
                &[],
                &[task("a", "One", true), task("b", "Two", false)],
                &base
            ),
            [
                Op::CompleteTask {
                    number: 1,
                    uid: "a".into()
                },
                Op::Unpair {
                    number: 2,
                    uid: "b".into()
                }
            ]
        );
        assert_eq!(
            plan(&[], &[], &base[..1]),
            [Op::Unpair {
                number: 1,
                uid: "a".into()
            }]
        );
    }

    #[test]
    fn unpaired_open_items_cross_over() {
        let issues = [
            issue(1, "Same", true),
            issue(2, "Only on GitHub", true),
            issue(3, "Closed", false),
        ];
        let tasks = [
            task("x", "Only here", true),
            task("y", "Same", true),
            task("z", "Done", false),
            task("w", "Same", true),
        ];
        assert_eq!(
            plan(&issues, &tasks, &[]),
            [
                merged_as(
                    Change::default(),
                    Change::default(),
                    pair(1, "y", "Same", true)
                ),
                Op::NewTask {
                    number: 2,
                    title: "Only on GitHub".into(),
                    body: None,
                    priority: 0
                },
                Op::NewIssue {
                    uid: "x".into(),
                    title: "Only here".into(),
                    body: None,
                    priority: 0
                },
                // One task per issue: the second "Same" gets its own
                Op::NewIssue {
                    uid: "w".into(),
                    title: "Same".into(),
                    body: None,
                    priority: 0
                },
            ]
        );
    }

    #[test]
    fn a_paired_task_is_not_adopted_again() {
        let base = [pair(1, "a", "Same", true)];
        let issues = [issue(1, "Same", true), issue(2, "Same", true)];
        assert_eq!(
            plan(&issues, &[task("a", "Same", true)], &base),
            [Op::NewTask {
                number: 2,
                title: "Same".into(),
                body: None,
                priority: 0
            }]
        );
    }

    #[test]
    fn notes_and_priority_cross_over_like_the_title() {
        let mut base = pair(1, "a", "Fix it", true);
        let mut i = issue(1, "Fix it", true);
        let mut t = task("a", "Fix it", true);
        // Notes written here, priority set on GitHub: both go across, and
        // the issue's P2 label is already what was agreed.
        t.body = Some("step one".into());
        i.priority = 5;
        i.labels = vec!["bug".into(), "P2".into()];
        assert_eq!(
            plan(&[i.clone()], &[t.clone()], &[base.clone()]),
            [merged_as(
                Change {
                    priority: Some(5),
                    ..Change::default()
                },
                Change {
                    body: Some(Some("step one".into())),
                    ..Change::default()
                },
                Pair {
                    body: Some("step one".into()),
                    priority: 5,
                    ..pair(1, "a", "Fix it", true)
                }
            )]
        );
        // Priority set here: the issue's labels are replaced whole, its
        // other labels kept.
        base.priority = 0;
        i.priority = 0;
        i.labels = vec!["bug".into()];
        t.priority = 5;
        t.body = None;
        assert_eq!(
            plan(&[i.clone()], &[t.clone()], &[base.clone()]),
            [merged_as(
                Change::default(),
                Change {
                    priority: Some(5),
                    labels: Some(vec!["bug".into(), "P2".into()]),
                    ..Change::default()
                },
                Pair {
                    body: None,
                    priority: 5,
                    ..pair(1, "a", "Fix it", true)
                }
            )]
        );
        // A body edited on GitHub comes back into the notes; the label
        // dropped there drops the priority here.
        i.body = Some("from the issue".into());
        i.labels = vec![];
        t.priority = 0;
        assert_eq!(
            plan(&[i], &[t], &[base]),
            [merged_as(
                Change {
                    body: Some(Some("from the issue".into())),
                    ..Change::default()
                },
                Change::default(),
                Pair {
                    body: Some("from the issue".into()),
                    priority: 0,
                    ..pair(1, "a", "Fix it", true)
                }
            )]
        );
    }

    #[test]
    fn a_pair_made_by_title_agrees_on_nothing_else() {
        // (the issue's notes, the task's; which stand, and which of the
        // task's are written down)
        for (there, here, stand, replaced) in [
            (Some("I"), None, Some("I"), None),
            (None, Some("T"), Some("T"), None),
            (Some("I"), Some("T"), Some("I"), Some("T")),
            (Some("S"), Some("S"), Some("S"), None),
        ] {
            let issue = Issue {
                body: there.map(str::to_string),
                ..issue(1, "Fix it", true)
            };
            let task = Ref {
                body: here.map(str::to_string),
                ..task("a", "Fix it", true)
            };
            let ops = plan(&[issue], &[task], &[]);
            let [Op::Merge(m)] = ops.as_slice() else {
                panic!("one merge: {ops:?}");
            };
            assert_eq!(
                (m.agreed.body.as_deref(), m.replaced.as_deref()),
                (stand, replaced),
                "{there:?} {here:?}"
            );
        }
    }

    #[test]
    fn of_one_title_the_notes_say_which_task_is_which_issue() {
        let issue = |n: u32, body: Option<&str>| Issue {
            body: body.map(str::to_string),
            ..issue(n, "Call", true)
        };
        let task = |uid: &str, body: Option<&str>| Ref {
            body: body.map(str::to_string),
            ..task(uid, "Call", true)
        };
        // Only c and 3 are left to the title. Having no notes is the same
        // notes too
        let ops = plan(
            &[issue(3, Some("Else")), issue(2, None), issue(1, Some("A"))],
            &[task("a", Some("A")), task("b", None), task("c", Some("C"))],
            &[],
        );
        let pairs: Vec<(u32, &str)> = ops
            .iter()
            .map(|op| match op {
                Op::Merge(m) => (m.agreed.number, m.agreed.uid.as_str()),
                op => panic!("only pairs: {op:?}"),
            })
            .collect();
        assert_eq!(pairs, [(3, "c"), (2, "b"), (1, "a")]);
    }

    #[test]
    fn a_new_issue_is_known_by_the_title_and_notes_it_was_sent_with() {
        let at = DateTime::from_timestamp(1_792_000_000, 0).unwrap();
        let call = |n: u32, body: &str, open: bool| Issue {
            body: Some(body.into()),
            opened: Some(Opened {
                at,
                by: Some("me".into()),
            }),
            ..issue(n, "Call", open)
        };
        let sent = |uid: &str, body: &str, after: u32| Sent {
            at,
            asked: Asked::Open {
                task: Ref {
                    body: Some(body.into()),
                    ..task(uid, "Call", true)
                },
                after,
            },
        };
        let sent = [
            sent("a", "Ann", 0),
            sent("b", "Ben", 0),
            sent("c", "Ben", 0),
            sent("d", "Dan", 0),
            sent("e", "Eve", 0),
            sent("f", "Fay", 0),
            // 9 was there before
            sent("g", "Gil", 9),
            sent("h", "Hal", 9),
        ];
        let issues = [
            call(10, "Hal", false),
            call(9, "Gil", false),
            call(7, "Fay", true),
            call(6, "Someone else", true),
            call(5, "Eve", true),
            // Closed long ago, or it would be his task that closes
            Issue {
                opened: Some(Opened {
                    at: at - chrono::Duration::days(9),
                    by: Some("me".into()),
                }),
                ..call(4, "Dan", false)
            },
            call(3, "Ben", true),
            call(2, "Ben", true),
            call(1, "Ann", true),
        ];
        // e has an issue by now, and so has 7 a task
        let pairs = [pair(8, "e", "Call", true), pair(7, "x", "Call", true)];
        let found = |now: DateTime<Utc>| {
            let out = settle(&sent, &issues, &pairs, now, Some("me"));
            let pairs: Vec<(u32, String)> =
                out.pairs.into_iter().map(|p| (p.number, p.uid)).collect();
            let mut waiting: Vec<String> = out.waiting.into_iter().collect();
            waiting.sort();
            (pairs, waiting)
        };
        let known = vec![
            (1, "a".into()),
            (3, "b".into()),
            (2, "c".into()),
            (10, "h".into()),
        ];
        assert_eq!(
            found(at + chrono::Duration::seconds(59)),
            (known.clone(), vec!["d".into(), "f".into(), "g".into()])
        );
        assert_eq!(
            found(at + chrono::Duration::seconds(60)),
            (known.clone(), vec![])
        );
        // A clock set back must not make it wait for the day to come again
        assert_eq!(found(at - chrono::Duration::hours(1)), (known, vec![]));
    }

    #[test]
    fn a_public_repo_takes_only_what_was_typed_into_the_list() {
        // (repo is private, the task's source, may it open an issue)
        for (private, source, may) in [
            (true, Some("steno:20250314-093000/send-draft"), true),
            (true, None, true),
            (false, None, true),                // typed on the phone
            (false, Some("asst:abc123"), true), // typed in asst
            (false, Some("gh:7"), true),        // an issue's own task
            (false, Some("steno:20250314-093000/send-draft"), false),
            (false, Some("learn:neuro/42"), false), // any other app
            (false, Some("steno"), false),
        ] {
            assert_eq!(publishable(private, source), may, "{private} {source:?}");
        }
    }

    #[test]
    fn a_held_task_opens_no_issue_and_is_not_adopted() {
        let tasks = [
            task("meeting", "Send the draft", true),
            task("typed", "Fix the plot", true),
        ];
        let held = HashSet::from(["meeting"]);
        // Only the typed task opens an issue
        assert_eq!(
            plan_holding(&[], &tasks, &[], &held),
            [Op::NewIssue {
                uid: "typed".into(),
                title: "Fix the plot".into(),
                body: None,
                priority: 0,
            }]
        );
        // An issue that happens to share its title is not paired with it:
        // a pair would carry the task's notes to the issue next pass. The
        // issue gets a task of its own instead.
        assert_eq!(
            plan_holding(&[issue(4, "Send the draft", true)], &tasks[..1], &[], &held),
            [Op::NewTask {
                number: 4,
                title: "Send the draft".into(),
                body: None,
                priority: 0,
            }]
        );
        // Held back again on every pass: nothing is remembered
        assert_eq!(plan_holding(&[], &tasks[..1], &[], &held), []);
        // Unheld, it is published as before
        assert_eq!(plan(&[], &tasks[..1], &[]).len(), 1);
    }

    #[test]
    fn holding_back_never_undoes_a_pair() {
        // Paired before the gate: it keeps syncing, and is not closed as
        // if the task had left the list.
        let base = [pair(1, "a", "Send the draft", true)];
        let held = HashSet::from(["a"]);
        let issues = [issue(1, "Send the draft", true)];
        let open = [task("a", "Send the draft", true)];
        assert_eq!(plan_holding(&issues, &open, &base, &held), []);
        let done = [task("a", "Send the draft", false)];
        assert_eq!(
            plan_holding(&issues, &done, &base, &held),
            [merged(
                Change::default(),
                state(false),
                "Send the draft",
                false
            )]
        );
    }

    #[test]
    fn repo_names() {
        for good in ["jaehho/asst", "a-b/c.d_e", "o/.github"] {
            assert!(valid_repo(good), "{good}");
        }
        for bad in ["asst", "/asst", "jaehho/", "a/b/c", "a/..", "a b/c", ""] {
            assert!(!valid_repo(bad), "{bad}");
        }
    }

    #[test]
    fn a_redirect_names_the_repository_by_id() {
        assert_eq!(
            repository_id("https://api.github.com/repositories/1379104135/issues?state=all"),
            Some(1379104135)
        );
        assert_eq!(
            repository_id("https://api.github.com/repositories/42"),
            Some(42)
        );
        assert_eq!(repository_id("https://api.github.com/repos/a/b"), None);
        assert_eq!(
            repository_id("https://api.github.com/repositories/x/y"),
            None
        );
    }

    #[test]
    fn next_links() {
        let link = r#"<https://api.github.com/repositories/1/issues?page=2>; rel="next", <https://api.github.com/repositories/1/issues?page=5>; rel="last""#;
        assert_eq!(
            next_page(link).as_deref(),
            Some("https://api.github.com/repositories/1/issues?page=2")
        );
        assert_eq!(next_page(r#"<https://x/?page=1>; rel="prev""#), None);
    }
}

#[cfg(test)]
mod repo_tests {
    use super::*;
    use crate::testing::{FakeGitHub, Reply};

    // Answers recorded from api.github.com with a read-only GET and the
    // owner's token, then cut to the fields asst reads (no timestamps,
    // counts, descriptions or URL templates) and the headers it uses.
    const LAB: &str = include_str!("../tests/fixtures/github/lab-by-id.http");
    const ARCHIVED: &str = include_str!("../tests/fixtures/github/mail-digest-archived.http");
    const MOVED: &str = include_str!("../tests/fixtures/github/champalimaud-moved.http");
    const NOT_FOUND: &str = include_str!("../tests/fixtures/github/not-found.http");

    const LAB_ID: u64 = 1379104005;
    const LAB_ETAG: &str = "\"45affe4b62fa7f4bcef84f988e8f0267fd85a1ef28e90592f8fcbe38f24ecb2e\"";

    /// A recorded answer: the status line, headers, a blank line, the body.
    fn recorded(text: &str) -> (StatusCode, HeaderMap, String) {
        let (head, body) = text
            .split_once("\n\n")
            .expect("a blank line before the body");
        let mut lines = head.lines();
        let code = lines.next().unwrap().split(' ').nth(1).unwrap();
        let mut headers = HeaderMap::new();
        for line in lines {
            let (name, value) = line.split_once(": ").unwrap();
            headers.append(
                http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        (code.parse().unwrap(), headers, body.to_string())
    }

    fn observed(text: &str) -> Observed {
        let (status, headers, body) = recorded(text);
        observe(status, &headers, body.as_bytes(), 0).unwrap()
    }

    fn lab() -> RepoInfo {
        RepoInfo {
            id: LAB_ID,
            full_name: "jaehho/lab".into(),
            archived: false,
            disabled: false,
            private: true,
        }
    }

    fn answer(
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
        now: u64,
    ) -> Result<Observed, RemoteError> {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.append(
                http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        observe(
            StatusCode::from_u16(status).unwrap(),
            &map,
            body.as_bytes(),
            now,
        )
    }

    #[test]
    fn the_recorded_answers_read_as_observations() {
        assert_eq!(
            observed(LAB),
            Observed::Record(lab(), Some(LAB_ETAG.into()))
        );
        let Observed::Record(archived, _) = observed(ARCHIVED) else {
            panic!("a record");
        };
        assert_eq!(
            archived,
            RepoInfo {
                id: 1379104203,
                full_name: "jaehho/mail-digest".into(),
                archived: true,
                disabled: false,
                private: true,
            }
        );
        // The old name answers with a redirect to the id, nothing more
        assert_eq!(observed(MOVED), Observed::Moved { id: LAB_ID });
        assert_eq!(observed(NOT_FOUND), Observed::Missing);
    }

    #[test]
    fn an_answer_that_settles_nothing_is_not_a_finding() {
        let none = |status| answer(status, &[], "", 0).unwrap();
        assert_eq!(none(304), Observed::Unchanged);
        for gone in [404, 410] {
            assert_eq!(none(gone), Observed::Missing);
        }
        for broken in [500, 502, 503, 418, 451, 307, 302] {
            assert_eq!(none(broken), Observed::Failed, "{broken}");
        }
        // The same error as every other call: the daemon asks for a token
        assert!(matches!(
            answer(401, &[], "", 0),
            Err(RemoteError::Unauthorized)
        ));
        // A 301 that is not to an id, a body that is not a record
        let elsewhere = [("location", "https://api.github.com/repos/jaehho/lab")];
        assert_eq!(answer(301, &elsewhere, "", 0).unwrap(), Observed::Failed);
        assert_eq!(answer(301, &[], "", 0).unwrap(), Observed::Failed);
        for body in [
            "",
            "<html>",
            "[]",
            r#"{"id":1,"full_name":"jaehho/lab","archived":false}"#,
            r#"{"id":1,"full_name":"jaehho/lab","disabled":false}"#,
            r#"{"id":1,"full_name":"lab","archived":false,"disabled":false}"#,
            r#"{"id":"1","full_name":"jaehho/lab","archived":false,"disabled":false}"#,
            // Says nothing about who can read it
            r#"{"id":1,"full_name":"jaehho/lab","archived":false,"disabled":false}"#,
        ] {
            assert_eq!(
                answer(200, &[], body, 0).unwrap(),
                Observed::Failed,
                "{body}"
            );
        }
        // Disabled counts as a flag of its own
        let disabled =
            r#"{"id":1,"full_name":"a/b","archived":false,"disabled":true,"private":false}"#;
        let Observed::Record(info, etag) = answer(200, &[], disabled, 0).unwrap() else {
            panic!("a record");
        };
        assert!(info.disabled && !info.archived && !info.private && etag.is_none());
    }

    #[test]
    fn a_refusal_says_when_to_come_back_only_when_it_does() {
        let denied = |status, headers: &[(&str, &str)]| match answer(status, headers, "", 1000) {
            Ok(Observed::Denied { retry }) => retry,
            other => panic!("{other:?}"),
        };
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(denied(429, &[("retry-after", "60")]), secs(60));
        assert_eq!(denied(403, &[("retry-after", "7")]), secs(7));
        // No requests left: wait for the window
        let spent = [
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1090"),
        ];
        assert_eq!(denied(403, &spent), secs(90));
        assert_eq!(denied(429, &spent), secs(90));
        // Retry-After is the more exact of the two
        let both = [
            ("retry-after", "5"),
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1090"),
        ];
        assert_eq!(denied(403, &both), secs(5));
        // A reset in the past: come back now
        let past = [("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "900")];
        assert_eq!(denied(403, &past), secs(0));
        // A plain 403 with the window's headers (requests left) is the
        // token not seeing the repo, not a reason to wait
        let plain = [
            ("x-ratelimit-remaining", "4990"),
            ("x-ratelimit-reset", "1090"),
        ];
        assert_eq!(denied(403, &plain), None);
        assert_eq!(denied(403, &[]), None);
        assert_eq!(denied(429, &[("retry-after", "soon")]), None);
    }

    fn lab_body() -> String {
        recorded(LAB).2
    }

    #[tokio::test]
    async fn a_repo_is_read_by_name_and_by_id() {
        let fake = FakeGitHub::start().await;
        fake.reply("GET", "/repos/jaehho/lab", Reply::json(200, &lab_body()));
        fake.reply(
            "GET",
            "/repositories/1379104005",
            Reply::json(200, &lab_body()),
        );
        let gh = GitHub::with_base("tok", &fake.base()).unwrap();

        let by_name = gh.repo(Target::Name("jaehho/lab"), None).await.unwrap();
        assert_eq!(by_name, Observed::Record(lab(), None));
        let by_id = gh.repo(Target::Id(LAB_ID), None).await.unwrap();
        assert_eq!(by_id, Observed::Record(lab(), None));

        let seen = fake.seen();
        assert_eq!(
            seen.iter().map(|r| r.target.as_str()).collect::<Vec<_>>(),
            ["/repos/jaehho/lab", "/repositories/1379104005"]
        );
        // The token goes to the base it was given, and no ETag was sent
        assert!(seen.iter().all(|r| r.method == "GET"
            && r.header("authorization") == Some("Bearer tok")
            && r.header("if-none-match").is_none()));
    }

    #[tokio::test]
    async fn an_etag_that_still_matches_costs_a_304() {
        let fake = FakeGitHub::start().await;
        fake.etagged("/repositories/1379104005", LAB_ETAG, &lab_body());
        let gh = GitHub::with_base("tok", &fake.base()).unwrap();

        let first = gh.repo(Target::Id(LAB_ID), None).await.unwrap();
        assert_eq!(first, Observed::Record(lab(), Some(LAB_ETAG.into())));
        let second = gh.repo(Target::Id(LAB_ID), Some(LAB_ETAG)).await.unwrap();
        assert_eq!(second, Observed::Unchanged);
        // A stale ETag gets the record again
        let stale = gh.repo(Target::Id(LAB_ID), Some("\"old\"")).await.unwrap();
        assert_eq!(stale, Observed::Record(lab(), Some(LAB_ETAG.into())));

        let sent: Vec<Option<&str>> = fake
            .seen()
            .iter()
            .map(|r| r.header("if-none-match").map(|_| "sent"))
            .collect();
        assert_eq!(sent, [None, Some("sent"), Some("sent")]);
        let seen = fake.seen();
        assert_eq!(seen[1].header("if-none-match"), Some(LAB_ETAG));
        assert_eq!(fake.count("/repositories/1379104005"), 3);
    }

    #[tokio::test]
    async fn the_old_name_redirects_to_the_id_and_the_id_has_the_name() {
        let fake = FakeGitHub::start().await;
        let (_, headers, body) = recorded(MOVED);
        let location = headers["location"]
            .to_str()
            .unwrap()
            .replace(API, &fake.base());
        fake.reply(
            "GET",
            "/repos/jaehho/champalimaud",
            Reply::json(301, &body).header("location", &location),
        );
        fake.reply(
            "GET",
            "/repositories/1379104005",
            Reply::json(200, &lab_body()),
        );
        fake.reply("GET", "/repos/jaehho/lab", Reply::json(200, &lab_body()));
        let gh = GitHub::with_base("tok", &fake.base()).unwrap();

        let moved = gh
            .repo(Target::Name("jaehho/champalimaud"), None)
            .await
            .unwrap();
        assert_eq!(moved, Observed::Moved { id: LAB_ID });
        assert_eq!(fake.seen().len(), 1);

        // renamed() asks the name, then the id it was sent to
        assert_eq!(
            gh.renamed("jaehho/champalimaud").await.unwrap().as_deref(),
            Some("jaehho/lab")
        );
        assert_eq!(fake.count("/repos/jaehho/champalimaud"), 2);
        assert_eq!(fake.count("/repositories/1379104005"), 1);

        // A repo that was not renamed is one request, and no answer
        assert_eq!(gh.renamed("jaehho/lab").await.unwrap(), None);
        assert_eq!(fake.count("/repos/jaehho/lab"), 1);
        assert_eq!(fake.count("/repositories/1379104005"), 1);
    }

    #[tokio::test]
    async fn renamed_is_an_error_when_the_id_cannot_be_read() {
        let fake = FakeGitHub::start().await;
        let location = format!("{}/repositories/42", fake.base());
        fake.reply(
            "GET",
            "/repos/a/old",
            Reply::status(301).header("location", &location),
        );
        let gh = GitHub::with_base("tok", &fake.base()).unwrap();
        // The id answers 404 (nothing routed)
        assert!(matches!(
            gh.renamed("a/old").await,
            Err(RemoteError::NotFound)
        ));
        fake.reply("GET", "/repositories/42", Reply::status(500));
        assert!(matches!(
            gh.renamed("a/old").await,
            Err(RemoteError::Protocol(_))
        ));
        fake.reply("GET", "/repositories/42", Reply::status(403));
        assert!(matches!(
            gh.renamed("a/old").await,
            Err(RemoteError::Status(403))
        ));
    }

    #[tokio::test]
    async fn refusals_and_errors_come_through_as_observations() {
        let fake = FakeGitHub::start().await;
        fake.reply(
            "GET",
            "/repos/a/gone",
            Reply::json(404, &recorded(NOT_FOUND).2),
        );
        fake.reply("GET", "/repos/a/hidden", Reply::status(410));
        fake.reply(
            "GET",
            "/repos/a/limited",
            Reply::json(403, "{}").header("retry-after", "30"),
        );
        fake.reply(
            "GET",
            "/repos/a/slow",
            Reply::status(429).header("retry-after", "120"),
        );
        fake.reply("GET", "/repos/a/broken", Reply::json(500, "oops"));
        fake.reply("GET", "/repos/a/denied", Reply::status(401));
        let gh = GitHub::with_base("tok", &fake.base()).unwrap();
        let look = |name: &'static str| {
            let gh = &gh;
            async move { gh.repo(Target::Name(name), None).await }
        };

        assert_eq!(look("a/gone").await.unwrap(), Observed::Missing);
        assert_eq!(look("a/hidden").await.unwrap(), Observed::Missing);
        assert_eq!(
            look("a/limited").await.unwrap(),
            Observed::Denied {
                retry: Some(Duration::from_secs(30))
            }
        );
        assert_eq!(
            look("a/slow").await.unwrap(),
            Observed::Denied {
                retry: Some(Duration::from_secs(120))
            }
        );
        assert_eq!(look("a/broken").await.unwrap(), Observed::Failed);
        assert!(matches!(
            look("a/denied").await,
            Err(RemoteError::Unauthorized)
        ));
        // One request each: nothing here retries by itself
        assert_eq!(fake.seen().len(), 6);
    }

    #[tokio::test]
    async fn a_refused_connection_is_an_error_not_a_finding() {
        let gh = GitHub::with_base("tok", &FakeGitHub::refused_base().await).unwrap();
        let err = gh.repo(Target::Id(LAB_ID), None).await.unwrap_err();
        assert!(matches!(err, RemoteError::Network(_)), "{err:?}");
        // renamed() cannot tell either, and says so the same way
        assert!(matches!(
            gh.renamed("a/b").await,
            Err(RemoteError::Network(_))
        ));
    }

    #[tokio::test]
    async fn a_server_that_never_answers_is_a_timeout_not_a_finding() {
        let fake = FakeGitHub::start().await;
        fake.reply("GET", "/repositories/1379104005", Reply::hang());
        let gh = GitHub::with_base("tok", &fake.base())
            .unwrap()
            .with_timeout(Duration::from_secs(1));
        let err = gh.repo(Target::Id(LAB_ID), None).await.unwrap_err();
        assert!(
            matches!(&err, RemoteError::Network(m) if m == "timed out"),
            "{err:?}"
        );
        let listed = fake
            .count_within("/repositories/1379104005", 1, Duration::from_secs(10))
            .await;
        assert_eq!(listed, 1);
    }

    #[test]
    fn the_real_endpoint_is_the_default() {
        let gh = GitHub::new("tok").unwrap();
        assert_eq!(gh.base, "https://api.github.com");
        let local = GitHub::with_base("tok", "http://127.0.0.1:9/").unwrap();
        assert_eq!(local.base, "http://127.0.0.1:9");
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    fn rec(id: u64, name: &str, archived: bool, disabled: bool) -> Observed {
        Observed::Record(
            RepoInfo {
                id,
                full_name: name.into(),
                archived,
                disabled,
                private: false,
            },
            None,
        )
    }

    fn live(id: u64, name: &str) -> Observed {
        rec(id, name, false, false)
    }

    fn renamed(to: &str, witnessed: bool) -> Verdict {
        Verdict::Renamed {
            to: to.into(),
            witnessed,
        }
    }

    /// One row of the table: the stored id, the linked name and the
    /// archived baseline, what was seen, and the verdict.
    struct Row {
        why: &'static str,
        id: Option<u64>,
        archived: Option<bool>,
        seen: Observed,
        verdict: Verdict,
    }

    fn row(
        why: &'static str,
        id: Option<u64>,
        archived: Option<bool>,
        seen: Observed,
        verdict: Verdict,
    ) -> Row {
        Row {
            why,
            id,
            archived,
            seen,
            verdict,
        }
    }

    #[test]
    fn a_look_at_a_repo_is_judged_against_what_is_stored() {
        let moved = Observed::Moved { id: 7 };
        let denied = Observed::Denied {
            retry: Some(Duration::from_secs(60)),
        };
        let rows = [
            // Fine
            row(
                "same id, same name, same flag",
                Some(7),
                Some(false),
                live(7, "jaehho/lab"),
                Verdict::Fine,
            ),
            row(
                "the name in another case is the same name",
                Some(7),
                Some(false),
                live(7, "Jaehho/LAB"),
                Verdict::Fine,
            ),
            row(
                "a 304 is the record already judged",
                Some(7),
                Some(false),
                Observed::Unchanged,
                Verdict::Fine,
            ),
            row(
                "archived before and still",
                Some(7),
                Some(true),
                rec(7, "jaehho/lab", true, false),
                Verdict::Fine,
            ),
            // Learning
            row(
                "found by name with nothing stored",
                None,
                None,
                live(7, "jaehho/lab"),
                Verdict::LearnId(7),
            ),
            row(
                "found by name, archived, with nothing stored",
                None,
                None,
                rec(7, "jaehho/lab", true, false),
                Verdict::LearnId(7),
            ),
            // Renamed
            row(
                "same id, another full name",
                Some(7),
                Some(false),
                live(7, "jaehho/lab"),
                renamed("jaehho/lab", true),
            ),
            row(
                "301 then the record, no id stored",
                None,
                None,
                live(7, "jaehho/lab"),
                renamed("jaehho/lab", false),
            ),
            row(
                "301 to the stored id then the record",
                Some(7),
                None,
                live(7, "other/lab"),
                renamed("other/lab", true),
            ),
            // Archived
            row(
                "archived since the last look",
                Some(7),
                Some(false),
                rec(7, "jaehho/lab", true, false),
                Verdict::Archived,
            ),
            row(
                "disabled counts as archived",
                Some(7),
                Some(false),
                rec(7, "jaehho/lab", false, true),
                Verdict::Archived,
            ),
            row(
                "unarchived since the last look",
                Some(7),
                Some(true),
                live(7, "jaehho/lab"),
                Verdict::Unarchived,
            ),
            row(
                "first sight of an archived repo is not an event",
                Some(7),
                None,
                rec(7, "jaehho/lab", true, false),
                Verdict::Fine,
            ),
            row(
                "first sight of a live repo is not either",
                Some(7),
                None,
                live(7, "jaehho/lab"),
                Verdict::Fine,
            ),
            // Replaced: the name lookup made after the id was Missing
            row(
                "the name answers a record with another id",
                Some(7),
                Some(false),
                live(9, "jaehho/lab"),
                Verdict::Replaced { found: 9 },
            ),
            row(
                "the name answers a 301 to another id",
                Some(7),
                Some(false),
                Observed::Moved { id: 9 },
                Verdict::Replaced { found: 9 },
            ),
            row(
                "another id outranks a new name",
                Some(7),
                Some(false),
                live(9, "jaehho/elsewhere"),
                Verdict::Replaced { found: 9 },
            ),
            // Unknown
            row(
                "404 with an id",
                Some(7),
                Some(false),
                Observed::Missing,
                Verdict::Unknown,
            ),
            row(
                "404 without",
                None,
                None,
                Observed::Missing,
                Verdict::Unknown,
            ),
            row(
                "403 or 429 with an id",
                Some(7),
                Some(true),
                denied.clone(),
                Verdict::Unknown,
            ),
            row("403 without", None, None, denied, Verdict::Unknown),
            row(
                "5xx with an id",
                Some(7),
                Some(false),
                Observed::Failed,
                Verdict::Unknown,
            ),
            row(
                "5xx without",
                None,
                None,
                Observed::Failed,
                Verdict::Unknown,
            ),
            row(
                "a 304 with nothing stored has no record behind it",
                None,
                None,
                Observed::Unchanged,
                Verdict::Unknown,
            ),
            row(
                "a bare 301 to the stored id cannot name the repo",
                Some(7),
                Some(false),
                moved.clone(),
                Verdict::Unknown,
            ),
            row(
                "a bare 301 with nothing stored either",
                None,
                None,
                moved,
                Verdict::Unknown,
            ),
        ];
        for r in rows {
            // The link is called "jaehho/lab" in every row but the renames,
            // which name the repo it was before.
            let linked = match r.verdict {
                Verdict::Renamed { .. } => "jaehho/champalimaud",
                _ => "jaehho/lab",
            };
            assert_eq!(
                judge(r.id, linked, r.archived, &r.seen),
                r.verdict,
                "{}",
                r.why
            );
        }
    }

    #[test]
    fn a_repo_that_comes_back_is_a_finding_once_per_flip() {
        let flag =
            |archived, baseline| judge(Some(7), "a/b", baseline, &rec(7, "a/b", archived, false));
        assert_eq!(flag(true, Some(false)), Verdict::Archived);
        // The baseline moves with the finding, so the next look is Fine
        assert_eq!(flag(true, Some(true)), Verdict::Fine);
        assert_eq!(flag(false, Some(true)), Verdict::Unarchived);
        assert_eq!(flag(false, Some(false)), Verdict::Fine);
    }

    fn follow(list: &str, old: &str, new: &str) -> Result<String, KeepWhy> {
        follow_list_name(
            list,
            old,
            new,
            &["Work", "Home"],
            false,
            true,
            FollowRename::List,
        )
    }

    #[test]
    fn an_exactly_named_list_follows_its_repo() {
        assert_eq!(
            follow("champalimaud", "jaehho/champalimaud", "jaehho/lab"),
            Ok("lab".to_string())
        );
        // To another owner at the same time
        assert_eq!(
            follow("asst", "jaehho/asst", "org/tasks"),
            Ok("tasks".into())
        );
        // A new name that only looks like another list's
        assert_eq!(follow("a", "o/a", "o/Workshop"), Ok("Workshop".into()));
    }

    #[test]
    fn a_list_keeps_its_name_and_says_why() {
        let (old, new) = ("jaehho/champalimaud", "jaehho/lab");
        let cases = [
            (
                "a name someone chose",
                follow("Lab work", old, new),
                KeepWhy::Custom,
            ),
            (
                "a case someone chose",
                follow("Champalimaud", old, new),
                KeepWhy::Custom,
            ),
            ("a prefix of it", follow("champ", old, new), KeepWhy::Custom),
            (
                "a name with a space",
                follow("champalimaud ", old, new),
                KeepWhy::Custom,
            ),
            (
                "the list is not the repo's at all",
                follow("Work", old, new),
                KeepWhy::Custom,
            ),
            (
                "already the new name",
                follow("lab", old, new),
                KeepWhy::AlreadyNamed,
            ),
            (
                "already the new name in another case",
                follow("Lab", old, new),
                KeepWhy::AlreadyNamed,
            ),
            (
                "an owner-only transfer",
                follow("champalimaud", "jaehho/champalimaud", "org/champalimaud"),
                KeepWhy::SameName,
            ),
            (
                "an owner-only transfer, list already named for it",
                follow("lab", "jaehho/lab", "org/lab"),
                KeepWhy::SameName,
            ),
            (
                "an owner-only transfer, custom list",
                follow("Lab work", "jaehho/lab", "org/lab"),
                KeepWhy::SameName,
            ),
            (
                "a clash",
                follow_list_name(
                    "champalimaud",
                    old,
                    new,
                    &["lab"],
                    false,
                    true,
                    FollowRename::List,
                ),
                KeepWhy::Clash,
            ),
            (
                "a clash in any case",
                follow_list_name(
                    "champalimaud",
                    old,
                    new,
                    &["Work", "LAB"],
                    false,
                    true,
                    FollowRename::List,
                ),
                KeepWhy::Clash,
            ),
            (
                "the inbox",
                follow_list_name(
                    "champalimaud",
                    old,
                    new,
                    &["Work"],
                    true,
                    true,
                    FollowRename::List,
                ),
                KeepWhy::Inbox,
            ),
            (
                "a list the user cannot write",
                follow_list_name(
                    "champalimaud",
                    old,
                    new,
                    &["Work"],
                    false,
                    false,
                    FollowRename::List,
                ),
                KeepWhy::ReadOnly,
            ),
            (
                "the setting is off",
                follow_list_name(
                    "champalimaud",
                    old,
                    new,
                    &["Work"],
                    false,
                    true,
                    FollowRename::Off,
                ),
                KeepWhy::Off,
            ),
            (
                "no name part",
                follow("champalimaud", old, "jaehho/"),
                KeepWhy::Empty,
            ),
            (
                "no name at all",
                follow("champalimaud", old, ""),
                KeepWhy::Empty,
            ),
            (
                "no old name part",
                follow("", "jaehho/", new),
                KeepWhy::Empty,
            ),
        ];
        for (why, got, want) in cases {
            assert_eq!(got, Err(want), "{why}");
        }
    }

    #[test]
    fn the_first_reason_that_applies_is_the_one_given() {
        let (old, new) = ("jaehho/champalimaud", "jaehho/lab");
        let ask = |list, others: &[&str], inbox, writable, setting| {
            follow_list_name(list, old, new, others, inbox, writable, setting)
        };
        // Off outranks everything
        assert_eq!(
            ask("Custom", &["lab"], true, false, FollowRename::Off),
            Err(KeepWhy::Off)
        );
        // A list that is not the repo's to rename is Custom before it is
        // read-only, the inbox or in a clash
        assert_eq!(
            ask("Custom", &["lab"], true, false, FollowRename::List),
            Err(KeepWhy::Custom)
        );
        // Of the three that stop a list that is the repo's: inbox, then
        // read-only, then the clash
        assert_eq!(
            ask("champalimaud", &["lab"], true, false, FollowRename::List),
            Err(KeepWhy::Inbox)
        );
        assert_eq!(
            ask("champalimaud", &["lab"], false, false, FollowRename::List),
            Err(KeepWhy::ReadOnly)
        );
        assert_eq!(
            ask("champalimaud", &["lab"], false, true, FollowRename::List),
            Err(KeepWhy::Clash)
        );
        // The list's own name among the others changes nothing
        assert_eq!(
            ask(
                "champalimaud",
                &["champalimaud"],
                false,
                true,
                FollowRename::List
            ),
            Ok("lab".to_string())
        );
    }

    #[test]
    fn the_names_are_the_repo_halves() {
        assert_eq!(short("jaehho/lab"), "lab");
        assert_eq!(short("lab"), "lab");
        assert_eq!(short("jaehho/"), "");
        assert_eq!(short(""), "");
        assert_eq!(FollowRename::default(), FollowRename::List);
    }
}
