//! Linked GitHub repos, one pass at a time in this one task: at start, when
//! links or tasks change, and every sync interval. Each pass begins by
//! looking at the repo itself (the id a rename leaves alone, its name, its
//! archived flag) and reads its issues only when that is the repo that was
//! linked. The first page's ETag is kept per repo, so a quiet repo costs
//! requests that GitHub doesn't count against the rate limit. A link that has
//! followed its repo to a new name then hands its list to `follow`, which may
//! rename the list to match.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, MutexGuard};
use std::time::Duration;

use asst_core::api::LinkState;
use asst_core::caldav::RemoteError;
use asst_core::github::{
    self, Asked, Change, GitHub, Issue, Observed, Op, Pair, Ref, ReplacedNotes, RepoInfo, Sent,
    Target, Verdict, limits,
};
use asst_core::store::{GH_LOG_KEEP, GhLinkRow, NewLog, Store};
use asst_core::task::{Edit, Task};
use chrono::{DateTime, Utc};

use crate::daemon::{Daemon, Error, Result};
use crate::follow::{self, ListNames};

/// A refusal that says nothing about when to come back is waited out this
/// long.
const REFUSED_WAIT: chrono::Duration = chrono::Duration::minutes(limits::REFUSED_WAIT_MINUTES);

/// A refusal's own wait is taken at no more than this. `now + wait` is also
/// a date that has to exist: a header with a number of seconds past the end
/// of the calendar would otherwise end the task.
const LONGEST_WAIT: chrono::Duration = chrono::Duration::minutes(limits::LONGEST_WAIT_MINUTES);

/// A repo whose id GitHub cannot find is asked for by its name this often
/// at most, to tell a name taken by another repo from a repo that is gone.
const NAME_LOOKUP_EVERY: chrono::Duration = chrono::Duration::minutes(limits::NAME_LOOKUP_MINUTES);

/// Who made a log row.
pub const AUTO: &str = "auto";

/// What is true of every conflict, and the way out.
const CONFLICT_NEXT: &str = "Nothing was changed, and this link's issues are not read until \
                             one of the two links is removed (asst unlink OWNER/REPO).";

/// What the GitHub task remembers between rounds. None of it survives a
/// restart: it only saves requests, and what a restart forgets is looked at
/// again.
#[derive(Default)]
struct Memory {
    /// repo → (the first page's ETag, every issue as of it)
    issues: HashMap<String, (String, Vec<Issue>)>,
    /// repo id → (the ETag of its record, the record)
    records: HashMap<u64, (String, RepoInfo)>,
    /// repo → no request before then: GitHub asked to be left alone
    waits: HashMap<String, DateTime<Utc>>,
    /// repo → when its name was last asked for after its id was not found
    lookups: HashMap<String, DateTime<Utc>>,
    /// repo → how many of its list's tasks were last kept off it, so the
    /// journal says so when the number changes, not every pass
    held: HashMap<String, usize>,
}

/// How a round ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Round {
    /// Every link was looked at.
    Done,
    /// The connection was lost; the rest wait for the next round.
    Offline,
    /// GitHub rejected the token.
    Rejected,
}

/// What the look at a link's repo lets its pass do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// It is the linked repo: read its issues.
    Go,
    /// It is the linked repo, and the link has just moved to its new name:
    /// its issues wait for the next round.
    Moved,
    /// Not now: it is not the linked repo, or could not be told.
    Stop,
}

pub async fn run(daemon: Arc<Daemon>) {
    let mut client: Option<GitHub> = None;
    let mut memory = Memory::default();
    let mut warned = false;
    loop {
        let links = daemon.store().gh_links().unwrap_or_default();
        if !links.is_empty() && client.is_none() {
            client = match token().await.map(|t| GitHub::new(&t)) {
                Some(Ok(gh)) => Some(gh),
                Some(Err(e)) => {
                    log::warn!("{e}");
                    None
                }
                None => {
                    if !warned {
                        log::warn!(
                            "no GitHub token (GITHUB_TOKEN or `gh auth login`); linked repos wait"
                        );
                    }
                    warned = true;
                    None
                }
            };
        }
        if client.is_none() {
            for (repo, _) in &links {
                daemon.gh_pass_done(
                    repo,
                    Err("no GitHub token (GITHUB_TOKEN, or `gh auth login`)".into()),
                );
            }
        }
        if let Some(gh) = &client
            && round(&daemon, gh, &*daemon, &mut memory, Utc::now()).await == Round::Rejected
        {
            client = None;
        }
        let interval = Duration::from_secs(daemon.config().interval.max(15));
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = daemon.wake_github.notified() => {}
        }
    }
}

/// `$GITHUB_TOKEN`, or what `gh` is signed in with.
async fn token() -> Option<String> {
    if let Ok(t) = std::env::var("GITHUB_TOKEN")
        && !t.trim().is_empty()
    {
        return Some(t.trim().to_string());
    }
    let out = tokio::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .await
        .ok()?;
    let t = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !t.is_empty()).then_some(t)
}

/// The time in a round. `round` is what a test can move; what has passed
/// since is read off the wall clock, which goes on while the laptop sleeps,
/// as an `Instant` does not.
#[derive(Debug, Clone, Copy)]
struct Clock {
    round: DateTime<Utc>,
    began: DateTime<Utc>,
}

impl Clock {
    fn now(&self) -> DateTime<Utc> {
        self.round + (Utc::now() - self.began)
    }
}

/// Every link once: look at its repo, and if that is the linked repo, sync
/// its issues. A link that fails does not stop the ones after it, but a lost
/// connection or a rejected token does, since nothing else will get through.
/// `lists` is the server's lists, for a list that follows a renamed repo.
/// `now` is a parameter so a test can move the clock.
async fn round(
    daemon: &Daemon,
    gh: &GitHub,
    lists: &impl ListNames,
    memory: &mut Memory,
    now: DateTime<Utc>,
) -> Round {
    let clock = Clock {
        round: now,
        began: Utc::now(),
    };
    let links = daemon.store().gh_link_rows().unwrap_or_default();
    for row in &links {
        match link_round(daemon, gh, lists, memory, row, clock).await {
            Ok(true) => daemon.gh_pass_done(&row.repo, Ok(())),
            Ok(false) => {}
            Err(Error::Remote(RemoteError::Unauthorized)) => {
                log::warn!("GitHub rejected the token; asking for it again next round");
                daemon.gh_pass_done(&row.repo, Err("GitHub rejected the token".into()));
                return Round::Rejected;
            }
            Err(Error::Remote(RemoteError::Network(m))) => {
                log::info!("GitHub offline: {m}");
                return Round::Offline;
            }
            Err(e) => {
                log::warn!("syncing {}: {e}", row.repo);
                daemon.gh_pass_done(&row.repo, Err(e.to_string()));
            }
        }
    }
    Round::Done
}

/// One link: whether its issues were synced. A link that is the repo, or
/// has just followed it to a new name, goes on to its list: the name the list
/// has been waiting to take. That step is the list side's and never an error
/// here, so Nextcloud being out of reach cannot end GitHub's round.
async fn link_round(
    daemon: &Daemon,
    gh: &GitHub,
    lists: &impl ListNames,
    memory: &mut Memory,
    row: &GhLinkRow,
    clock: Clock,
) -> Result<bool> {
    let now = clock.round;
    let (gate, private) = identify(daemon, gh, memory, row, now).await?;
    let synced = match gate {
        Gate::Go => pass(daemon, gh, memory, row, private, clock).await,
        Gate::Moved | Gate::Stop => Ok(false),
    };
    // The list's name is not the issues' business: a listing that fails
    // (issues turned off, a token that cannot read them) must not leave the
    // rename to expire. A lost connection or a rejected token is GitHub's
    // round ending, as before.
    let lost = matches!(&synced, Err(Error::Remote(e)) if e.is_fatal());
    if gate != Gate::Stop && !lost {
        follow::follow(daemon, lists, &row.list, now).await;
    }
    synced
}

/// Look at the link's repo and judge it against what is stored. Nothing is
/// read from a repo that is not confirmed to be the linked one: a repo made
/// again under an old name would otherwise have its issues merged with the
/// old tasks, and the tasks whose numbers it lacks completed. Also whether
/// the record says the repo is private; a look without a record says it is
/// not, which only keeps more off the repo.
async fn identify(
    daemon: &Daemon,
    gh: &GitHub,
    memory: &mut Memory,
    row: &GhLinkRow,
    now: DateTime<Utc>,
) -> Result<(Gate, bool)> {
    let repo = row.repo.as_str();
    // A wait is never longer than LONGEST_WAIT: one that seems to be is from
    // before the clock was set back, and is over
    if (memory.waits.get(repo)).is_some_and(|until| now < *until && *until - now <= LONGEST_WAIT) {
        return Ok((Gate::Stop, false));
    }
    memory.waits.remove(repo);
    let Some(seen) = look(gh, memory, row, now).await? else {
        return Ok((Gate::Stop, false));
    };
    let private = matches!(&seen, Observed::Record(info, _) if info.private);
    let baseline = row.archived.map(|t| t > 0);
    let verdict = github::judge(row.repo_id, repo, baseline, &seen);
    let gate = apply_verdict(daemon, memory, row, verdict, &seen, now)?;
    // What the window says about a task kept off the repo comes from here
    if gate == Gate::Go && matches!(seen, Observed::Record(..)) {
        daemon.gh_visibility(repo, private);
    }
    Ok((gate, private))
}

/// Do what a verdict calls for, and say whether the link's issues may be
/// read. The only things changed are the link itself (its id, its name, its
/// archived baseline, a rename marker) and the log; the list is not touched.
fn apply_verdict(
    daemon: &Daemon,
    memory: &mut Memory,
    row: &GhLinkRow,
    verdict: Verdict,
    seen: &Observed,
    now: DateTime<Utc>,
) -> Result<Gate> {
    let repo = row.repo.as_str();
    let record = match seen {
        Observed::Record(info, _) => Some(info),
        _ => None,
    };
    match (verdict, record) {
        (Verdict::Fine, info) => {
            first_sight(daemon, row, info, now)?;
            daemon.gh_release(repo);
            Ok(Gate::Go)
        }
        (Verdict::LearnId(id), info) => {
            if !daemon.store().gh_learn_id(repo, id)? {
                return duplicate_id(daemon, row, id, now);
            }
            // Nothing the person asked for changes, so the log has no row for
            // it; the journal says it happened
            log::info!("{repo} is GitHub repository {id}; a rename of it will be followed");
            first_sight(daemon, row, info, now)?;
            daemon.gh_release(repo);
            Ok(Gate::Go)
        }
        (Verdict::Archived | Verdict::Unarchived, Some(info)) => {
            retire(daemon, row, info.archived || info.disabled, now)?;
            daemon.gh_release(repo);
            Ok(Gate::Go)
        }
        (Verdict::Renamed { to, witnessed }, Some(info)) => {
            rename(daemon, memory, row, &to, info.id, witnessed, now)
        }
        (Verdict::Replaced { found }, _) => replaced(daemon, row, found, now),
        _ => Ok(unsettled(daemon, memory, row, seen, now)),
    }
}

/// What GitHub says about the linked repo, by its id when it is known, else
/// by its name; `None` when there is nothing new to learn. A 304 is read as
/// the record its ETag came with, a redirect from the old name is followed
/// to the repo's record, and an id GitHub cannot find is checked against the
/// name (at most once an hour), since a repo made again under the name has
/// a different id.
async fn look(
    gh: &GitHub,
    memory: &mut Memory,
    row: &GhLinkRow,
    now: DateTime<Utc>,
) -> std::result::Result<Option<Observed>, RemoteError> {
    let repo = row.repo.as_str();
    let mut seen = match row.repo_id {
        Some(id) => {
            let etag = memory.records.get(&id).map(|(etag, _)| etag.as_str());
            gh.repo(Target::Id(id), etag).await?
        }
        None => gh.repo(Target::Name(repo), None).await?,
    };
    match &seen {
        Observed::Record(info, Some(etag)) => {
            memory.records.insert(info.id, (etag.clone(), info.clone()));
        }
        Observed::Record(info, None) => {
            memory.records.remove(&info.id);
        }
        _ => {}
    }
    let again = match (&seen, row.repo_id) {
        // A 304 answers an ETag that was sent. With no record to be
        // unchanged from, nothing was confirmed: not a look at all.
        (Observed::Unchanged, Some(id)) => Some(
            memory
                .records
                .get(&id)
                .map_or(Observed::Failed, |(_, info)| {
                    Observed::Record(info.clone(), None)
                }),
        ),
        (Observed::Moved { id }, None) => Some(gh.repo(Target::Id(*id), None).await?),
        (Observed::Missing, Some(_)) => {
            // (a lookup from the clock's future is from before it was set back)
            if memory
                .lookups
                .get(repo)
                .is_some_and(|at| now >= *at && now - *at < NAME_LOOKUP_EVERY)
            {
                return Ok(None);
            }
            let named = gh.repo(Target::Name(repo), None).await?;
            // An answer that settled nothing is asked for again next round.
            if !matches!(named, Observed::Denied { .. } | Observed::Failed) {
                memory.lookups.insert(repo.to_string(), now);
            }
            Some(named)
        }
        _ => None,
    };
    if let Some(next) = again {
        seen = next;
    }
    // Whatever 304 is left answered a request that sent no ETag (a name
    // lookup, or a proxy in between): nothing was said about the repo
    if seen == Observed::Unchanged {
        seen = Observed::Failed;
    }
    Ok(Some(seen))
}

/// A link looked at for the first time takes the repo's archived flag as its
/// baseline, without a log row: an archived repo met on the first look is
/// the state of things, not an event.
fn first_sight(
    daemon: &Daemon,
    row: &GhLinkRow,
    info: Option<&RepoInfo>,
    now: DateTime<Utc>,
) -> Result<()> {
    if let (None, Some(info)) = (row.archived, info) {
        let retired = info.archived || info.disabled;
        daemon.store().gh_set_archived(&row.repo, retired, now)?;
    }
    Ok(())
}

/// The repo was archived (or disabled) or is live again since the last look:
/// one log row, then the new baseline. The row is written first, so a crash
/// between the two writes a duplicate that `log_once` leaves out, never
/// loses the row.
fn retire(daemon: &Daemon, row: &GhLinkRow, retired: bool, now: DateTime<Utc>) -> Result<()> {
    let (kind, text) = if retired {
        (
            "repo-archived",
            format!("{} is archived on GitHub", row.repo),
        )
    } else {
        (
            "repo-unarchived",
            format!("{} is no longer archived on GitHub", row.repo),
        )
    };
    let store = daemon.store();
    let new = log_once(
        &store,
        &NewLog {
            at: now,
            repo: &row.repo,
            list: Some(&row.list),
            kind,
            text: &text,
            data: None,
            by: AUTO,
        },
    )?;
    store.gh_set_archived(&row.repo, retired, now)?;
    drop(store);
    if new {
        log::info!("{text}");
    }
    Ok(())
}

/// The repo is called `to` now. Its link and pairs move at once, and the
/// rest of the pass waits for the next round, which is woken. A witnessed
/// rename (the link had the repo's id) leaves a marker that the list has a
/// rename to follow; an unwitnessed one (found after the fact, through the
/// old name's redirect) learns the id as it moves and sets none. Nothing
/// moves onto a link that is already there.
fn rename(
    daemon: &Daemon,
    memory: &mut Memory,
    row: &GhLinkRow,
    to: &str,
    id: u64,
    witnessed: bool,
    now: DateTime<Utc>,
) -> Result<Gate> {
    let repo = row.repo.as_str();
    let store = daemon.store();
    let rows = store.gh_link_rows()?;
    let taken = rows
        .iter()
        .find(|r| r.repo != repo && r.repo.eq_ignore_ascii_case(to));
    let same_id = rows
        .iter()
        .find(|r| r.repo != repo && r.repo_id == Some(id));
    if let Some(other) = taken.or(same_id) {
        let name = store
            .find_list(&other.list)
            .map_or_else(|_| other.list.clone(), |l| l.name);
        drop(store);
        let note = match taken {
            Some(_) => format!(
                "{repo} is now {to}, but {to} is already linked to {name:?}. {CONFLICT_NEXT}"
            ),
            None => format!(
                "{repo} is now {to}, but the same repository (GitHub id {id}) is linked as {}. \
                 {CONFLICT_NEXT}",
                other.repo
            ),
        };
        let data = serde_json::json!({ "to": to, "id": id, "other": other.repo });
        return conflict(daemon, row, note, &data, now);
    }
    let text = if witnessed {
        format!("{repo} is now {to} (GitHub id {id}); the link moved with it")
    } else {
        format!(
            "{repo} is now {to} (GitHub id {id}), found after the fact; the link moved with it, \
             and the list is left as it is (asst projects says whether to rename it)"
        )
    };
    let data = serde_json::json!({
        "from": repo,
        "to": to,
        "id": id,
        "witnessed": witnessed,
    })
    .to_string();
    let log = NewLog {
        at: now,
        repo: to,
        list: Some(&row.list),
        kind: "repo-renamed",
        text: &text,
        data: Some(&data),
        by: AUTO,
    };
    if store.gh_rename(repo, to, witnessed.then_some(now), Some(&log))? && !witnessed {
        store.gh_learn_id(to, id)?;
    }
    drop(store);
    memory.issues.remove(repo);
    memory.waits.remove(repo);
    memory.lookups.remove(repo);
    log::info!("{repo} is now {to}");
    daemon.wake_github.notify_one();
    Ok(Gate::Moved)
}

/// The name now belongs to another repo than the linked one (made again
/// after a delete, or the name reused): nothing it holds is the project's.
fn replaced(daemon: &Daemon, row: &GhLinkRow, found: u64, now: DateTime<Utc>) -> Result<Gate> {
    let repo = row.repo.as_str();
    let note = match row.repo_id {
        Some(stored) => format!(
            "{repo} is a different repository now (GitHub id {found}, not {stored}), so its \
             issues are not read. To follow the new one, unlink {repo} and link it again; the \
             list's open tasks then become issues there"
        ),
        None => format!("{repo} is a different repository now (GitHub id {found})"),
    };
    let data = serde_json::json!({ "found": found, "stored": row.repo_id }).to_string();
    let new = log_once(
        &daemon.store(),
        &NewLog {
            at: now,
            repo,
            list: Some(&row.list),
            kind: "repo-replaced",
            text: &note,
            data: Some(&data),
            by: AUTO,
        },
    )?;
    if new {
        log::warn!("{note}");
    }
    daemon.gh_hold(repo, LinkState::Replaced, note, now);
    Ok(Gate::Stop)
}

/// The repo's id is already another link's: two links to one repo. Neither
/// is changed.
fn duplicate_id(daemon: &Daemon, row: &GhLinkRow, id: u64, now: DateTime<Utc>) -> Result<Gate> {
    let repo = row.repo.as_str();
    let holder = daemon
        .store()
        .gh_link_rows()?
        .into_iter()
        .find(|r| r.repo != repo && r.repo_id == Some(id));
    let Some(other) = holder else {
        // Unlinked meanwhile, or given an id elsewhere: nothing to say.
        return Ok(Gate::Stop);
    };
    let note = format!(
        "{repo} is the same GitHub repository (id {id}) as {}, which is linked too. {CONFLICT_NEXT}",
        other.repo
    );
    let data = serde_json::json!({ "id": id, "other": other.repo });
    conflict(daemon, row, note, &data, now)
}

/// Two links, one repo: say so once, hold this link, change nothing.
fn conflict(
    daemon: &Daemon,
    row: &GhLinkRow,
    note: String,
    data: &serde_json::Value,
    now: DateTime<Utc>,
) -> Result<Gate> {
    let new = log_once(
        &daemon.store(),
        &NewLog {
            at: now,
            repo: &row.repo,
            list: Some(&row.list),
            kind: "rename-conflict",
            text: &note,
            data: Some(&data.to_string()),
            by: AUTO,
        },
    )?;
    if new {
        log::warn!("{note}");
    }
    daemon.gh_hold(&row.repo, LinkState::Conflict, note, now);
    Ok(Gate::Stop)
}

/// A look that settles nothing is no finding and changes nothing stored: the
/// pass is skipped, and the link says why. Not finding the repo is shown as
/// such, but is never taken for a deletion.
fn unsettled(
    daemon: &Daemon,
    memory: &mut Memory,
    row: &GhLinkRow,
    seen: &Observed,
    now: DateTime<Utc>,
) -> Gate {
    let repo = row.repo.as_str();
    match seen {
        Observed::Missing => daemon.gh_hold(
            repo,
            LinkState::Unreachable,
            "GitHub cannot find it: deleted, or the token cannot see it".into(),
            now,
        ),
        Observed::Denied { retry } => {
            let wait = retry
                .and_then(|d| chrono::Duration::from_std(d).ok())
                .map_or(REFUSED_WAIT, |d| d.min(LONGEST_WAIT));
            let until = now + wait;
            memory.waits.insert(repo.to_string(), until);
            let at = until.with_timezone(&daemon.zone()).format("%H:%M");
            daemon.gh_pass_done(
                repo,
                Err(format!(
                    "GitHub refused to describe {repo} (a rate limit, or the token cannot see it); trying again at {at}"
                )),
            );
        }
        _ => daemon.gh_pass_done(
            repo,
            Err(format!("GitHub's answer about {repo} could not be used")),
        ),
    }
    Gate::Stop
}

/// Write a log row unless the repo's newest row already says the same: a
/// finding that holds across rounds is logged once, and one that comes back
/// after something else happened is logged again.
fn log_once(store: &Store, row: &NewLog) -> Result<bool> {
    let newest = store.gh_log_recent(Some(row.repo), 1)?;
    if newest
        .first()
        .is_some_and(|n| n.kind == row.kind && n.data.as_deref() == row.data)
    {
        return Ok(false);
    }
    store.gh_log_add(row)?;
    Ok(true)
}

/// A task as `plan` takes it.
fn item(task: &Task) -> Ref {
    Ref {
        id: task.uid.clone(),
        title: task.summary.clone(),
        open: task.is_open(),
        // Blank notes are none, as they are in an issue
        body: (task.description.as_deref())
            .filter(|d| !d.trim().is_empty())
            .map(github::plain_lines),
        priority: task.priority,
        labels: Vec::new(),
        opened: None,
    }
}

/// One repo against its list: whether it got to the end. It stops when the
/// repo is unlinked, or linked to another list, and is not at the end while
/// a task waits for word of a request GitHub did not answer. An op that
/// fails is left for the next pass, its pair as it was, and the rest go on;
/// the pass then ends in an error that says how many failed. A lost
/// connection stops it.
/// On a repo that is not `private`, a task another app filed opens no issue
/// (`github::publishable`).
async fn pass(
    daemon: &Daemon,
    gh: &GitHub,
    memory: &mut Memory,
    row: &GhLinkRow,
    private: bool,
    clock: Clock,
) -> Result<bool> {
    let (repo, list) = (row.repo.as_str(), row.list.as_str());
    let unanswered = daemon.store().gh_sent(repo)?;
    let opening = |s: &Sent| matches!(s.asked, Asked::Open { .. });
    let me = match unanswered.iter().any(opening) {
        true => gh.login().await,
        false => Ok(None),
    };
    let (me, unknown) = match me {
        Ok(me) => (me, None),
        Err(RemoteError::Unauthorized) => return Err(RemoteError::Unauthorized.into()),
        Err(e) => (None, Some(e)),
    };
    let etag = memory.issues.get(repo).map(|(e, _)| e.as_str());
    let listed = clock.now();
    let fetched = match gh.issues(repo, etag).await {
        // Moved since the repo was looked at (a 304 can be minutes old):
        // look again next round, with no ETag to be answered by. Not
        // sooner, since nothing has changed that would make it end.
        Err(RemoteError::Status(301)) => {
            if let Some(id) = row.repo_id {
                memory.records.remove(&id);
            }
            return Err(Error::Invalid(
                "GitHub moved the repository while its issues were read; looking again".into(),
            ));
        }
        other => other?,
    };
    let issues = match fetched {
        Some((issues, Some(etag))) => {
            memory
                .issues
                .insert(repo.to_string(), (etag, issues.clone()));
            issues
        }
        Some((issues, None)) => {
            memory.issues.remove(repo);
            issues
        }
        None => match memory.issues.get(repo) {
            Some((_, issues)) => issues.clone(),
            // A 304 answers an ETag that was sent; none was
            None => {
                return Err(Error::Invalid(
                    "GitHub said the issues are unchanged, and was not asked".into(),
                ));
            }
        },
    };
    let (ops, planned_on, all_told) = {
        let Some(store) = if_linked(daemon, repo, list)? else {
            return Ok(false);
        };
        let pairs = store.gh_pairs(repo)?;
        let mut settled = github::settle(&unanswered, &issues, &pairs, listed, me.as_deref());
        let unsure = match &unknown {
            Some(_) => settled.leave_new(&unanswered),
            None => HashSet::new(),
        };
        for pair in &settled.pairs {
            store.gh_pair(repo, pair)?;
        }
        for s in unanswered {
            if !settled.waiting.contains(s.uid()) {
                store.gh_answered(repo, s.uid())?;
            }
        }
        let rows = store.list_tasks(list)?;
        let tasks: Vec<Ref> = rows.iter().map(|r| item(&r.task)).collect();
        let pairs = store.gh_pairs(repo)?;
        let anyway = daemon.gh_publish_anyway(repo);
        let held: HashSet<&str> = rows
            .iter()
            .filter(|r| !github::publishable(private, r.task.source.as_deref()))
            .filter(|r| !anyway.contains(&r.task.uid))
            .map(|r| r.task.uid.as_str())
            .collect();
        let mut ops = github::plan_holding(&issues, &tasks, &pairs, &held);
        ops.retain(|op| match op {
            Op::NewTask { number, .. } => !unsure.contains(number),
            op => !op.task().is_some_and(|uid| settled.waiting.contains(uid)),
        });
        let waiting = tasks
            .iter()
            .filter(|t| t.open && held.contains(t.id.as_str()))
            .filter(|t| !pairs.iter().any(|p| p.uid == t.id))
            .count();
        if memory.held.insert(repo.to_string(), waiting).unwrap_or(0) != waiting && waiting > 0 {
            log::info!(
                "{repo} is public: {waiting} task(s) another app filed into its list stay \
                 tasks and open no issue (`asst publish ID` opens one)"
            );
        }
        let newest = issues.iter().map(|i| i.id).max().unwrap_or(0);
        let planned_on = PlannedOn { tasks, newest };
        (ops, planned_on, settled.waiting.is_empty())
    };
    let all_told = match unknown {
        Some(e) => Err(Error::Invalid(format!(
            "a new issue waits, since GitHub did not say whose the token is ({e})"
        ))),
        None => Ok(all_told),
    };
    if ops.is_empty() {
        return all_told;
    }
    // What this pass writes changes the listing: read it whole next time.
    memory.issues.remove(repo);
    let mut changed = false;
    let mut out = all_told;
    let mut failed = 0;
    for op in ops {
        match apply(daemon, gh, row, &planned_on, op, clock.now(), &mut changed).await {
            Ok(true) => {}
            Ok(false) => {
                log::info!("{repo} is no longer linked to {list}; its pass stops");
                out = Ok(false);
                break;
            }
            Err(Error::Remote(e)) if e.is_fatal() => {
                out = Err(e.into());
                break;
            }
            Err(e) => {
                log::warn!("syncing {repo}: {e}");
                failed += 1;
                let changes = match failed {
                    1 => "1 change".to_string(),
                    n => format!("{n} changes"),
                };
                let why = match e {
                    Error::Remote(RemoteError::Status(n)) => format!("GitHub answered {n}"),
                    e => e.to_string(),
                };
                out = Err(Error::Invalid(format!(
                    "{changes} did not go through ({why})"
                )));
            }
        }
    }
    if changed {
        daemon.changed_from_github();
    }
    out
}

/// The store, locked, while `repo` is linked to `list`. The link can go, or
/// go to another list, whenever the lock is let go, so every write of a pass
/// asks again.
fn if_linked<'a>(
    daemon: &'a Daemon,
    repo: &str,
    list: &str,
) -> Result<Option<MutexGuard<'a, Store>>> {
    let store = daemon.store();
    let links = store.gh_links()?;
    let linked = links.iter().any(|(r, l)| r == repo && l == list);
    Ok(linked.then_some(store))
}

/// Write down the notes a task is about to lose; the id of their row. A
/// merge that failed after this is planned again on every pass: its notes are
/// in the task's newest row by then, and are not written again.
pub fn keep_notes(
    store: &Store,
    repo: &str,
    list: &str,
    lost: &ReplacedNotes,
    text: &str,
    by: &str,
) -> Result<i64> {
    let kept = u32::try_from(GH_LOG_KEEP).unwrap_or(u32::MAX);
    let newest = store.gh_log_recent(None, kept)?.into_iter().find_map(|r| {
        ReplacedNotes::of(&r)
            .filter(|n| n.uid == lost.uid)
            .map(|n| (r.id, n))
    });
    if let Some((id, notes)) = newest
        && notes == *lost
    {
        return Ok(id);
    }
    let id = store.gh_log_add(&NewLog {
        at: Utc::now(),
        repo,
        list: Some(list),
        kind: ReplacedNotes::KIND,
        text,
        data: Some(&serde_json::to_string(lost).expect("plain data")),
        by,
    })?;
    Ok(id)
}

/// What a pass has read, and planned its ops on.
struct PlannedOn {
    tasks: Vec<Ref>,
    /// The highest number of an issue in the listing, 0 without any.
    newest: u32,
}

/// How far an op got on this side.
enum Here {
    /// The repo is not linked to the list any more, and nothing was done.
    Unlinked,
    /// Nothing is left to do.
    Done,
    /// GitHub's side is left.
    Send,
}

/// The part of an op that is on this side, under one lock of the store.
/// When the task has changed since the op was planned,
/// nothing is done, and the next pass plans it again. What GitHub is to be
/// sent is written down first, `at` this time.
fn apply_here(
    daemon: &Daemon,
    row: &GhLinkRow,
    planned_on: &PlannedOn,
    op: &Op,
    at: DateTime<Utc>,
    changed: &mut bool,
) -> Result<Here> {
    let (repo, list) = (row.repo.as_str(), row.list.as_str());
    let Some(mut store) = if_linked(daemon, repo, list)? else {
        return Ok(Here::Unlinked);
    };
    let mut href = String::new();
    let mut planned = None;
    if let Some(uid) = op.task() {
        let rows = store.list_tasks(list)?;
        let now = rows.into_iter().find(|r| r.task.uid == uid);
        planned = planned_on.tasks.iter().find(|t| t.id == uid);
        if now.as_ref().map(|r| item(&r.task)).as_ref() != planned {
            return Ok(Here::Done);
        }
        href = now.map(|r| r.href).unwrap_or_default();
    }
    match op {
        Op::Merge(m) => {
            if let Some(notes) = &m.replaced {
                let Pair {
                    number, uid, title, ..
                } = &m.agreed;
                let lost = ReplacedNotes {
                    number: *number,
                    uid: uid.clone(),
                    notes: notes.clone(),
                };
                let text = format!(
                    "replaced the notes of {title:?} with those of issue {repo}#{number}, which \
                     win when each side has its own"
                );
                keep_notes(&store, repo, list, &lost, &text, AUTO)?;
            }
            if !m.task.is_empty() {
                edit_task(&mut store, &href, &m.task)?;
                *changed = true;
            }
            store.gh_pair(repo, &m.seen)?;
            if !m.issue.is_empty() {
                let (from, to) = (m.seen.clone(), m.agreed.clone());
                let asked = Asked::Change { from, to };
                store.gh_send(repo, &Sent { at, asked })?;
                return Ok(Here::Send);
            }
        }
        Op::NewIssue { .. } => {
            if let Some(task) = planned {
                // An issue this pass has opened is not in its listing
                let pairs = store.gh_pairs(repo)?;
                let paired = pairs.iter().map(|p| p.number).max();
                let asked = Asked::Open {
                    task: task.clone(),
                    after: planned_on.newest.max(paired.unwrap_or(0)),
                };
                store.gh_send(repo, &Sent { at, asked })?;
            }
            return Ok(Here::Send);
        }
        Op::CloseIssue { number, .. } => {
            let pairs = store.gh_pairs(repo)?;
            if let Some(from) = pairs.into_iter().find(|p| p.number == *number) {
                let mut to = from.clone();
                to.open = false;
                let asked = Asked::Change { from, to };
                store.gh_send(repo, &Sent { at, asked })?;
            }
            return Ok(Here::Send);
        }
        Op::CompleteTask { number, .. } => {
            // Completing a repeating task only moves it to its next date,
            // still open, and the next pass would open a new issue for it.
            let now = Utc::now();
            let done = [Edit::Rrule(None), Edit::Complete(now)];
            store.edit(&href, &done, now)?;
            *changed = true;
            store.unsnooze(&href)?;
            store.gh_unpair(repo, *number)?;
        }
        Op::Unpair { number, .. } => {
            store.gh_unpair(repo, *number)?;
        }
        Op::NewTask {
            number,
            title,
            body,
            priority,
        } => {
            let mut edits = vec![Edit::Summary(title.clone())];
            if let Some(b) = body {
                edits.push(Edit::Description(Some(b.clone())));
            }
            if *priority > 0 {
                edits.push(Edit::Priority(*priority));
            }
            let row = store.create(list, &edits, Utc::now())?;
            *changed = true;
            let pair = Pair {
                number: *number,
                uid: row.task.uid,
                title: title.clone(),
                open: true,
                body: body.clone(),
                priority: *priority,
            };
            store.gh_pair(repo, &pair)?;
        }
    }
    Ok(Here::Done)
}

/// One op, and whether the repo is still linked to the list. `changed` is
/// set once it changes the store, even if the op then fails.
async fn apply(
    daemon: &Daemon,
    gh: &GitHub,
    row: &GhLinkRow,
    planned_on: &PlannedOn,
    op: Op,
    at: DateTime<Utc>,
    changed: &mut bool,
) -> Result<bool> {
    let repo = row.repo.as_str();
    // Missing from a listing right after a write may just be the listing
    // lagging; ask for the issue itself before completing.
    if let Op::CompleteTask { number, .. } = &op
        && gh.exists(repo, *number).await?
    {
        return Ok(true);
    }
    match apply_here(daemon, row, planned_on, &op, at, changed)? {
        Here::Unlinked => return Ok(false),
        Here::Done => return Ok(true),
        Here::Send => {}
    }
    let uid = op.task().map(str::to_string);
    let out = send(daemon, gh, row, op).await;
    let answered = match &out {
        Ok(_) => true,
        Err(Error::Remote(e)) => github::refused(e),
        Err(_) => false,
    };
    if let Some(uid) = uid.filter(|_| answered) {
        daemon.store().gh_answered(repo, &uid)?;
    }
    out
}

/// GitHub's part of an op, and what it leaves to remember here. Whether the
/// repo is still linked to the list.
async fn send(daemon: &Daemon, gh: &GitHub, row: &GhLinkRow, op: Op) -> Result<bool> {
    let (repo, list) = (row.repo.as_str(), row.list.as_str());
    match op {
        Op::Merge(m) => {
            gh.update(repo, m.agreed.number, &m.issue, false).await?;
            let Some(store) = if_linked(daemon, repo, list)? else {
                return Ok(false);
            };
            store.gh_pair(repo, &m.agreed)?;
        }
        Op::CloseIssue { number, .. } => {
            let close = Change {
                open: Some(false),
                ..Change::default()
            };
            match gh.update(repo, number, &close, true).await {
                Ok(()) | Err(RemoteError::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
            let Some(store) = if_linked(daemon, repo, list)? else {
                return Ok(false);
            };
            store.gh_unpair(repo, number)?;
        }
        Op::NewIssue {
            uid,
            title,
            body,
            priority,
        } => {
            let issue = gh.create(repo, &title, body.as_deref(), priority).await?;
            let pair = Pair {
                number: issue.id,
                uid,
                title: issue.title,
                open: true,
                body,
                priority,
            };
            let Some(store) = if_linked(daemon, repo, list)? else {
                log::warn!(
                    "{repo} was unlinked while issue #{} was being opened; it stays there",
                    pair.number
                );
                return Ok(false);
            };
            store.gh_pair(repo, &pair)?;
        }
        Op::CompleteTask { .. } | Op::Unpair { .. } | Op::NewTask { .. } => {}
    }
    Ok(true)
}

fn edit_task(store: &mut Store, href: &str, change: &Change) -> Result<()> {
    let now = Utc::now();
    if let Some(t) = &change.title {
        store.edit(href, &[Edit::Summary(t.clone())], now)?;
    }
    if let Some(b) = &change.body {
        store.edit(href, &[Edit::Description(b.clone())], now)?;
    }
    if let Some(p) = change.priority {
        store.edit(href, &[Edit::Priority(p)], now)?;
    }
    match change.open {
        Some(true) => {
            store.edit(href, &[Edit::Reopen], now)?;
        }
        Some(false) => {
            store.complete(href, now)?;
            store.unsnooze(href)?;
        }
        None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Event;
    use asst_core::api::AddSpec;
    use asst_core::caldav::{RemoteError, RemoteList};
    use asst_core::config::Config;
    use asst_core::github::FollowRename;
    use asst_core::store::{ListRow, LogRow};
    use asst_core::testing::{FakeGitHub, Reply};
    use chrono::TimeZone;
    use chrono_tz::Tz;
    use std::sync::Mutex;

    const LAB: u64 = 1379104005;
    const INBOX: &str = "/cal/inbox/";

    /// The name part of `owner/repo`: the list a test links it to.
    fn short(repo: &str) -> &str {
        repo.split_once('/').map_or(repo, |(_, name)| name)
    }

    /// A repository record as GitHub gives it, cut to what asst reads.
    /// Public: `record_as` makes a private one.
    fn record(id: u64, name: &str, archived: bool) -> String {
        record_as(id, name, archived, false)
    }

    fn record_as(id: u64, name: &str, archived: bool, private: bool) -> String {
        format!(
            r#"{{"id":{id},"full_name":"{name}","archived":{archived},"disabled":false,"private":{private}}}"#
        )
    }

    /// A record's ETag changes with what the record says.
    fn etag(id: u64, name: &str, archived: bool) -> String {
        format!("\"{id}:{name}:{archived}\"")
    }

    /// How the fake server fails, as the real one does.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Fail {
        /// The connection is lost.
        Network,
        /// The server answers with this status.
        Status(u16),
    }

    impl Fail {
        fn error(self) -> RemoteError {
            match self {
                Fail::Network => RemoteError::Network("timed out".into()),
                Fail::Status(code) => RemoteError::Status(code),
            }
        }
    }

    /// The server's lists as a fake that records every call it gets, and
    /// fails the way it is told to. Renaming changes its own lists only: it
    /// is the server, and the cache hears of it by reading it.
    #[derive(Default)]
    struct FakeLists(Mutex<Server>);

    #[derive(Default)]
    struct Server {
        lists: Vec<RemoteList>,
        /// "fresh", and "rename <href> <name>", in order, failed or not.
        calls: Vec<String>,
        /// A reading fails.
        fresh_fails: Option<Fail>,
        /// A rename is not done, and fails.
        rename_fails: Option<Fail>,
        /// A rename is done, and its reply is lost.
        rename_reply_lost: Option<Fail>,
        /// Looked at as a rename comes in, with what it saw kept in
        /// `watched`.
        watch: Option<Box<dyn Fn() -> bool + Send>>,
        watched: Vec<bool>,
    }

    impl ListNames for FakeLists {
        async fn fresh(&self) -> std::result::Result<Vec<RemoteList>, RemoteError> {
            let mut server = self.0.lock().unwrap();
            server.calls.push("fresh".into());
            match server.fresh_fails {
                Some(fail) => Err(fail.error()),
                None => Ok(server.lists.clone()),
            }
        }

        async fn rename(&self, href: &str, name: &str) -> std::result::Result<(), RemoteError> {
            let mut server = self.0.lock().unwrap();
            server.calls.push(format!("rename {href} {name}"));
            if let Some(watch) = &server.watch {
                let seen = watch();
                server.watched.push(seen);
            }
            if let Some(fail) = server.rename_fails {
                return Err(fail.error());
            }
            let list = server
                .lists
                .iter_mut()
                .find(|l| l.href == href)
                .ok_or(RemoteError::NotFound)?;
            list.name = name.to_string();
            match server.rename_reply_lost {
                Some(fail) => Err(fail.error()),
                None => Ok(()),
            }
        }
    }

    impl FakeLists {
        /// A server that has the lists the store has.
        fn of(store: &Store) -> FakeLists {
            let lists = store.lists().unwrap().iter().map(remote).collect();
            FakeLists(Mutex::new(Server {
                lists,
                ..Server::default()
            }))
        }

        fn with<T>(&self, f: impl FnOnce(&mut Server) -> T) -> T {
            f(&mut self.0.lock().unwrap())
        }

        /// What it was asked, in order.
        fn calls(&self) -> Vec<String> {
            self.with(|s| s.calls.clone())
        }

        /// How many renames it was asked for, done or not.
        fn renames(&self) -> usize {
            self.with(|s| s.calls.iter().filter(|c| c.starts_with("rename")).count())
        }

        fn name(&self, href: &str) -> String {
            self.with(|s| {
                s.lists
                    .iter()
                    .find(|l| l.href == href)
                    .unwrap()
                    .name
                    .clone()
            })
        }

        /// Someone renames a list on the server, or makes one.
        fn set_name(&self, href: &str, name: &str) {
            self.with(|s| match s.lists.iter_mut().find(|l| l.href == href) {
                Some(l) => l.name = name.to_string(),
                None => s.lists.push(RemoteList {
                    href: href.into(),
                    name: name.into(),
                    color: None,
                    order: None,
                    sync_token: Some("t1".into()),
                    ctag: None,
                    writable: true,
                }),
            });
        }

        fn set_writable(&self, href: &str, writable: bool) {
            self.with(|s| {
                s.lists
                    .iter_mut()
                    .find(|l| l.href == href)
                    .unwrap()
                    .writable = writable;
            });
        }

        fn remove(&self, href: &str) {
            self.with(|s| s.lists.retain(|l| l.href != href));
        }
    }

    fn remote(l: &ListRow) -> RemoteList {
        RemoteList {
            href: l.href.clone(),
            name: l.name.clone(),
            color: l.color.clone(),
            order: l.order,
            sync_token: l.sync_token.clone(),
            ctag: None,
            writable: l.writable,
        }
    }

    /// Whose token the rig's client has.
    const ME: &str = "me";

    /// The issue as GitHub gives it, opened by `who` at `at`.
    fn opened(mut issue: serde_json::Value, who: &str, at: DateTime<Utc>) -> serde_json::Value {
        issue["user"] = serde_json::json!({ "login": who });
        issue["created_at"] = at.to_rfc3339().into();
        issue
    }

    /// Change an issue as GitHub does when asked to with `body`.
    fn patch(issue: &mut serde_json::Value, body: &str) {
        let sent: serde_json::Map<String, serde_json::Value> = serde_json::from_str(body).unwrap();
        for (field, value) in sent {
            issue[&field] = match value.as_array() {
                Some(labels) => labels
                    .iter()
                    .map(|l| serde_json::json!({ "name": l }))
                    .collect(),
                None => value,
            };
        }
    }

    /// Everything a round could have written for the links, short of the
    /// clock: compared before and after to show it wrote nothing.
    #[derive(Debug, PartialEq)]
    struct Snap {
        links: Vec<GhLinkRow>,
        pairs: Vec<(String, Vec<Pair>)>,
        tasks: Vec<(String, String, bool)>,
        log: Vec<LogRow>,
    }

    /// A daemon with an in-memory store, a fake GitHub, and a real client
    /// pointed at it, the way `run` drives them one round at a time.
    struct Rig {
        daemon: Arc<Daemon>,
        events: tokio::sync::mpsc::UnboundedReceiver<Event>,
        fake: FakeGitHub,
        gh: GitHub,
        lists: FakeLists,
        memory: Memory,
        now: DateTime<Utc>,
    }

    impl Rig {
        /// One list per repo, named for the repo and linked to it, with no
        /// id known, and an Inbox, as the real install has. GitHub knows
        /// nothing yet; every issue listing is empty.
        async fn new(repos: &[&str]) -> Rig {
            Rig::configured(repos, Config::default()).await
        }

        async fn configured(repos: &[&str], config: Config) -> Rig {
            let zone: Tz = "America/New_York".parse().unwrap();
            let mut store = Store::in_memory(zone).unwrap();
            let mut lists: Vec<RemoteList> = repos
                .iter()
                .map(|repo| RemoteList {
                    href: format!("/cal/{}/", short(repo)),
                    name: short(repo).into(),
                    color: None,
                    order: None,
                    sync_token: Some("t1".into()),
                    ctag: None,
                    writable: true,
                })
                .collect();
            lists.push(RemoteList {
                href: INBOX.into(),
                name: "Inbox".into(),
                color: None,
                order: Some(7),
                sync_token: Some("t1".into()),
                ctag: None,
                writable: true,
            });
            store.apply_lists(&lists).unwrap();
            let rig = Rig::over(store, zone, config).await;
            for repo in repos {
                rig.daemon.link(short(repo), repo).unwrap();
                rig.fake.reply(
                    "GET",
                    &format!("/repos/{repo}/issues"),
                    Reply::json(200, "[]"),
                );
            }
            rig
        }

        /// A daemon over this store, a fake GitHub that knows nothing, and
        /// a server with the store's lists.
        async fn over(store: Store, zone: Tz, config: Config) -> Rig {
            let lists = FakeLists::of(&store);
            let (daemon, events) = Daemon::new(config, store, zone);
            let fake = FakeGitHub::start().await;
            let user = serde_json::json!({ "login": ME }).to_string();
            fake.reply("GET", "/user", Reply::json(200, &user));
            let gh = GitHub::with_base("tok", &fake.base())
                .unwrap()
                .with_timeout(Duration::from_millis(300));
            Rig {
                daemon,
                events,
                fake,
                gh,
                lists,
                memory: Memory::default(),
                now: Utc.with_ymd_and_hms(2026, 10, 18, 12, 0, 0).unwrap(),
            }
        }

        /// GitHub has the repo `name` as `id`, found by either.
        fn publish(&self, id: u64, name: &str, archived: bool) {
            self.publish_as(id, name, archived, false);
        }

        /// `publish`, private or public.
        fn publish_as(&self, id: u64, name: &str, archived: bool, private: bool) {
            let tag = match private {
                true => format!("{}:private", etag(id, name, archived)),
                false => etag(id, name, archived),
            };
            let body = record_as(id, name, archived, private);
            self.fake.etagged(&format!("/repos/{name}"), &tag, &body);
            self.fake
                .etagged(&format!("/repositories/{id}"), &tag, &body);
        }

        /// A task in `repo`'s list, filed by `source` (None: typed on the
        /// phone) with a note.
        fn file(&self, repo: &str, title: &str, source: Option<&str>) {
            let list = self.row(repo).list;
            let edits = [
                Edit::Summary(title.into()),
                Edit::Description(Some("From Vendor call, March 14, 2025.".into())),
                Edit::Source(source.map(str::to_string)),
            ];
            self.daemon.store().create(&list, &edits, self.now).unwrap();
        }

        /// GitHub opens each issue asked for as the next number, and lists
        /// it from then on.
        fn take_new_issues(&self, repo: &str) {
            self.take_new_issues_while(repo, |_| {});
        }

        /// `take_new_issues`, and `first` happens, given the title, while
        /// the answer to the first is still on its way.
        fn take_new_issues_while(&self, repo: &str, first: impl Fn(&str) + Send + Sync + 'static) {
            let opened = Arc::new(Mutex::new(Vec::<String>::new()));
            let listing = opened.clone();
            self.fake
                .on("POST", &format!("/repos/{repo}/issues"), move |req| {
                    let sent: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                    let mut all = opened.lock().unwrap();
                    if all.is_empty() {
                        first(sent["title"].as_str().unwrap());
                    }
                    let labels: Vec<_> = (sent["labels"].as_array().into_iter().flatten())
                        .map(|l| serde_json::json!({ "name": l }))
                        .collect();
                    let issue = serde_json::json!({
                        "number": all.len() + 1,
                        "title": sent["title"],
                        "state": "open",
                        "body": sent.get("body"),
                        "labels": labels,
                    });
                    all.push(issue.to_string());
                    Reply::json(201, &issue.to_string())
                });
            self.fake
                .on("GET", &format!("/repos/{repo}/issues"), move |_| {
                    Reply::json(200, &format!("[{}]", listing.lock().unwrap().join(",")))
                });
        }

        /// GitHub with these issues, each as its API gives one, and
        /// changed as it is asked to. What it holds, to look at.
        fn serve_issues(
            &self,
            repo: &str,
            issues: &[serde_json::Value],
        ) -> Arc<Mutex<Vec<serde_json::Value>>> {
            let kept = Arc::new(Mutex::new(issues.to_vec()));
            let path = format!("/repos/{repo}/issues");
            let all = kept.clone();
            self.fake.on("GET", &path, move |_| {
                Reply::json(200, &serde_json::json!(*all.lock().unwrap()).to_string())
            });
            for (at, issue) in issues.iter().enumerate() {
                let all = kept.clone();
                let one = format!("{path}/{}", issue["number"]);
                self.fake.on("PATCH", &one, move |req| {
                    let issue = &mut all.lock().unwrap()[at];
                    patch(issue, &req.body);
                    Reply::json(200, &issue.to_string())
                });
            }
            kept
        }

        /// A task typed into `repo`'s list, with what `more` gives it.
        fn typed(&self, repo: &str, title: &str, more: &[Edit]) -> String {
            let mut edits = vec![Edit::Summary(title.into())];
            edits.extend_from_slice(more);
            let list = self.row(repo).list;
            let row = self.daemon.store().create(&list, &edits, self.now);
            row.unwrap().task.uid
        }

        /// The uids of the open tasks of `repo`'s list but the one titled
        /// `title`.
        fn all_but(daemon: &Daemon, repo: &str, title: &str) -> Vec<String> {
            let store = daemon.store();
            let links = store.gh_links().unwrap();
            let (_, list) = links.into_iter().find(|(r, _)| r == repo).unwrap();
            let rows = store.list_tasks(&list).unwrap();
            rows.into_iter()
                .filter(|r| r.task.is_open() && r.task.summary != title)
                .map(|r| r.task.uid)
                .collect()
        }

        /// The titles of the issues asked for, sorted: a pass takes a
        /// list's tasks in no set order.
        fn opened(&self, repo: &str) -> Vec<String> {
            let path = format!("/repos/{repo}/issues");
            let mut titles: Vec<String> = (self.fake.seen().iter())
                .filter(|r| r.method == "POST" && r.path() == path)
                .map(|r| {
                    let sent: serde_json::Value = serde_json::from_str(&r.body).unwrap();
                    sent["title"].as_str().unwrap().to_string()
                })
                .collect();
            titles.sort();
            titles
        }

        /// GitHub renames the repo: the old name redirects to the id, and
        /// the new name has the same issues.
        fn rename_on_github(&self, id: u64, old: &str, new: &str, issues: &str) {
            let to = format!("{}/repositories/{id}", self.fake.base());
            self.fake.reply(
                "GET",
                &format!("/repos/{old}"),
                Reply::status(301).header("location", &to),
            );
            self.fake.reply(
                "GET",
                &format!("/repos/{old}/issues"),
                Reply::status(301).header("location", &to),
            );
            self.publish(id, new, false);
            self.fake.reply(
                "GET",
                &format!("/repos/{new}/issues"),
                Reply::json(200, issues),
            );
        }

        /// A task, an issue and a pair that agree on them: a pass has
        /// nothing to do for it. The issue listing that has it.
        fn pair_up(&self, repo: &str, number: u32, title: &str) -> String {
            let list = self.row(repo).list;
            let task = self
                .daemon
                .store()
                .create(&list, &[Edit::Summary(title.into())], self.now)
                .unwrap();
            let pair = Pair {
                number,
                uid: task.task.uid,
                title: title.into(),
                open: true,
                body: None,
                priority: 0,
            };
            self.daemon.store().gh_pair(repo, &pair).unwrap();
            let listing = format!(
                r#"[{{"number":{number},"title":"{title}","state":"open","body":null,"labels":[]}}]"#
            );
            self.fake.reply(
                "GET",
                &format!("/repos/{repo}/issues"),
                Reply::json(200, &listing),
            );
            listing
        }

        async fn go(&mut self) -> Round {
            round(
                &self.daemon,
                &self.gh,
                &self.lists,
                &mut self.memory,
                self.now,
            )
            .await
        }

        /// The notifications asked for since this last looked: (summary,
        /// body).
        fn notices(&mut self) -> Vec<(String, String)> {
            let mut out = Vec::new();
            while let Ok(event) = self.events.try_recv() {
                if let Event::Notice { summary, body } = event {
                    out.push((summary, body));
                }
            }
            out
        }

        fn later(&mut self, minutes: i64) {
            self.now += chrono::Duration::minutes(minutes);
        }

        /// A new process: nothing remembered, the same store.
        fn restart(&mut self) {
            self.memory = Memory::default();
        }

        fn rows(&self) -> Vec<GhLinkRow> {
            self.daemon.store().gh_link_rows().unwrap()
        }

        fn row(&self, repo: &str) -> GhLinkRow {
            self.rows()
                .into_iter()
                .find(|r| r.repo == repo)
                .unwrap_or_else(|| panic!("{repo} is not linked"))
        }

        /// The link as `asst link` shows it at the rig's time.
        fn link(&self, repo: &str) -> asst_core::api::LinkView {
            self.daemon
                .links(self.now)
                .unwrap()
                .into_iter()
                .find(|l| l.repo == repo)
                .unwrap_or_else(|| panic!("{repo} is not linked"))
        }

        /// Newest first, as the store gives it.
        fn log(&self) -> Vec<LogRow> {
            self.daemon.store().gh_log_recent(None, 1000).unwrap()
        }

        fn snap(&self) -> Snap {
            let store = self.daemon.store();
            let links = store.gh_link_rows().unwrap();
            Snap {
                pairs: links
                    .iter()
                    .map(|l| (l.repo.clone(), store.gh_pairs(&l.repo).unwrap()))
                    .collect(),
                tasks: links
                    .iter()
                    .flat_map(|l| store.list_tasks(&l.list).unwrap())
                    .map(|r| (r.href, r.task.summary.clone(), r.task.is_open()))
                    .collect(),
                links,
                log: store.gh_log_recent(None, 1000).unwrap(),
            }
        }

        /// How many times the issues of `repo` were asked for.
        fn issues_asked(&self, repo: &str) -> usize {
            self.fake.count(&format!("/repos/{repo}/issues"))
        }

        /// Forget a pass that was asked for before the test began.
        async fn drain_wake(&self) {
            self.woken().await;
        }

        /// Whether a GitHub pass was asked for since this last said no.
        async fn woken(&self) -> bool {
            tokio::time::timeout(
                Duration::from_millis(20),
                self.daemon.wake_github.notified(),
            )
            .await
            .is_ok()
        }
    }

    #[tokio::test]
    async fn the_first_round_learns_every_id_and_writes_no_log() {
        let repos: Vec<String> = (0..14).map(|i| format!("jaehho/p{i:02}")).collect();
        let names: Vec<&str> = repos.iter().map(String::as_str).collect();
        let mut rig = Rig::new(&names).await;
        for (i, repo) in names.iter().enumerate() {
            rig.publish(1000 + i as u64, repo, false);
        }
        let lists = rig.daemon.lists().unwrap();
        assert!(rig.rows().iter().all(|r| r.repo_id.is_none()));

        assert_eq!(rig.go().await, Round::Done);

        let rows = rig.rows();
        assert_eq!(rows.len(), 14);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.repo, names[i]);
            assert_eq!(row.repo_id, Some(1000 + i as u64));
            assert_eq!(row.archived, Some(0), "looked at, live");
            assert_eq!((&row.follow_from, row.follow_at), (&None, None));
        }
        assert!(rig.log().is_empty(), "learning an id is not an event");
        assert_eq!(rig.daemon.lists().unwrap(), lists, "no list changed");
        for repo in &names {
            assert_eq!(rig.fake.count(&format!("/repos/{repo}")), 1);
            assert_eq!(rig.issues_asked(repo), 1, "and then its issues");
        }
        assert!(
            rig.fake
                .seen()
                .iter()
                .all(|r| !r.path().starts_with("/repositories/")),
            "no id was known to ask by"
        );
        for link in rig.daemon.links(rig.now).unwrap() {
            assert_eq!((link.state, &link.error), (None, &None));
            assert!(link.synced.is_some());
            assert!(link.repo_id.is_some());
        }
    }

    /// A steno to-do's stamp in these tests: a made-up meeting.
    const MEETING: &str = "steno:20250314-093000/send-draft";

    #[tokio::test]
    async fn a_public_repo_gets_no_issue_for_a_meeting_to_do() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.take_new_issues("jaehho/demo");
        rig.file("jaehho/demo", "Send the draft", Some(MEETING));
        rig.file("jaehho/demo", "Fix the plot", None);
        rig.file("jaehho/demo", "Tidy the README", Some("asst:abc123"));

        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(
            rig.opened("jaehho/demo"),
            ["Fix the plot", "Tidy the README"]
        );
        let mut paired: Vec<String> = (rig.daemon.store().gh_pairs("jaehho/demo").unwrap())
            .into_iter()
            .map(|p| p.title)
            .collect();
        paired.sort();
        assert_eq!(paired, ["Fix the plot", "Tidy the README"]);
        let list = rig.row("jaehho/demo").list;
        let held = rig
            .daemon
            .store()
            .by_source(MEETING)
            .unwrap()
            .expect("still a task");
        assert!(held.task.is_open() && held.list == list);

        // Every round after holds it back again, a 304 on the record too
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        rig.restart();
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 2);
        assert_eq!(rig.daemon.store().gh_pairs("jaehho/demo").unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_task_kept_off_says_so_and_can_be_published_on_purpose() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.take_new_issues("jaehho/demo");
        rig.file("jaehho/demo", "Send the draft", Some(MEETING));
        rig.file("jaehho/demo", "Fix the plot", None);
        let uid = |rig: &Rig, source: Option<&str>| {
            let list = rig.row("jaehho/demo").list;
            let rows = rig.daemon.store().list_tasks(&list).unwrap();
            let row = rows
                .into_iter()
                .find(|r| r.task.source.as_deref() == source);
            row.expect("filed").task.uid
        };
        let (meeting, typed) = (uid(&rig, Some(MEETING)), uid(&rig, None));

        // Before any look at the repo, nothing is said: it may be private
        assert_eq!(rig.daemon.get(&meeting).unwrap().kept_off, None);
        assert_eq!(rig.go().await, Round::Done);
        let seen = rig.daemon.get(&meeting).unwrap();
        assert_eq!(seen.kept_off.as_deref(), Some("jaehho/demo"));
        assert_eq!(seen.issue, None);
        let typed_view = rig.daemon.get(&typed).unwrap();
        assert_eq!(typed_view.kept_off, None);
        assert!(typed_view.issue.is_some());

        // Asked for, it opens on the next pass and stays paired after
        let asked = rig.daemon.publish(&meeting).unwrap();
        assert_eq!(asked.kept_off, None);
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(
            rig.opened("jaehho/demo"),
            ["Fix the plot", "Send the draft"]
        );
        let published = rig.daemon.get(&meeting).unwrap();
        assert_eq!(published.kept_off, None);
        assert_eq!(published.issue.map(|i| i.number), Some(2));
        rig.restart();
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 2);
        assert_eq!(rig.daemon.store().gh_pairs("jaehho/demo").unwrap().len(), 2);

        // Only a task in a linked list, and an open one, can be asked for
        let edits = [Edit::Summary("Buy milk".into())];
        let inbox = rig.daemon.store().create(INBOX, &edits, rig.now).unwrap();
        assert!(rig.daemon.publish(&inbox.task.uid).is_err());
        rig.daemon.complete(&typed).unwrap();
        assert!(rig.daemon.publish(&typed).is_err());
    }

    #[tokio::test]
    async fn a_private_repo_gets_every_task_as_before() {
        let mut rig = Rig::new(&["jaehho/notes"]).await;
        rig.publish_as(5, "jaehho/notes", false, true);
        rig.take_new_issues("jaehho/notes");
        rig.file("jaehho/notes", "Send the draft", Some(MEETING));
        rig.file("jaehho/notes", "Fix the plot", None);

        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(
            rig.opened("jaehho/notes"),
            ["Fix the plot", "Send the draft"]
        );
        let filed = rig.daemon.store().by_source(MEETING).unwrap().unwrap();
        assert_eq!(rig.daemon.get(&filed.task.uid).unwrap().kept_off, None);
    }

    #[tokio::test]
    async fn a_repo_made_public_stops_taking_meeting_to_dos() {
        let mut rig = Rig::new(&["jaehho/notes"]).await;
        rig.publish_as(5, "jaehho/notes", false, true);
        rig.take_new_issues("jaehho/notes");
        rig.file("jaehho/notes", "Before", Some("steno:a/before"));
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/notes"), ["Before"]);

        // Flipped to public on GitHub: the record's ETag changes with it
        rig.publish_as(5, "jaehho/notes", false, false);
        rig.file("jaehho/notes", "After", Some("steno:b/after"));
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/notes"), ["Before"]);
    }

    fn issue(number: u32, title: &str, body: Option<&str>, labels: &[&str]) -> serde_json::Value {
        let labels: Vec<_> = labels
            .iter()
            .map(|l| serde_json::json!({ "name": l }))
            .collect();
        serde_json::json!({
            "number": number,
            "title": title,
            "state": "open",
            "body": body,
            "labels": labels,
        })
    }

    #[tokio::test]
    async fn linking_a_list_fills_what_a_side_lacks_and_overwrites_no_issue() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let there = [
            issue(1, "Fix the plot", Some("The axis is cut."), &["bug", "P1"]),
            issue(2, "Tidy the README", None, &["docs"]),
            issue(3, "Send the draft", Some("Two pages."), &["P3"]),
        ];
        let issues = rig.serve_issues("jaehho/demo", &there);
        let notes = |text: &str| Edit::Description(Some(text.into()));
        let bare = rig.typed("jaehho/demo", "Fix the plot", &[]);
        let noted = rig.typed(
            "jaehho/demo",
            "Tidy the README",
            &[notes("Install first."), Edit::Priority(5)],
        );
        let older = rig.typed(
            "jaehho/demo",
            "Send the draft",
            &[notes("One page."), Edit::Priority(1)],
        );

        for _ in 0..3 {
            assert_eq!(rig.go().await, Round::Done);
        }

        let now = issues.lock().unwrap().clone();
        assert_eq!(now[0], there[0], "the task had nothing to say");
        assert_eq!(now[2], there[2], "both had something: the issue's stands");
        assert_eq!(
            now[1],
            issue(
                2,
                "Tidy the README",
                Some("Install first."),
                &["docs", "P2"]
            ),
            "the issue had nothing: the task's goes there, its label kept"
        );
        let task = |uid: &str| {
            let t = rig.daemon.get(uid).unwrap().task;
            (t.description.unwrap_or_default(), t.priority)
        };
        assert_eq!(task(&bare), ("The axis is cut.".to_string(), 1));
        assert_eq!(task(&noted), ("Install first.".to_string(), 5));
        assert_eq!(task(&older), ("Two pages.".to_string(), 9));
        assert!(rig.opened("jaehho/demo").is_empty());
    }

    #[tokio::test]
    async fn a_copy_of_a_task_kept_off_is_kept_off_too() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.take_new_issues("jaehho/demo");
        rig.file("jaehho/demo", "Send the draft", Some(MEETING));
        rig.file("jaehho/demo", "Fix the plot", Some("asst:abc123"));
        let uid = |source: &str| {
            let row = rig.daemon.store().by_source(source).unwrap();
            row.unwrap().task.uid
        };
        let (held, typed) = (uid(MEETING), uid("asst:abc123"));

        let copy = rig.daemon.duplicate(&held).unwrap();
        let again = rig.daemon.duplicate(&copy.task.uid).unwrap();
        rig.daemon.duplicate(&typed).unwrap();
        assert_eq!(rig.go().await, Round::Done);

        assert_eq!(
            rig.opened("jaehho/demo"),
            ["Fix the plot", "Fix the plot"],
            "a copy of what was typed is typed"
        );
        for id in [&copy.task.uid, &again.task.uid] {
            let seen = rig.daemon.get(id).unwrap();
            assert_eq!(seen.kept_off.as_deref(), Some("jaehho/demo"));
        }
        let original = rig.daemon.store().by_source(MEETING).unwrap();
        assert_eq!(
            original.unwrap().task.uid,
            held,
            "its own stamp finds the original"
        );

        // The way out is the same as the original's
        rig.daemon.publish(&copy.task.uid).unwrap();
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 3);
    }

    /// #82. The inbox can be the list of a public repo: the one the config
    /// names, or, with no list called Inbox, the first there is.
    #[tokio::test]
    async fn a_task_from_a_private_list_that_was_deleted_is_kept_off_a_public_repo() {
        for named in [true, false] {
            for source in [None, Some("asst:abc123")] {
                let config = Config {
                    inbox: named.then(|| "demo".into()),
                    ..Config::default()
                };
                let mut rig = Rig::configured(&["jaehho/demo"], config).await;
                rig.publish(9, "jaehho/demo", false);
                rig.take_new_issues("jaehho/demo");
                assert_eq!(rig.go().await, Round::Done);
                let list = |href: &str, name: &str| RemoteList {
                    href: href.into(),
                    name: name.into(),
                    color: None,
                    order: None,
                    sync_token: Some("t1".into()),
                    ctag: None,
                    writable: true,
                };
                let demo = list(&rig.row("jaehho/demo").list, "demo");
                let private = list("/cal/health/", "Health");
                let spec = AddSpec {
                    text: "A private matter".into(),
                    list: Some("Health".into()),
                    source: source.map(str::to_string),
                    ..AddSpec::default()
                };
                {
                    let mut s = rig.daemon.store();
                    s.apply_lists(&[demo.clone(), private]).unwrap();
                    if source.is_none() {
                        // Typed on the phone, so with no source.
                        let edits = [Edit::Summary(spec.text.clone())];
                        s.create("Health", &edits, rig.now).unwrap();
                    }
                }
                if source.is_some() {
                    assert!(!rig.daemon.add(&spec).unwrap().existed);
                }
                let left = std::slice::from_ref(&demo);
                rig.daemon.store().apply_lists(left).unwrap();
                rig.later(5);
                assert_eq!(rig.go().await, Round::Done);
                assert!(rig.opened("jaehho/demo").is_empty(), "{named} {source:?}");

                let rows = rig.daemon.store().list_tasks(&demo.href).unwrap();
                let [row] = rows.as_slice() else {
                    panic!("one task, not {rows:?}");
                };
                let seen = rig.daemon.get(&row.task.uid).unwrap();
                assert_eq!(seen.kept_off.as_deref(), Some("jaehho/demo"));
                if source.is_some() {
                    // The window had no answer and sends it once more.
                    let again = rig.daemon.add(&spec).unwrap();
                    assert!(again.existed);
                    assert_eq!(again.task.task.uid, row.task.uid);
                }

                rig.daemon.publish(&row.task.uid).unwrap();
                rig.later(5);
                assert_eq!(rig.go().await, Round::Done);
                assert_eq!(rig.opened("jaehho/demo"), ["A private matter"]);
            }
        }
    }

    #[tokio::test]
    async fn unlinking_stops_the_pass_that_is_posting() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let daemon = rig.daemon.clone();
        rig.take_new_issues_while("jaehho/demo", move |_| {
            assert!(daemon.unlink("jaehho/demo").unwrap());
        });
        for title in ["One", "Two", "Three"] {
            rig.file("jaehho/demo", title, None);
        }

        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 1, "the one under way");
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 1);

        // Linked again, the issue that was under way is that task's
        rig.daemon.link("demo", "jaehho/demo").unwrap();
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo"), ["One", "Three", "Two"]);
        assert_eq!(rig.daemon.store().gh_pairs("jaehho/demo").unwrap().len(), 3);
        let list = rig.row("jaehho/demo").list;
        assert_eq!(rig.daemon.store().list_tasks(&list).unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_repo_linked_to_another_list_during_a_pass_gets_nothing_of_the_first() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let daemon = rig.daemon.clone();
        rig.take_new_issues_while("jaehho/demo", move |_| {
            daemon.unlink("jaehho/demo").unwrap();
            daemon.link("Inbox", "jaehho/demo").unwrap();
        });
        for title in ["One", "Two", "Three"] {
            rig.file("jaehho/demo", title, None);
        }

        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 1);
        assert!(
            rig.daemon
                .store()
                .gh_pairs("jaehho/demo")
                .unwrap()
                .is_empty()
        );
        let link = rig.link("jaehho/demo");
        assert_eq!((link.synced, link.error), (None, None), "not read yet");

        // The new list gets the open issue as any other, and nothing closes it
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.daemon.store().list_tasks(INBOX).unwrap().len(), 1);
        assert!(rig.fake.seen().iter().all(|r| r.method != "PATCH"));
        assert_eq!(rig.opened("jaehho/demo").len(), 1);
    }

    #[tokio::test]
    async fn unlinking_during_a_pass_leaves_the_tasks_as_they_are() {
        // An issue is gone, and the link goes while GitHub is asked for it
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.pair_up("jaehho/demo", 7, "One");
        rig.serve_issues("jaehho/demo", &[]);
        let daemon = rig.daemon.clone();
        rig.fake.on("GET", "/repos/jaehho/demo/issues/7", move |_| {
            daemon.unlink("jaehho/demo").unwrap();
            Reply::status(404)
        });
        assert_eq!(rig.go().await, Round::Done);
        let tasks = |rig: &Rig| -> Vec<(String, bool)> {
            let rows = rig.daemon.store().list_tasks("/cal/demo/").unwrap();
            rows.into_iter()
                .map(|r| (r.task.summary.clone(), r.task.is_open()))
                .collect()
        };
        assert_eq!(tasks(&rig), [("One".to_string(), true)]);

        // A change is sent, and the link goes before the next issue is a task
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.pair_up("jaehho/demo", 7, "One");
        rig.serve_issues(
            "jaehho/demo",
            &[issue(7, "One", None, &[]), issue(8, "Theirs", None, &[])],
        );
        let one = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        rig.daemon.complete(&one).unwrap();
        let daemon = rig.daemon.clone();
        rig.fake
            .on("PATCH", "/repos/jaehho/demo/issues/7", move |_| {
                daemon.unlink("jaehho/demo").unwrap();
                Reply::json(200, "{}")
            });
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(tasks(&rig), [("One".to_string(), false)]);
    }

    #[tokio::test]
    async fn a_task_gone_or_changed_since_the_pass_was_planned_is_not_posted_as_it_was() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let daemon = rig.daemon.clone();
        rig.take_new_issues_while("jaehho/demo", move |title| {
            let mut others = Rig::all_but(&daemon, "jaehho/demo", title).into_iter();
            let mut next = || others.next().unwrap();
            daemon.delete(&next()).unwrap();
            daemon.complete(&next()).unwrap();
            let list = asst_core::api::Change {
                list: Some("Inbox".into()),
                ..Default::default()
            };
            daemon.edit(&next(), &list).unwrap();
            let notes = asst_core::api::Change {
                description: Some(Some("What anyone may read.".into())),
                ..Default::default()
            };
            daemon.edit(&next(), &notes).unwrap();
        });
        for title in ["One", "Two", "Three", "Four", "Five"] {
            rig.file("jaehho/demo", title, None);
        }
        rig.drain_wake().await;

        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 1, "the one under way");
        assert_eq!(rig.link("jaehho/demo").error, None, "nothing went wrong");
        assert!(
            rig.woken().await,
            "the change asked for the pass it waits for"
        );
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 2);
        let mut seen = rig.fake.seen().into_iter();
        let sent = seen.rfind(|r| r.method == "POST").unwrap();
        let last: serde_json::Value = serde_json::from_str(&sent.body).unwrap();
        assert_eq!(last["body"], "What anyone may read.");
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo").len(), 2);
    }

    #[tokio::test]
    async fn a_change_github_refuses_is_said_until_it_goes_through() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", true);
        rig.pair_up("jaehho/demo", 7, "One");
        rig.serve_issues("jaehho/demo", &[issue(7, "One", None, &[])]);
        let one = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        rig.daemon.complete(&one).unwrap();
        rig.file("jaehho/demo", "Two", None);
        let issue_7 = "/repos/jaehho/demo/issues/7";
        let refused = Reply::json(403, r#"{"message":"Repository was archived"}"#);
        rig.fake.reply("PATCH", issue_7, refused);
        rig.fake.reply(
            "POST",
            "/repos/jaehho/demo/issues",
            Reply::json(422, r#"{"message":"Validation Failed"}"#),
        );
        rig.drain_wake().await;

        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(
            rig.opened("jaehho/demo"),
            ["Two"],
            "one refusal stops no other"
        );
        assert_eq!(
            rig.link("jaehho/demo").error.as_deref(),
            Some("2 changes did not go through (GitHub answered 422)")
        );
        assert!(rig.notices().is_empty());
        assert!(!rig.woken().await, "the next try is the next round's");

        rig.fake.reply(
            "POST",
            "/repos/jaehho/demo/issues",
            Reply::json(201, &issue(8, "Two", None, &[]).to_string()),
        );
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(
            rig.link("jaehho/demo").error.as_deref(),
            Some("1 change did not go through (GitHub answered 403)")
        );
        assert_eq!(rig.fake.count(issue_7), 2, "tried once a round");

        rig.serve_issues(
            "jaehho/demo",
            &[issue(7, "One", None, &[]), issue(8, "Two", None, &[])],
        );
        assert_eq!(rig.go().await, Round::Done);
        let link = rig.link("jaehho/demo");
        assert_eq!(link.error, None, "cleared by the pass that worked");
        assert!(link.synced.is_some());
    }

    #[tokio::test]
    async fn a_repeating_task_ends_when_its_issue_is_gone() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.pair_up("jaehho/demo", 7, "Water the plants");
        rig.take_new_issues("jaehho/demo");
        let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        let weekly = asst_core::api::Change {
            due: Some(Some(asst_core::time::When::Date {
                date: chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap(),
            })),
            rrule: Some(Some("FREQ=WEEKLY".into())),
            ..Default::default()
        };
        rig.daemon.edit(&uid, &weekly).unwrap();

        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.go().await, Round::Done);

        assert!(!rig.daemon.get(&uid).unwrap().task.is_open());
        assert!(rig.opened("jaehho/demo").is_empty());
        let list = rig.row("jaehho/demo").list;
        assert_eq!(rig.daemon.store().list_tasks(&list).unwrap().len(), 1);
        assert!(
            rig.daemon
                .store()
                .gh_pairs("jaehho/demo")
                .unwrap()
                .is_empty()
        );
    }

    /// The change a client asks for when he writes a task's notes.
    fn notes(text: &str) -> asst_core::api::Change {
        asst_core::api::Change {
            description: Some(Some(text.into())),
            ..Default::default()
        }
    }

    fn notes_of(rig: &Rig, uid: &str) -> String {
        let task = rig.daemon.get(uid).unwrap().task;
        task.description.unwrap_or_default()
    }

    #[tokio::test]
    async fn notes_typed_just_after_linking_are_kept() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let there = [issue(1, "Fix the plot", Some("The axis is cut."), &[])];
        let issues = rig.serve_issues("jaehho/demo", &there);
        let uid = rig.typed("jaehho/demo", "Fix the plot", &[]);
        assert_eq!(rig.go().await, Round::Done);
        rig.daemon.edit(&uid, &notes("Just typed.")).unwrap();
        for _ in 0..2 {
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(notes_of(&rig, &uid), "Just typed.");
        assert_eq!(issues.lock().unwrap()[0]["body"], "Just typed.");
    }

    #[tokio::test]
    async fn notes_edited_after_a_lost_answer_are_kept() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let old = [Edit::Description(Some("Old.".into()))];
        let uid = rig.typed("jaehho/demo", "One", &old);
        // The older task is sent first
        rig.now += chrono::Duration::minutes(1);
        let other = rig.typed("jaehho/demo", "Two", &old);
        let post = "/repos/jaehho/demo/issues";
        rig.fake.reply("POST", post, Reply::hang());
        assert_eq!(rig.go().await, Round::Offline);
        rig.fake.reply("POST", post, Reply::status(403));
        assert_eq!(rig.go().await, Round::Done);

        // One was made. Two was not, and someone else opened an issue with
        // that title and nothing in it
        let one = issue(1, "One", Some("Old."), &[]);
        let there = [opened(one, ME, rig.now), issue(2, "Two", None, &[])];
        let issues = rig.serve_issues("jaehho/demo", &there);
        rig.daemon
            .edit(&uid, &notes("Old. And a new paragraph."))
            .unwrap();
        for _ in 0..3 {
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(notes_of(&rig, &uid), "Old. And a new paragraph.");
        assert_eq!(notes_of(&rig, &other), "Old.");
        let now = issues.lock().unwrap().clone();
        assert_eq!(now[0]["body"], "Old. And a new paragraph.");
        assert_eq!(now[1]["body"], "Old.");
        assert!(rig.log().is_empty(), "nothing was replaced here");
    }

    #[tokio::test]
    async fn notes_an_issue_replaces_are_kept_whole_in_the_log() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let there = [issue(1, "One", Some("Old."), &[])];
        let issues = rig.serve_issues("jaehho/demo", &there);
        assert_eq!(rig.go().await, Round::Done);
        let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        // An edit of the issue replaces only what GitHub had
        issues.lock().unwrap()[0]["body"] = "Older.".into();
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(notes_of(&rig, &uid), "Older.");
        assert!(rig.log().is_empty());

        rig.daemon.unlink("jaehho/demo").unwrap();
        let mine = "Older, and mine:\n\n- \"quoted\"\n- 한글";
        rig.daemon.edit(&uid, &notes(mine)).unwrap();
        rig.daemon.link("demo", "jaehho/demo").unwrap();
        for _ in 0..3 {
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(notes_of(&rig, &uid), "Older.", "the issue wins");
        let log = rig.log();
        assert_eq!(log.len(), 1, "said once");
        assert_eq!(
            (log[0].kind.as_str(), log[0].by.as_str()),
            ("notes-replaced", "auto")
        );
        assert_eq!(
            log[0].text,
            "replaced the notes of \"One\" with those of issue jaehho/demo#1, which win when \
             each side has its own"
        );
        let data: serde_json::Value =
            serde_json::from_str(log[0].data.as_deref().unwrap()).unwrap();
        assert_eq!(data["notes"], mine);
        assert_eq!(data["uid"], uid);

        // Put back, they are the side that moved
        rig.daemon.edit(&uid, &notes(mine)).unwrap();
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(notes_of(&rig, &uid), mine);
        assert_eq!(issues.lock().unwrap()[0]["body"], mine);
        assert_eq!(rig.log().len(), 1);
    }

    #[tokio::test]
    async fn the_window_hears_of_a_refusal_and_of_its_end_once() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.pair_up("jaehho/demo", 7, "One");
        rig.serve_issues("jaehho/demo", &[issue(7, "One", None, &[])]);
        let one = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        assert_eq!(rig.go().await, Round::Done);
        rig.daemon.complete(&one).unwrap();
        rig.fake
            .reply("PATCH", "/repos/jaehho/demo/issues/7", Reply::status(403));
        let heard = |rig: &mut Rig| {
            let events = std::iter::from_fn(|| rig.events.try_recv().ok());
            events.filter(|e| matches!(e, Event::Changed)).count()
        };
        heard(&mut rig);

        assert_eq!(rig.go().await, Round::Done);
        assert!(rig.link("jaehho/demo").error.is_some());
        assert_eq!(heard(&mut rig), 1);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(heard(&mut rig), 0, "the same refusal is no news");

        rig.serve_issues("jaehho/demo", &[issue(7, "One", None, &[])]);
        assert_eq!(rig.go().await, Round::Done);
        assert!(rig.link("jaehho/demo").error.is_none());
        assert_eq!(heard(&mut rig), 1);
    }

    /// What a client asks for to make a task repeat every week.
    fn weekly() -> asst_core::api::Change {
        asst_core::api::Change {
            due: Some(Some(asst_core::time::When::Date {
                date: chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap(),
            })),
            rrule: Some(Some("FREQ=WEEKLY".into())),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_refused_change_moves_a_repeating_task_on_once_and_is_sent_again() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.pair_up("jaehho/demo", 7, "Water");
        let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        let renamed = asst_core::api::Change {
            summary: Some("Water the plants".into()),
            ..weekly()
        };
        rig.daemon.edit(&uid, &renamed).unwrap();
        let mut closed = issue(7, "Water", Some("Twice."), &[]);
        closed["state"] = "closed".into();
        rig.serve_issues("jaehho/demo", &[closed.clone()]);
        rig.fake
            .reply("PATCH", "/repos/jaehho/demo/issues/7", Reply::status(403));
        for _ in 0..4 {
            assert_eq!(rig.go().await, Round::Done);
        }
        let list = rig.row("jaehho/demo").list;
        let count = |rig: &Rig| rig.daemon.store().list_tasks(&list).unwrap().len();
        assert_eq!(count(&rig), 2, "the task and one done copy");
        assert!(rig.link("jaehho/demo").error.is_some());

        // GitHub takes changes again: what was not sent is
        let issues = rig.serve_issues("jaehho/demo", &[closed]);
        for _ in 0..2 {
            assert_eq!(rig.go().await, Round::Done);
        }
        let now = issues.lock().unwrap()[0].clone();
        assert_eq!(
            (&now["title"], &now["body"]),
            (&"Water the plants".into(), &"Twice.".into())
        );
        let task = rig.daemon.get(&uid).unwrap().task;
        assert_eq!(task.summary, "Water the plants");
        assert_eq!(task.description.as_deref(), Some("Twice."));
        assert_eq!(count(&rig), 2);
        assert_eq!(rig.link("jaehho/demo").error, None);
    }

    #[tokio::test]
    async fn a_done_occurrence_of_a_held_task_is_held_when_reopened() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.take_new_issues("jaehho/demo");
        rig.file("jaehho/demo", "Send the draft", Some(MEETING));
        let held = rig.daemon.store().by_source(MEETING).unwrap().unwrap();
        rig.daemon.edit(&held.task.uid, &weekly()).unwrap();
        rig.daemon.complete(&held.task.uid).unwrap();
        let rows = rig.daemon.store().list_tasks(&held.list).unwrap();
        let copy = rows.iter().find(|r| r.href != held.href).unwrap();
        rig.daemon.reopen(&copy.task.uid).unwrap();

        assert_eq!(rig.go().await, Round::Done);
        assert!(rig.opened("jaehho/demo").is_empty());
        let found = rig.daemon.store().by_source(MEETING).unwrap().unwrap();
        assert_eq!(found.href, held.href, "its stamp finds the original only");
    }

    #[tokio::test]
    async fn a_request_to_publish_ends_with_the_link() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.take_new_issues("jaehho/demo");
        rig.file("jaehho/demo", "Send the draft", Some(MEETING));
        let uid = rig.daemon.store().by_source(MEETING).unwrap();
        rig.daemon.publish(&uid.unwrap().task.uid).unwrap();
        rig.daemon.unlink("jaehho/demo").unwrap();
        rig.daemon.link("demo", "jaehho/demo").unwrap();
        assert_eq!(rig.go().await, Round::Done);
        assert!(rig.opened("jaehho/demo").is_empty());
    }

    #[tokio::test]
    async fn a_priority_with_no_label_of_its_own_is_left_as_it_is() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.take_new_issues("jaehho/demo");
        // As the window shows them: 1 to 4 high, 5 medium, 6 to 9 low
        let uids: Vec<String> = (0..=9)
            .map(|p| rig.typed("jaehho/demo", &format!("T{p}"), &[Edit::Priority(p)]))
            .collect();
        for _ in 0..3 {
            assert_eq!(rig.go().await, Round::Done);
        }
        let label = |title: &str| {
            let seen = rig.fake.seen().into_iter();
            let mut sent = seen
                .filter(|r| r.method == "POST")
                .map(|r| serde_json::from_str::<serde_json::Value>(&r.body).unwrap());
            let sent = sent.find(|s| s["title"] == title).unwrap();
            sent["labels"][0].as_str().map(str::to_string)
        };
        for (p, uid) in uids.iter().enumerate() {
            assert_eq!(
                usize::from(rig.daemon.get(uid).unwrap().task.priority),
                p,
                "the task's own number"
            );
            let shown = match p {
                0 => None,
                1..=4 => Some("P1"),
                5 => Some("P2"),
                _ => Some("P3"),
            };
            assert_eq!(label(&format!("T{p}")).as_deref(), shown, "{p}");
        }
        assert!(rig.fake.seen().iter().all(|r| r.method != "PATCH"));
    }

    #[tokio::test]
    async fn tasks_of_one_title_keep_their_own_notes_when_linked_again() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let [ann, ben] = ["Ann, about the poster.", "Ben, about the talk."];
        // Listed newest first, as GitHub does; the tasks are oldest first
        let there = [
            issue(2, "Call", Some(ben), &[]),
            issue(1, "Call", Some(ann), &[]),
        ];
        let issues = rig.serve_issues("jaehho/demo", &there);
        let uids = [ann, ben].map(|text| {
            rig.now += chrono::Duration::minutes(1);
            let own = [Edit::Description(Some(text.into()))];
            rig.typed("jaehho/demo", "Call", &own)
        });
        for _ in 0..2 {
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(uids.map(|uid| notes_of(&rig, &uid)), [ann, ben]);
        assert_eq!(*issues.lock().unwrap(), there);
        assert!(rig.log().is_empty());
    }

    #[tokio::test]
    async fn notes_are_put_back_from_the_log_and_the_ones_they_replace_are_kept() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let there = [issue(1, "One", Some("Theirs."), &[])];
        let issues = rig.serve_issues("jaehho/demo", &there);
        let mine = "- mine, \"$HOME\"\n\nand a last line\n\n";
        let old = [Edit::Description(Some(mine.into()))];
        let uid = rig.typed("jaehho/demo", "One", &old);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(notes_of(&rig, &uid), "Theirs.");
        let first = rig.log()[0].id;

        rig.daemon.edit(&uid, &notes("Since.")).unwrap();
        let done = rig.daemon.restore_notes(first).unwrap();
        assert_eq!(done.task.task.description.as_deref(), Some(mine));
        assert_eq!(notes_of(&rig, &uid), mine);
        let log = rig.log();
        assert_eq!((done.changed, done.kept), (true, Some(log[0].id)));
        assert_eq!((log.len(), log[0].by.as_str()), (2, "cli"));
        assert_eq!(
            log[0].text,
            format!("replaced the notes of \"One\" with those kept in row {first}")
        );
        assert_eq!(ReplacedNotes::of(&log[0]).unwrap().notes, "Since.");
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(issues.lock().unwrap()[0]["body"], mine);

        // Again changes nothing, and what it replaced comes back the same way
        let again = rig.daemon.restore_notes(first).unwrap();
        assert_eq!((again.changed, again.kept), (false, None));
        assert_eq!(rig.log().len(), 2);
        rig.daemon.restore_notes(log[0].id).unwrap();
        assert_eq!(notes_of(&rig, &uid), "Since.");
        assert_eq!(ReplacedNotes::of(&rig.log()[0]).unwrap().notes, mine);

        // A task with no notes has none to keep
        rig.daemon.edit(&uid, &notes("")).unwrap();
        let rows = rig.log().len();
        let done = rig.daemon.restore_notes(first).unwrap();
        assert_eq!((done.changed, done.kept), (true, None));
        assert_eq!(rig.log().len(), rows);
    }

    #[tokio::test]
    async fn notes_that_cannot_be_put_back_change_nothing() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.serve_issues("jaehho/demo", &[issue(1, "One", Some("Theirs."), &[])]);
        let old = [Edit::Description(Some("Mine.".into()))];
        let uid = rig.typed("jaehho/demo", "One", &old);
        assert_eq!(rig.go().await, Round::Done);
        let notes_row = rig.log()[0].id;
        let other_row = rig
            .daemon
            .store()
            .gh_log_add(&NewLog {
                at: rig.now,
                repo: "jaehho/demo",
                list: None,
                kind: "repo-archived",
                text: "x",
                data: None,
                by: AUTO,
            })
            .unwrap();
        for row in [other_row, 9999] {
            let said = rig.daemon.restore_notes(row).unwrap_err().to_string();
            let nothing = format!("the log has no replaced notes or title in row {row}");
            assert_eq!(said, nothing);
        }
        assert_eq!(notes_of(&rig, &uid), "Theirs.");

        rig.daemon.delete(&uid).unwrap();
        let said = rig.daemon.restore_notes(notes_row).unwrap_err().to_string();
        assert!(
            said.contains(&format!("asst log --text {notes_row}")),
            "{said}"
        );
        assert_eq!(rig.log().len(), 2);
    }

    #[tokio::test]
    async fn notes_that_a_read_only_list_refuses_are_not_logged_as_replaced() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.serve_issues("jaehho/demo", &[issue(1, "One", Some("Theirs."), &[])]);
        let old = [Edit::Description(Some("Mine.".into()))];
        let uid = rig.typed("jaehho/demo", "One", &old);
        assert_eq!(rig.go().await, Round::Done);
        let mut lists: Vec<RemoteList> = (rig.daemon.store().lists().unwrap().iter())
            .map(remote)
            .collect();
        for list in &mut lists {
            list.writable = false;
        }
        rig.daemon.store().apply_lists(&lists).unwrap();

        assert!(rig.daemon.restore_notes(rig.log()[0].id).is_err());
        assert_eq!(notes_of(&rig, &uid), "Theirs.");
        assert_eq!(rig.log().len(), 1, "nothing was replaced");
    }

    #[tokio::test]
    async fn a_task_another_client_wrote_with_cr_is_sent_once() {
        for text in ["new\r\\ntwo", "new\rtwo"] {
            let mut rig = Rig::new(&["jaehho/demo"]).await;
            rig.publish(9, "jaehho/demo", false);
            let issues = rig.serve_issues("jaehho/demo", &[issue(1, "One", Some("old"), &[])]);
            let list = rig.row("jaehho/demo").list;
            let (daemon, now) = (rig.daemon.clone(), rig.now);
            let put = |tag: &str, notes: &str| {
                let ics = format!(
                    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:U-1\r\n\
                     SUMMARY:One\r\nDESCRIPTION:{notes}\r\nSTATUS:NEEDS-ACTION\r\n\
                     END:VTODO\r\nEND:VCALENDAR\r\n"
                );
                let href = format!("{list}U-1.ics");
                let mut store = daemon.store();
                store.put_server(&list, &href, tag, &ics, now).unwrap();
            };
            put("1", "old");
            assert_eq!(rig.go().await, Round::Done);
            put("2", text);
            for _ in 0..3 {
                assert_eq!(rig.go().await, Round::Done);
            }
            let seen = rig.fake.seen();
            let sent = seen.iter().filter(|r| r.method == "PATCH").count();
            assert_eq!(sent, 1, "{text:?}");
            assert_eq!(issues.lock().unwrap()[0]["body"], "new\ntwo");
        }
    }

    #[tokio::test]
    async fn notes_typed_on_the_web_are_the_same_notes_with_their_line_ends() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        // GitHub's own editor ends lines in CR LF; iCalendar text has one kind
        let web = "one\r\ntwo";
        let there = [1, 2, 3, 4].map(|n| issue(n, &format!("T{n}"), Some(web), &[]));
        let issues = rig.serve_issues("jaehho/demo", &there);
        let list = rig.row("jaehho/demo").list;
        let same = [Edit::Description(Some("one\ntwo".into()))];
        rig.typed("jaehho/demo", "T2", &same);
        // Paired by an asst that remembered the issue's text as it came
        let [quiet, edited] = [(3, "T3"), (4, "T4")].map(|(number, title)| {
            let uid = rig.typed("jaehho/demo", title, &same);
            let pair = Pair {
                number,
                uid: uid.clone(),
                title: title.into(),
                open: true,
                body: Some(web.into()),
                priority: 0,
            };
            rig.daemon.store().gh_pair("jaehho/demo", &pair).unwrap();
            uid
        });
        rig.daemon.edit(&edited, &notes("Newer.")).unwrap();
        let written = |rig: &Rig| rig.daemon.get(&quiet).unwrap().task;
        let before = written(&rig);
        for _ in 0..3 {
            assert_eq!(rig.go().await, Round::Done);
        }
        let seen = rig.fake.seen();
        let patched: Vec<&str> = seen
            .iter()
            .filter(|r| r.method == "PATCH")
            .map(|r| r.path())
            .collect();
        assert_eq!(patched, ["/repos/jaehho/demo/issues/4"]);
        let bodies: Vec<_> = (issues.lock().unwrap().iter())
            .map(|i| i["body"].clone())
            .collect();
        assert_eq!(bodies, [web, web, web, "Newer."]);
        assert_eq!(written(&rig), before);
        let mut all: Vec<String> = (rig.daemon.store().list_tasks(&list).unwrap())
            .into_iter()
            .filter_map(|r| r.task.description)
            .collect();
        all.sort();
        assert_eq!(all, ["Newer.", "one\ntwo", "one\ntwo", "one\ntwo"]);
        assert!(rig.log().is_empty(), "{:?}", rig.log());
    }

    /// What becomes of a change GitHub is asked for.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Lost {
        /// Done, but the answer never comes.
        Answer,
        /// Never done, and no answer either.
        Request,
    }

    /// The next change to issue 1 of the demo repo goes as `lost` says, and
    /// those after it as they should.
    fn lose_one(rig: &Rig, issues: &Arc<Mutex<Vec<serde_json::Value>>>, lost: Lost) {
        let issues = issues.clone();
        let left = Mutex::new(1);
        let one = "/repos/jaehho/demo/issues/1";
        rig.fake.on("PATCH", one, move |req| {
            let mut left = left.lock().unwrap();
            let lose = *left > 0;
            *left = 0;
            if !lose || lost == Lost::Answer {
                patch(&mut issues.lock().unwrap()[0], &req.body);
            }
            match lose {
                true => Reply::cut(),
                false => Reply::json(200, "{}"),
            }
        });
    }

    /// One field of a task or an issue, as the walk below changes it.
    fn say(field: &str, value: &str) -> asst_core::api::Change {
        let mut c = asst_core::api::Change::default();
        match field {
            "title" => c.summary = Some(value.into()),
            "notes" => c.description = Some(Some(value.into())),
            _ => c.priority = Some(value.parse().unwrap()),
        }
        c
    }

    /// (title, notes, priority level, open)
    type Four = (String, String, u8, bool);

    fn task_says(rig: &Rig, uid: &str) -> Four {
        let t = rig.daemon.get(uid).unwrap().task;
        let level = asst_core::task::priority_level(t.priority);
        let open = t.is_open();
        (t.summary, t.description.unwrap_or_default(), level, open)
    }

    fn issue_says(i: &serde_json::Value) -> Four {
        let labels = i["labels"].to_string();
        let level = (1..=3).find(|n| labels.contains(&format!("P{n}")));
        (
            i["title"].as_str().unwrap().into(),
            i["body"].as_str().unwrap_or_default().into(),
            level.unwrap_or(4),
            i["state"] == "open",
        )
    }

    /// The task changes a field to B and the request is lost; the issue may
    /// change it to C on the web; the task may change it again, to D or back
    /// to A. The issue wins when someone changed it there, else the task's
    /// last word stands, and both sides end the same.
    #[tokio::test]
    async fn an_edit_after_a_lost_answer_to_a_change_stands() {
        let values = [
            ("title", ["A", "B", "C", "D"]),
            ("notes", ["A", "B", "C", "D"]),
            ("priority", ["4", "1", "2", "3"]),
        ];
        for (field, [a, b, c, d]) in values {
            for lost in [Lost::Answer, Lost::Request] {
                for (there, last) in [None, Some(c)]
                    .into_iter()
                    .flat_map(|there| [None, Some(d), Some(a)].map(|last| (there, last)))
                {
                    let case = format!("{field}: {lost:?} lost, {there:?} there, {last:?} here");
                    let mut rig = Rig::new(&["jaehho/demo"]).await;
                    rig.publish(9, "jaehho/demo", false);
                    let issues = rig.serve_issues("jaehho/demo", &[issue(1, "A", Some("A"), &[])]);
                    assert_eq!(rig.go().await, Round::Done);
                    let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);

                    rig.daemon.edit(&uid, &say(field, b)).unwrap();
                    lose_one(&rig, &issues, lost);
                    assert_eq!(rig.go().await, Round::Offline, "{case}");
                    if let Some(value) = there {
                        let mut all = issues.lock().unwrap();
                        match field {
                            "title" => all[0]["title"] = value.into(),
                            "notes" => all[0]["body"] = value.into(),
                            _ => all[0]["labels"] = serde_json::json!([{ "name": "P2" }]),
                        }
                    }
                    if let Some(value) = last {
                        rig.daemon.edit(&uid, &say(field, value)).unwrap();
                    }
                    for _ in 0..3 {
                        rig.now += chrono::Duration::minutes(2);
                        assert_eq!(rig.go().await, Round::Done, "{case}");
                    }

                    let mut want = ("A".to_string(), "A".to_string(), 4, true);
                    let stands = there.or(last).unwrap_or(b);
                    match field {
                        "title" => want.0 = stands.into(),
                        "notes" => want.1 = stands.into(),
                        _ => want.2 = stands.parse().unwrap(),
                    }
                    assert_eq!(task_says(&rig, &uid), want, "{case}");
                    assert_eq!(issue_says(&issues.lock().unwrap()[0]), want, "{case}");
                    // Notes of the task's own that lose are in the log
                    let gone = field == "notes" && there.is_some() && last != Some(a);
                    assert_eq!(rig.log().len(), usize::from(gone), "{case}");
                    let left = rig.daemon.store().gh_sent("jaehho/demo").unwrap();
                    assert!(left.is_empty(), "{case}: {left:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_task_reopened_after_a_lost_answer_stays_open() {
        for lost in [Lost::Answer, Lost::Request] {
            let mut rig = Rig::new(&["jaehho/demo"]).await;
            rig.publish(9, "jaehho/demo", false);
            let issues = rig.serve_issues("jaehho/demo", &[issue(1, "One", None, &[])]);
            assert_eq!(rig.go().await, Round::Done);
            let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
            rig.daemon.complete(&uid).unwrap();
            lose_one(&rig, &issues, lost);
            assert_eq!(rig.go().await, Round::Offline);
            rig.daemon.reopen(&uid).unwrap();
            for _ in 0..2 {
                rig.now += chrono::Duration::minutes(2);
                assert_eq!(rig.go().await, Round::Done);
            }
            assert!(rig.daemon.get(&uid).unwrap().task.is_open(), "{lost:?}");
            assert_eq!(issues.lock().unwrap()[0]["state"], "open", "{lost:?}");

            // What was sent is not remembered past that look: closing the
            // issue on the web is news
            issues.lock().unwrap()[0]["state"] = "closed".into();
            assert_eq!(rig.go().await, Round::Done);
            assert!(!rig.daemon.get(&uid).unwrap().task.is_open(), "{lost:?}");
        }
    }

    /// GitHub can list an issue as it was for a moment after a change, and
    /// an edit here starts a pass at once.
    #[tokio::test]
    async fn a_listing_from_before_a_lost_change_is_not_taken_for_its_answer() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = rig.serve_issues("jaehho/demo", &[issue(1, "A", None, &[])]);
        assert_eq!(rig.go().await, Round::Done);
        let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        rig.daemon.edit(&uid, &say("title", "B")).unwrap();
        lose_one(&rig, &issues, Lost::Answer);
        assert_eq!(rig.go().await, Round::Offline);
        let changed = issues.lock().unwrap()[0].clone();

        issues.lock().unwrap()[0]["title"] = "A".into();
        rig.daemon.edit(&uid, &say("title", "A")).unwrap();
        rig.now += chrono::Duration::seconds(2);
        assert_eq!(rig.go().await, Round::Done);
        issues.lock().unwrap()[0] = changed;
        rig.now += chrono::Duration::seconds(2);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(task_says(&rig, &uid).0, "A");
        assert_eq!(issues.lock().unwrap()[0]["title"], "A");
    }

    #[tokio::test]
    async fn an_edit_after_several_lost_answers_stands() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = rig.serve_issues("jaehho/demo", &[issue(1, "A", None, &[])]);
        assert_eq!(rig.go().await, Round::Done);
        let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        for (title, lost) in [
            ("B", Lost::Answer),
            ("C", Lost::Request),
            ("D", Lost::Answer),
            ("E", Lost::Answer),
        ] {
            rig.daemon.edit(&uid, &say("title", title)).unwrap();
            lose_one(&rig, &issues, lost);
            rig.now += chrono::Duration::minutes(2);
            assert_eq!(rig.go().await, Round::Offline);
        }
        rig.daemon.edit(&uid, &say("title", "F")).unwrap();
        rig.now += chrono::Duration::minutes(2);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(task_says(&rig, &uid).0, "F");
        assert_eq!(issues.lock().unwrap()[0]["title"], "F");
    }

    #[tokio::test]
    async fn a_refused_change_is_not_one_whose_answer_was_lost() {
        for (status, kept) in [(403, 0), (422, 0), (502, 1)] {
            let mut rig = Rig::new(&["jaehho/demo"]).await;
            rig.publish(9, "jaehho/demo", false);
            let issues = rig.serve_issues("jaehho/demo", &[issue(1, "A", None, &[])]);
            assert_eq!(rig.go().await, Round::Done);
            let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
            rig.daemon.edit(&uid, &say("title", "B")).unwrap();
            let one = "/repos/jaehho/demo/issues/1";
            rig.fake.reply("PATCH", one, Reply::status(status));
            assert_eq!(rig.go().await, Round::Done);
            let sent = rig.daemon.store().gh_sent("jaehho/demo").unwrap();
            assert_eq!(sent.len(), kept, "{status}");
            // The next pass may wait to ask again; the list still says why
            assert_eq!(rig.go().await, Round::Done);
            assert!(rig.link("jaehho/demo").error.is_some(), "{status}");

            if kept == 0 {
                // So B on the web is someone's change, and wins
                issues.lock().unwrap()[0]["title"] = "B".into();
                rig.daemon.edit(&uid, &say("title", "C")).unwrap();
                assert_eq!(rig.go().await, Round::Done);
                assert_eq!(task_says(&rig, &uid).0, "B", "{status}");
            }
        }
    }

    /// GitHub without issues, whose first request to open one goes as `lost`
    /// says and which takes those after it. What it holds.
    fn lose_first_issue(rig: &Rig, lost: Lost) -> Arc<Mutex<Vec<serde_json::Value>>> {
        lose_issue_after(rig, 0, lost)
    }

    /// The same, but it takes the first `taken` of them.
    fn lose_issue_after(rig: &Rig, taken: usize, lost: Lost) -> Arc<Mutex<Vec<serde_json::Value>>> {
        let there = [1, 2, 3].map(|n| issue(n, "", None, &[]));
        let issues = rig.serve_issues("jaehho/demo", &there);
        issues.lock().unwrap().clear();
        let all = issues.clone();
        let asked = Mutex::new(0);
        let now = rig.now;
        let post = "/repos/jaehho/demo/issues";
        rig.fake.on("POST", post, move |req| {
            let lose = *asked.lock().unwrap() == taken;
            *asked.lock().unwrap() += 1;
            if lose && lost == Lost::Request {
                return Reply::cut();
            }
            let mut all = all.lock().unwrap();
            let new = issue(all.len() as u32 + 1, "", None, &[]);
            let mut new = opened(new, ME, now);
            patch(&mut new, &req.body);
            all.push(new.clone());
            match lose {
                true => Reply::cut(),
                false => Reply::json(201, &new.to_string()),
            }
        });
        issues
    }

    #[tokio::test]
    async fn an_edit_after_a_lost_answer_to_a_new_issue_stands() {
        let edits: [(&str, Act); 6] = [
            ("nothing", |_, _| {}),
            ("renamed", |rig, uid| {
                rig.daemon.edit(uid, &say("title", "Two")).unwrap();
            }),
            ("new notes", |rig, uid| {
                rig.daemon.edit(uid, &say("notes", "Newer.")).unwrap();
            }),
            ("both, and a priority", |rig, uid| {
                rig.daemon.edit(uid, &say("title", "Two")).unwrap();
                rig.daemon.edit(uid, &say("notes", "Newer.")).unwrap();
                rig.daemon.edit(uid, &say("priority", "1")).unwrap();
            }),
            ("completed", |rig, uid| {
                rig.daemon.complete(uid).unwrap();
            }),
            ("deleted", |rig, uid| rig.daemon.delete(uid).unwrap()),
        ];
        for (what, edit) in edits {
            for lost in [Lost::Answer, Lost::Request] {
                let case = format!("{what}, {lost:?} lost");
                let mut rig = Rig::new(&["jaehho/demo"]).await;
                rig.publish(9, "jaehho/demo", false);
                let issues = lose_first_issue(&rig, lost);
                let old = [Edit::Description(Some("Old.".into()))];
                let uid = rig.typed("jaehho/demo", "One", &old);
                assert_eq!(rig.go().await, Round::Offline, "{case}");
                edit(&rig, &uid);
                let here = (what != "deleted").then(|| task_says(&rig, &uid));
                for _ in 0..3 {
                    rig.now += chrono::Duration::minutes(2);
                    assert_eq!(rig.go().await, Round::Done, "{case}");
                }

                let list = rig.row("jaehho/demo").list;
                let tasks = rig.daemon.store().list_tasks(&list).unwrap();
                assert_eq!(tasks.len(), usize::from(here.is_some()), "{case}");
                let there: Vec<Four> = issues.lock().unwrap().iter().map(issue_says).collect();
                let gone = ("One".to_string(), "Old.".to_string(), 4, false);
                let want = match (here.clone(), lost) {
                    // Done with before GitHub ever heard of it
                    (None | Some((.., false)), Lost::Request) => vec![],
                    (None, Lost::Answer) => vec![gone],
                    (Some(here), _) => vec![here],
                };
                assert_eq!(there, want, "{case}");
                if let Some(here) = here {
                    assert_eq!(task_says(&rig, &uid), here, "{case}");
                }
                assert!(rig.log().is_empty(), "{case}");
                let left = rig.daemon.store().gh_sent("jaehho/demo").unwrap();
                assert!(left.is_empty(), "{case}: {left:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_new_issue_that_is_not_listed_yet_is_not_opened_again() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = lose_first_issue(&rig, Lost::Answer);
        let uid = rig.typed("jaehho/demo", "One", &[]);
        assert_eq!(rig.go().await, Round::Offline);
        let made = std::mem::take(&mut *issues.lock().unwrap());
        rig.daemon.edit(&uid, &say("title", "Two")).unwrap();
        rig.now += chrono::Duration::seconds(2);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo"), ["One"]);

        *issues.lock().unwrap() = made;
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo"), ["One"]);
        assert_eq!(issues.lock().unwrap()[0]["title"], "Two");
        let list = rig.row("jaehho/demo").list;
        assert_eq!(rig.daemon.store().list_tasks(&list).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn someone_elses_issue_is_not_taken_for_a_lost_one() {
        // While the request is unanswered: one with other notes
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = lose_first_issue(&rig, Lost::Request);
        let old = [Edit::Description(Some("Mine.".into()))];
        let uid = rig.typed("jaehho/demo", "One", &old);
        assert_eq!(rig.go().await, Round::Offline);
        let theirs = issue(1, "One", Some("Theirs."), &[]);
        issues.lock().unwrap().push(theirs.clone());
        rig.daemon.edit(&uid, &say("title", "Two")).unwrap();
        for _ in 0..3 {
            rig.now += chrono::Duration::minutes(2);
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(issues.lock().unwrap()[0], theirs);
        assert_eq!(issues.lock().unwrap()[1]["title"], "Two");
        assert_eq!(issues.lock().unwrap().len(), 2);
        assert_eq!(task_says(&rig, &uid).0, "Two");

        // Once a pass has seen that nothing came of the request: the same
        // title and notes are a new issue
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = lose_first_issue(&rig, Lost::Request);
        let uid = rig.typed("jaehho/demo", "One", &[]);
        assert_eq!(rig.go().await, Round::Offline);
        rig.daemon.complete(&uid).unwrap();
        rig.now += chrono::Duration::minutes(2);
        assert_eq!(rig.go().await, Round::Done);
        issues.lock().unwrap().push(issue(1, "One", None, &[]));
        for _ in 0..2 {
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(issues.lock().unwrap()[0]["state"], "open");
        assert_eq!(Rig::all_but(&rig.daemon, "jaehho/demo", "").len(), 1);
    }

    #[tokio::test]
    async fn an_issue_with_another_tasks_notes_is_not_paired_by_title_alone() {
        let noted = |text: &str| [Edit::Description(Some(text.into()))];
        // Whose notes the issue has: a task done while the list was not
        // linked, one kept off the public repo, one with an issue already
        for other in ["done", "held", "paired"] {
            let mut rig = Rig::new(&["jaehho/demo"]).await;
            rig.publish(9, "jaehho/demo", false);
            let mut there = vec![issue(1, "Call", Some("Ann."), &[])];
            if other == "paired" {
                there.push(issue(2, "Call", Some("Ann."), &[]));
            }
            let issues = rig.serve_issues("jaehho/demo", &there);
            let ann = rig.typed("jaehho/demo", "Call", &noted("Ann."));
            match other {
                "done" => drop(rig.daemon.complete(&ann).unwrap()),
                "held" => {
                    let stamp = [Edit::Source(Some("steno:dev/1".into()))];
                    let mut store = rig.daemon.store();
                    let href = store.find(&ann).unwrap().href;
                    store.edit(&href, &stamp, rig.now).unwrap();
                }
                _ => {}
            }
            let ben = rig.typed("jaehho/demo", "Call", &noted("Ben."));
            for _ in 0..2 {
                assert_eq!(rig.go().await, Round::Done);
            }
            assert_eq!(notes_of(&rig, &ben), "Ben.", "{other}");
            assert_eq!(notes_of(&rig, &ann), "Ann.", "{other}");
            assert!(rig.log().is_empty(), "{other}");
            // The issue is left as it is, and has a task as any open one does
            assert_eq!(issues.lock().unwrap()[..], there, "{other}");
            let pairs = rig.daemon.store().gh_pairs("jaehho/demo").unwrap();
            assert_eq!(pairs.len(), there.len(), "{other}");
            assert!(pairs.iter().all(|p| p.uid != ben), "{other}");
        }
    }

    /// Something he does to a task.
    type Act = fn(&Rig, &str);

    /// A request to open an issue never arrives, and an issue of that very
    /// title appears before the next listing.
    #[tokio::test]
    async fn an_issue_someone_else_opened_is_not_taken_for_a_lost_one() {
        let acts: [(&str, Act); 3] = [
            ("done", |rig, uid| {
                rig.daemon.complete(uid).unwrap();
            }),
            ("renamed", |rig, uid| {
                rig.daemon.edit(uid, &say("title", "Mine")).unwrap();
            }),
            ("deleted", |rig, uid| rig.daemon.delete(uid).unwrap()),
        ];
        let minutes = chrono::Duration::minutes;
        for (what, act) in acts {
            // (who opened it, how long after the request, whether GitHub
            // says whose the token is)
            for (who, later, known) in [
                ("someone", minutes(0), true),
                (ME, minutes(5), true),
                (ME, minutes(-5), true),
                ("someone", minutes(5), false),
            ] {
                let case = format!("{what}, {who} {later} later, {known}");
                let mut rig = Rig::new(&["jaehho/demo"]).await;
                rig.publish(9, "jaehho/demo", false);
                if !known {
                    rig.fake.reply("GET", "/user", Reply::status(403));
                }
                let issues = lose_first_issue(&rig, Lost::Request);
                let uid = rig.typed("jaehho/demo", "Fix typo", &[]);
                let before = rig.now;
                assert_eq!(rig.go().await, Round::Offline, "{case}");
                // The request went out a moment after the round began
                let edge = match later > minutes(0) {
                    true => chrono::Duration::seconds(5),
                    false => minutes(0),
                };
                let theirs = issue(1, "Fix typo", None, &[]);
                let theirs = opened(theirs, who, before + later + edge);
                issues.lock().unwrap().push(theirs.clone());
                act(&rig, &uid);
                for _ in 0..3 {
                    rig.now += chrono::Duration::minutes(5);
                    assert_eq!(rig.go().await, Round::Done, "{case}");
                }
                assert_eq!(issues.lock().unwrap()[0], theirs, "{case}");
            }
        }
    }

    #[tokio::test]
    async fn a_lost_issue_is_found_when_github_does_not_say_whose_the_token_is() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        rig.fake.reply("GET", "/user", Reply::status(403));
        let issues = lose_first_issue(&rig, Lost::Answer);
        let uid = rig.typed("jaehho/demo", "One", &[]);
        assert_eq!(rig.go().await, Round::Offline);
        rig.daemon.edit(&uid, &say("title", "Two")).unwrap();
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.opened("jaehho/demo"), ["One"]);
        assert_eq!(issues.lock().unwrap()[0]["title"], "Two");
    }

    #[tokio::test]
    async fn a_lost_new_issue_that_was_closed_on_the_web_is_not_opened_again() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = lose_first_issue(&rig, Lost::Answer);
        // One he closed long ago, and one he closed just before
        let old = opened(
            issue(9, "One", None, &[]),
            ME,
            rig.now - chrono::Duration::days(9),
        );
        let uid = rig.typed("jaehho/demo", "One", &[]);
        assert_eq!(rig.go().await, Round::Offline);
        issues.lock().unwrap()[0]["state"] = "closed".into();
        let mut old = old;
        old["state"] = "closed".into();
        issues.lock().unwrap().push(old.clone());
        for _ in 0..3 {
            rig.now += chrono::Duration::minutes(2);
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(rig.opened("jaehho/demo"), ["One"]);
        assert!(!rig.daemon.get(&uid).unwrap().task.is_open());
        assert_eq!(issues.lock().unwrap()[1], old);
    }

    /// GitHub reopens an issue without saying so, and he deletes the task
    /// while a listing still shows the issue closed: two sides that seem done
    /// with each other.
    #[tokio::test]
    async fn a_pair_that_waits_for_word_is_not_forgotten() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = rig.serve_issues("jaehho/demo", &[issue(1, "One", None, &[])]);
        assert_eq!(rig.go().await, Round::Done);
        let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        rig.daemon.complete(&uid).unwrap();
        assert_eq!(rig.go().await, Round::Done);
        rig.daemon.reopen(&uid).unwrap();
        lose_one(&rig, &issues, Lost::Answer);
        assert_eq!(rig.go().await, Round::Offline);

        rig.daemon.delete(&uid).unwrap();
        issues.lock().unwrap()[0]["state"] = "closed".into();
        rig.now += chrono::Duration::seconds(2);
        assert_eq!(rig.go().await, Round::Done);
        issues.lock().unwrap()[0]["state"] = "open".into();
        for _ in 0..2 {
            rig.now += chrono::Duration::minutes(2);
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(issues.lock().unwrap()[0]["state"], "closed");
        let left = rig.daemon.store().list_tasks("/cal/demo/").unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    /// An issue can slip from one page to the next while they are read.
    #[tokio::test]
    async fn a_listing_without_the_issue_does_not_settle_a_lost_change() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = rig.serve_issues("jaehho/demo", &[issue(1, "A", None, &[])]);
        let one = "/repos/jaehho/demo/issues/1";
        rig.fake.reply("GET", one, Reply::json(200, "{}"));
        assert_eq!(rig.go().await, Round::Done);
        let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
        rig.daemon.edit(&uid, &say("title", "B")).unwrap();
        lose_one(&rig, &issues, Lost::Answer);
        assert_eq!(rig.go().await, Round::Offline);

        rig.daemon.edit(&uid, &say("title", "C")).unwrap();
        let there = std::mem::take(&mut *issues.lock().unwrap());
        rig.now += chrono::Duration::seconds(2);
        assert_eq!(rig.go().await, Round::Done);
        *issues.lock().unwrap() = there;
        rig.now += chrono::Duration::minutes(2);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(task_says(&rig, &uid).0, "C");
        assert_eq!(issues.lock().unwrap()[0]["title"], "C");
    }

    #[tokio::test]
    async fn a_lost_new_issue_is_known_by_blank_notes_too() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = lose_first_issue(&rig, Lost::Answer);
        let blank = [Edit::Description(Some(" \n".into()))];
        let uid = rig.typed("jaehho/demo", "One", &blank);
        assert_eq!(rig.go().await, Round::Offline);
        rig.daemon.edit(&uid, &say("title", "Two")).unwrap();
        for _ in 0..2 {
            rig.now += chrono::Duration::minutes(2);
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(rig.opened("jaehho/demo"), ["One"]);
        assert_eq!(issues.lock().unwrap()[0]["title"], "Two");
        assert_eq!(notes_of(&rig, &uid), " \n", "his to clear");
    }

    #[tokio::test]
    async fn a_request_has_the_time_it_was_sent_at_not_the_rounds() {
        let mut rig = Rig::new(&["jaehho/a", "jaehho/b"]).await;
        rig.publish(9, "jaehho/a", false);
        rig.publish(10, "jaehho/b", false);
        // Each short of the client's patience
        let slow = Duration::from_millis(200);
        for path in ["/repos/jaehho/a", "/repos/jaehho/a/issues"] {
            let body = match path.ends_with("issues") {
                true => "[]".to_string(),
                false => record(9, "jaehho/a", false),
            };
            rig.fake.on("GET", path, move |_| {
                std::thread::sleep(slow);
                Reply::json(200, &body)
            });
        }
        rig.typed("jaehho/b", "One", &[]);
        let post = "/repos/jaehho/b/issues";
        rig.fake.reply("POST", post, Reply::cut());
        assert_eq!(rig.go().await, Round::Offline);
        let sent = rig.daemon.store().gh_sent("jaehho/b").unwrap();
        let after = (sent[0].at - rig.now).to_std().unwrap();
        assert!(after >= 2 * slow, "{after:?}");
    }

    #[tokio::test]
    async fn a_task_moved_away_and_back_after_a_lost_answer_stays_open() {
        for lost in [Lost::Answer, Lost::Request] {
            let mut rig = Rig::new(&["jaehho/demo"]).await;
            rig.publish(9, "jaehho/demo", false);
            let issues = rig.serve_issues("jaehho/demo", &[issue(1, "One", None, &[])]);
            assert_eq!(rig.go().await, Round::Done);
            let uid = Rig::all_but(&rig.daemon, "jaehho/demo", "").remove(0);
            let to = |list: &str| asst_core::api::Change {
                list: Some(list.into()),
                ..Default::default()
            };
            rig.daemon.edit(&uid, &to(INBOX)).unwrap();
            lose_one(&rig, &issues, lost);
            assert_eq!(rig.go().await, Round::Offline);
            rig.daemon.edit(&uid, &to("/cal/demo/")).unwrap();
            for _ in 0..2 {
                rig.now += chrono::Duration::minutes(2);
                assert_eq!(rig.go().await, Round::Done);
            }
            assert!(rig.daemon.get(&uid).unwrap().task.is_open(), "{lost:?}");
            assert_eq!(issues.lock().unwrap()[0]["state"], "open", "{lost:?}");
            assert!(rig.opened("jaehho/demo").is_empty(), "{lost:?}");
        }
    }

    /// A GitHub that does not always do as it is asked, or say so, for the
    /// walk below.
    struct Flaky {
        dice: Dice,
        now: DateTime<Utc>,
        /// From here on all is well.
        calm: bool,
        issues: Vec<serde_json::Value>,
        /// An issue as it was before a change that was not answered, and
        /// when: until a listing shows the change, one within the minute may
        /// not. `None` was no issue yet.
        old: HashMap<usize, (DateTime<Utc>, Option<serde_json::Value>)>,
        trace: Vec<String>,
    }

    impl Flaky {
        /// A request to change an issue, or to open one.
        fn asked(&mut self, at: Option<usize>, body: &str) -> Reply {
            let (done, reply) = match if self.calm { 9 } else { self.dice.roll(10) } {
                0..=2 => (true, Reply::cut()),
                3 => (false, Reply::cut()),
                4 => (true, Reply::status(502)),
                5 => (false, Reply::status(502)),
                6 => (false, Reply::status(422)),
                _ => (true, Reply::json(200, "")),
            };
            let answer = (reply.status, reply.cut);
            (self.trace).push(format!("  {at:?} {body}: done {done}, {answer:?}"));
            if !done {
                return reply;
            }
            let (at, was) = match at {
                Some(at) => (at, Some(self.issues[at].clone())),
                None => {
                    let new = issue(self.issues.len() as u32 + 1, "", None, &[]);
                    self.issues.push(opened(new, ME, self.now));
                    (self.issues.len() - 1, None)
                }
            };
            patch(&mut self.issues[at], body);
            if answer != (200, false) {
                self.old.insert(at, (self.now, was));
                return reply;
            }
            self.old.remove(&at);
            Reply::json(200, &self.issues[at].to_string())
        }

        fn listing(&mut self) -> Reply {
            let mut out = Vec::new();
            for (at, issue) in self.issues.iter().enumerate() {
                let old = self.old.get(&at).filter(|(since, _)| {
                    !self.calm && self.now - *since < chrono::Duration::seconds(50)
                });
                match old {
                    Some((_, was)) if self.dice.roll(2) == 0 => {
                        self.trace.push(format!("  {at} is listed as it was"));
                        out.extend(was.clone());
                    }
                    _ => {
                        self.old.remove(&at);
                        out.push(issue.clone());
                    }
                }
            }
            Reply::json(200, &serde_json::json!(out).to_string())
        }
    }

    /// Who said what of a field, here and on the web.
    #[derive(Default)]
    struct Said {
        here: String,
        web: Option<String>,
        web_last: bool,
    }

    impl Said {
        fn here(&mut self, value: &str) {
            self.here = value.into();
            self.web_last = false;
        }

        fn web(&mut self, value: &str) {
            self.web = Some(value.into());
            self.web_last = true;
        }

        /// The last word stands, but the web's when both changed it.
        fn allows(&self, now: &str) -> bool {
            self.web.as_deref() == Some(now) || (!self.web_last && self.here == now)
        }
    }

    /// A task of the walk, and all that was done to it.
    struct Typed {
        uid: String,
        titles: Vec<String>,
        title: Said,
        notes: Said,
        open_here: Option<bool>,
        open_web: Option<bool>,
        away: bool,
        moved: bool,
        gone: bool,
    }

    /// Tasks and their issues are changed on both sides while GitHub loses
    /// requests and answers, fails, refuses, and lists issues as they were.
    /// Whatever happens: one task and one issue for each task typed, both
    /// saying the same, nobody's last word undone, and then quiet.
    #[tokio::test]
    async fn whatever_answers_are_lost_no_edit_is() {
        // Of the seeds that fail when `settle` does nothing, never waits, or
        // takes an issue asst closed for a new one: that last, 3 in 1000 do
        answers_are_lost([1, 2, 10, 283, 330, 333]).await;
    }

    /// The same for long: `cargo test -p asstd soak_whatever_answers --
    /// --ignored` (about a second a seed).
    #[tokio::test]
    #[ignore = "takes minutes"]
    async fn soak_whatever_answers_are_lost_no_edit_is() {
        answers_are_lost(soak_seeds(1..=600)).await;
    }

    async fn answers_are_lost(seeds: impl IntoIterator<Item = u64>) {
        const REPO: &str = "jaehho/demo";
        const LIST: &str = "/cal/demo/";
        for seed in seeds {
            let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut rig = Rig::new(&[REPO]).await;
            rig.publish(9, REPO, false);
            let world = Arc::new(Mutex::new(Flaky {
                dice: Dice(seed.wrapping_mul(0xBF58_476D_1CE4_E5B9)),
                now: rig.now,
                calm: false,
                issues: Vec::new(),
                old: HashMap::new(),
                trace: Vec::new(),
            }));
            let path = format!("/repos/{REPO}/issues");
            let w = world.clone();
            (rig.fake).on("GET", &path, move |_| w.lock().unwrap().listing());
            let w = world.clone();
            (rig.fake).on("POST", &path, move |r| {
                w.lock().unwrap().asked(None, &r.body)
            });
            for at in 0..20 {
                let one = format!("{path}/{}", at + 1);
                let w = world.clone();
                (rig.fake).on("PATCH", &one, move |r| {
                    w.lock().unwrap().asked(Some(at), &r.body)
                });
                let w = world.clone();
                (rig.fake).on("GET", &one, move |_| {
                    match w.lock().unwrap().issues.get(at) {
                        Some(i) => Reply::json(200, &i.to_string()),
                        None => Reply::status(404),
                    }
                });
            }
            let told = |line: String| world.lock().unwrap().trace.push(line);
            let to = |list: &str| asst_core::api::Change {
                list: Some(list.into()),
                ..Default::default()
            };

            let mut all: Vec<Typed> = Vec::new();
            for n in 0..2 {
                let (title, notes) = (format!("T{n}"), format!("N{n}"));
                let own = [Edit::Description(Some(notes.clone()))];
                let mut typed = Typed {
                    uid: rig.typed(REPO, &title, &own),
                    titles: vec![title.clone()],
                    title: Said::default(),
                    notes: Said::default(),
                    open_here: None,
                    open_web: None,
                    away: false,
                    moved: false,
                    gone: false,
                };
                typed.title.here(&title);
                typed.notes.here(&notes);
                all.push(typed);
            }
            for step in 0..18 {
                let which = dice.roll(2) as usize;
                let t = &mut all[which];
                let word = format!("s{step}");
                match dice.roll(16) {
                    0..=6 => {
                        let secs = [1, 5, 20, 70, 130, 4000][dice.roll(6) as usize];
                        rig.now += chrono::Duration::seconds(secs);
                        world.lock().unwrap().now = rig.now;
                        if dice.roll(12) == 0 {
                            rig.restart();
                        }
                        told(format!("{secs} s, a round"));
                        rig.go().await;
                    }
                    7..=11 if !t.gone => match dice.roll(12) {
                        0..=2 => {
                            told(format!("{which} here: title {word}"));
                            rig.daemon.edit(&t.uid, &say("title", &word)).unwrap();
                            t.title.here(&word);
                            t.titles.push(word);
                        }
                        3..=4 => {
                            told(format!("{which} here: notes {word}"));
                            rig.daemon.edit(&t.uid, &say("notes", &word)).unwrap();
                            t.notes.here(&word);
                        }
                        5..=6 => {
                            let open = !task_says(&rig, &t.uid).3;
                            told(format!("{which} here: open {open}"));
                            match open {
                                true => rig.daemon.reopen(&t.uid).unwrap(),
                                false => rig.daemon.complete(&t.uid).unwrap(),
                            };
                            t.open_here = Some(open);
                        }
                        7..=10 => {
                            t.away = !t.away;
                            t.moved = true;
                            told(format!("{which} here: away {}", t.away));
                            let list = if t.away { INBOX } else { LIST };
                            rig.daemon.edit(&t.uid, &to(list)).unwrap();
                        }
                        _ => {
                            told(format!("{which} here: deleted"));
                            rig.daemon.delete(&t.uid).unwrap();
                            t.gone = true;
                        }
                    },
                    12..=15 if !t.gone && !t.moved => {
                        let pairs = rig.daemon.store().gh_pairs(REPO).unwrap();
                        let Some(pair) = pairs.iter().find(|p| p.uid == t.uid) else {
                            continue;
                        };
                        let at = pair.number as usize - 1;
                        let mut w = world.lock().unwrap();
                        w.old.remove(&at);
                        match dice.roll(3) {
                            0 => {
                                w.issues[at]["title"] = word.clone().into();
                                t.title.web(&word);
                                t.titles.push(word.clone());
                            }
                            1 => {
                                w.issues[at]["body"] = word.clone().into();
                                t.notes.web(&word);
                            }
                            _ => {
                                let open = w.issues[at]["state"] != "open";
                                let state = if open { "open" } else { "closed" };
                                w.issues[at]["state"] = state.into();
                                t.open_web = Some(open);
                            }
                        }
                        let now = w.issues[at].to_string();
                        w.trace.push(format!("{which} on the web: {now}"));
                    }
                    _ => {}
                }
            }

            world.lock().unwrap().calm = true;
            for t in all.iter().filter(|t| t.away && !t.gone) {
                rig.daemon.edit(&t.uid, &to(LIST)).unwrap();
            }
            let wrote = |rig: &Rig| {
                let seen = rig.fake.seen();
                seen.iter().filter(|r| r.method != "GET").count()
            };
            let mut writes = Vec::new();
            for _ in 0..5 {
                rig.now += chrono::Duration::minutes(2);
                world.lock().unwrap().now = rig.now;
                told("a round in peace".into());
                assert_eq!(rig.go().await, Round::Done);
                writes.push(wrote(&rig));
            }

            let world = world.lock().unwrap();
            let story = format!("seed {seed}\n{}", world.trace.join("\n"));
            assert_eq!(writes[2], writes[4], "it goes on writing: {story}");
            let left = rig.daemon.store().gh_sent(REPO).unwrap();
            assert!(left.is_empty(), "{left:?}: {story}");
            // An issue reopened on the web after its task was deleted is a
            // task again, as any open issue is
            let again = |t: &&Typed| t.gone && t.open_web.is_some();
            let tasks = rig.daemon.store().list_tasks(LIST).unwrap().len();
            let kept = all.iter().filter(|t| !t.gone).count();
            assert!(
                (kept..=kept + all.iter().filter(again).count()).contains(&tasks),
                "{tasks} tasks: {story}"
            );
            for t in &all {
                let its: Vec<Four> = (world.issues.iter())
                    .filter(|i| t.titles.iter().any(|title| i["title"] == title.as_str()))
                    .map(issue_says)
                    .collect();
                let open = its.iter().filter(|i| i.3).count();
                if t.gone {
                    assert!(open == 0 || t.open_web.is_some(), "{its:?}: {story}");
                    continue;
                }
                let here = task_says(&rig, &t.uid);
                assert_eq!(open, usize::from(here.3), "{here:?} {its:?}: {story}");
                let open = match (t.open_here, t.open_web) {
                    (Some(_), Some(_)) => None,
                    // It can have been moved before a pass saw the web's
                    (None, Some(_)) if t.moved => None,
                    (one, other) => Some(one.or(other).unwrap_or(true)),
                };
                assert_eq!(here.3, open.unwrap_or(here.3), "{here:?}: {story}");
                if t.moved {
                    continue;
                }
                // Done before GitHub ever took it, it has none
                if !(its.is_empty() && !here.3) {
                    assert_eq!(its, std::slice::from_ref(&here), "{story}");
                }
                assert!(t.title.allows(&here.0), "{here:?}: {story}");
                assert!(t.notes.allows(&here.1), "{here:?}: {story}");
            }
        }
    }

    fn states(issues: &Mutex<Vec<serde_json::Value>>) -> Vec<serde_json::Value> {
        let issues = issues.lock().unwrap();
        issues.iter().map(|i| i["state"].clone()).collect()
    }

    /// He deletes a task, or moves it away, and soon types it again, or moves
    /// it back: the issue that was closed for the first is not the second's.
    #[tokio::test]
    async fn an_issue_asst_closed_is_not_taken_for_a_lost_one() {
        let to = |list: &str| asst_core::api::Change {
            list: Some(list.into()),
            ..Default::default()
        };
        for lost in [Lost::Request, Lost::Answer] {
            for moved in [false, true] {
                let case = format!("{lost:?}, moved {moved}");
                let mut rig = Rig::new(&["jaehho/demo"]).await;
                rig.publish(9, "jaehho/demo", false);
                let issues = lose_issue_after(&rig, 1, lost);
                let mut uid = rig.typed("jaehho/demo", "Call Ann", &[]);
                assert_eq!(rig.go().await, Round::Done, "{case}");
                match moved {
                    true => {
                        rig.daemon.edit(&uid, &to(INBOX)).unwrap();
                    }
                    false => rig.daemon.delete(&uid).unwrap(),
                }
                rig.now += chrono::Duration::seconds(20);
                assert_eq!(rig.go().await, Round::Done, "{case}");
                assert_eq!(states(&issues), ["closed"], "{case}");

                match moved {
                    true => {
                        rig.daemon.edit(&uid, &to("/cal/demo/")).unwrap();
                    }
                    false => uid = rig.typed("jaehho/demo", "Call Ann", &[]),
                }
                rig.now += chrono::Duration::seconds(20);
                assert_eq!(rig.go().await, Round::Offline, "{case}");
                // The next listing is from before the issue that was opened
                let late = (lost == Lost::Answer).then(|| issues.lock().unwrap().pop().unwrap());
                rig.now += chrono::Duration::seconds(5);
                assert_eq!(rig.go().await, Round::Done, "{case}");
                issues.lock().unwrap().extend(late);
                for _ in 0..2 {
                    rig.now += chrono::Duration::minutes(2);
                    assert_eq!(rig.go().await, Round::Done, "{case}");
                }
                assert!(rig.daemon.get(&uid).unwrap().task.is_open(), "{case}");
                assert_eq!(states(&issues), ["closed", "open"], "{case}");
            }
        }
    }

    /// Two tasks say the same, and the pass that opens an issue for the first
    /// loses the request for the second: its listing had neither.
    #[tokio::test]
    async fn an_issue_opened_in_the_same_pass_is_not_taken_for_a_lost_one() {
        let mut rig = Rig::new(&["jaehho/demo"]).await;
        rig.publish(9, "jaehho/demo", false);
        let issues = lose_issue_after(&rig, 1, Lost::Request);
        let two = [(); 2].map(|()| rig.typed("jaehho/demo", "Call Ann", &[]));
        assert_eq!(rig.go().await, Round::Offline);
        let first = rig.daemon.store().gh_pairs("jaehho/demo").unwrap()[0]
            .uid
            .clone();
        let second = two.iter().find(|uid| **uid != first).unwrap();

        rig.daemon.delete(&first).unwrap();
        for _ in 0..2 {
            rig.now += chrono::Duration::seconds(10);
            assert_eq!(rig.go().await, Round::Done);
        }
        assert_eq!(states(&issues), ["closed"]);
        for _ in 0..2 {
            rig.now += chrono::Duration::minutes(2);
            assert_eq!(rig.go().await, Round::Done);
        }
        assert!(rig.daemon.get(second).unwrap().task.is_open());
        assert_eq!(states(&issues), ["closed", "open"]);
    }

    #[tokio::test]
    async fn only_new_issues_wait_while_github_fails_to_say_whose_the_token_is() {
        let limited = || Reply::status(403).header("retry-after", "30");
        for (what, answer) in [
            ("429", Reply::status(429)),
            ("a limit", limited()),
            ("500", Reply::status(500)),
            ("no JSON", Reply::json(200, "<html>")),
            ("cut", Reply::cut()),
        ] {
            let mut rig = Rig::new(&["jaehho/demo", "jaehho/z"]).await;
            rig.publish(9, "jaehho/demo", false);
            rig.publish(10, "jaehho/z", false);
            let issues = lose_first_issue(&rig, Lost::Answer);
            let titles = || {
                let issues = issues.lock().unwrap();
                let titles = issues.iter().map(|i| i["title"].clone());
                titles.collect::<Vec<_>>()
            };
            let uid = rig.typed("jaehho/demo", "One", &[]);
            assert_eq!(rig.go().await, Round::Offline, "{what}");

            rig.daemon.edit(&uid, &say("title", "Two")).unwrap();
            rig.typed("jaehho/demo", "Other", &[]);
            rig.fake.reply("GET", "/user", answer);
            for round in 1..=2 {
                rig.now += chrono::Duration::minutes(2);
                assert_eq!(rig.go().await, Round::Done, "{what}");
                assert_eq!(rig.issues_asked("jaehho/z"), round, "{what}");
            }
            assert_eq!(titles(), ["One", "Other"], "{what}");
            let tasks = |rig: &Rig| rig.daemon.store().list_tasks("/cal/demo/").unwrap().len();
            assert_eq!(tasks(&rig), 2, "{what}");
            let error = rig.link("jaehho/demo").error.unwrap();
            assert!(error.contains("whose the token is"), "{what}: {error}");

            rig.fake
                .reply("GET", "/user", Reply::json(200, r#"{"login":"me"}"#));
            rig.now += chrono::Duration::minutes(2);
            assert_eq!(rig.go().await, Round::Done, "{what}");
            assert_eq!(titles(), ["Two", "Other"], "{what}");
            assert_eq!(tasks(&rig), 2, "{what}");
            assert_eq!(rig.link("jaehho/demo").error, None, "{what}");
        }
    }

    #[tokio::test]
    async fn the_second_round_asks_by_id_with_the_etag_and_writes_nothing() {
        let mut rig = Rig::new(&["jaehho/a", "jaehho/b", "jaehho/c"]).await;
        for (i, repo) in ["jaehho/a", "jaehho/b", "jaehho/c"].iter().enumerate() {
            rig.publish(10 + i as u64, repo, false);
        }
        rig.go().await;
        let before = rig.snap();
        let mark = rig.fake.seen().len();

        assert_eq!(rig.go().await, Round::Done);

        let asked: Vec<_> = rig
            .fake
            .seen()
            .into_iter()
            .skip(mark)
            .filter(|r| r.path().starts_with("/repositories/"))
            .collect();
        assert_eq!(asked.len(), 3, "one identity request a link");
        for (i, name) in ["jaehho/a", "jaehho/b", "jaehho/c"].iter().enumerate() {
            let id = 10 + i as u64;
            let req = asked
                .iter()
                .find(|r| r.path() == format!("/repositories/{id}"))
                .expect("asked by id");
            let tag = etag(id, name, false);
            assert_eq!(req.header("if-none-match"), Some(tag.as_str()));
        }
        assert_eq!(rig.snap(), before, "a 304 changes nothing");
        assert!(rig.log().is_empty());
        assert_eq!(rig.issues_asked("jaehho/a"), 2, "the pass still ran");
    }

    #[tokio::test]
    async fn a_witnessed_rename_moves_the_link_and_its_pairs_whatever_the_server_does() {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        let issues = rig.pair_up("jaehho/champalimaud", 7, "One");
        rig.go().await;
        let asked = rig.issues_asked("jaehho/champalimaud");
        let pairs = rig.daemon.store().gh_pairs("jaehho/champalimaud").unwrap();
        assert_eq!(pairs.len(), 1);
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", &issues);
        // Nextcloud cannot be reached: GitHub sync does not wait for it
        rig.lists.with(|s| s.fresh_fails = Some(Fail::Network));
        rig.woken().await;

        assert_eq!(rig.go().await, Round::Done);

        let row = rig.row("jaehho/lab");
        assert_eq!(rig.rows().len(), 1, "moved, not copied");
        assert_eq!(row.repo_id, Some(LAB), "the id is the repo's");
        assert_eq!(row.list, "/cal/champalimaud/");
        assert_eq!(row.follow_from.as_deref(), Some("jaehho/champalimaud"));
        assert_eq!(row.follow_at, Some(rig.now.timestamp()));
        assert_eq!(rig.daemon.store().gh_pairs("jaehho/lab").unwrap(), pairs);
        assert!(
            rig.daemon
                .store()
                .gh_pairs("jaehho/champalimaud")
                .unwrap()
                .is_empty()
        );
        let log = rig.log();
        assert_eq!(log.len(), 1);
        assert_eq!(
            (
                log[0].kind.as_str(),
                log[0].repo.as_str(),
                log[0].by.as_str()
            ),
            ("repo-renamed", "jaehho/lab", "auto")
        );
        assert_eq!(log[0].list.as_deref(), Some("/cal/champalimaud/"));
        assert_eq!(
            log[0].text,
            "jaehho/champalimaud is now jaehho/lab (GitHub id 1379104005); the link moved with it"
        );
        let data: serde_json::Value =
            serde_json::from_str(log[0].data.as_deref().unwrap()).unwrap();
        assert_eq!(data["witnessed"], true);
        assert_eq!(data["from"], "jaehho/champalimaud");
        // The pass ended with the move; the next round is woken for it
        assert_eq!(rig.issues_asked("jaehho/champalimaud"), asked);
        assert_eq!(rig.issues_asked("jaehho/lab"), 0);
        assert!(rig.woken().await);
        // The list keeps its name for now, and the link says so
        let list = |rig: &Rig| {
            let lists = rig.daemon.lists().unwrap();
            lists.into_iter().find(|l| l.href == "/cal/champalimaud/")
        };
        assert_eq!(list(&rig).unwrap().name, "champalimaud");
        assert_eq!(rig.lists.renames(), 0);
        let link = rig.link("jaehho/lab");
        assert_eq!(link.state, Some(asst_core::api::LinkState::Renamed));
        assert!(link.note.unwrap().contains("jaehho/champalimaud"));

        // Next round: the id, a 304, and the pass on the new name
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.issues_asked("jaehho/lab"), 1);
        assert_eq!(rig.log().len(), 1, "nothing more to say");
        assert_eq!(rig.daemon.store().gh_pairs("jaehho/lab").unwrap(), pairs);
        assert!(rig.row("jaehho/lab").follow_from.is_some(), "still waiting");
    }

    #[tokio::test]
    async fn a_rename_found_through_the_old_name_moves_the_link_and_learns_the_id() {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        let issues = rig.pair_up("jaehho/champalimaud", 7, "One");
        let pairs = rig.daemon.store().gh_pairs("jaehho/champalimaud").unwrap();
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", &issues);

        assert_eq!(rig.go().await, Round::Done);

        let row = rig.row("jaehho/lab");
        assert_eq!(rig.rows().len(), 1);
        assert_eq!(row.repo_id, Some(LAB), "learned as it moved");
        assert_eq!(
            (&row.follow_from, row.follow_at),
            (&None, None),
            "unwitnessed: no marker"
        );
        assert_eq!(rig.daemon.store().gh_pairs("jaehho/lab").unwrap(), pairs);
        let log = rig.log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].kind, "repo-renamed");
        let data: serde_json::Value =
            serde_json::from_str(log[0].data.as_deref().unwrap()).unwrap();
        assert_eq!(data["witnessed"], false);
        assert_eq!(
            log[0].text,
            "jaehho/champalimaud is now jaehho/lab (GitHub id 1379104005), found after the \
             fact; the link moved with it, and the list is left as it is (asst projects says \
             whether to rename it)"
        );
        assert_eq!(rig.issues_asked("jaehho/lab"), 0, "the pass ended there");
        assert_eq!(rig.link("jaehho/lab").state, None);

        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.issues_asked("jaehho/lab"), 1);
        assert_eq!(rig.log().len(), 1);
        assert_eq!(rig.row("jaehho/lab").archived, Some(0));
        assert!(
            rig.lists.calls().is_empty(),
            "a rename found late is reported, and the server is not asked"
        );
    }

    #[tokio::test]
    async fn a_repo_made_again_under_the_name_is_not_read() {
        let mut rig = Rig::new(&["jaehho/x"]).await;
        rig.publish(111, "jaehho/x", false);
        rig.go().await;
        rig.pair_up("jaehho/x", 3, "Three");
        let before = rig.snap();
        let asked = rig.issues_asked("jaehho/x");
        // Deleted, then made again: the id is gone, the name has a stranger
        rig.fake.reply(
            "GET",
            "/repositories/111",
            Reply::json(404, r#"{"message":"Not Found"}"#),
        );
        rig.publish(222, "jaehho/x", false);
        rig.fake.reply(
            "GET",
            "/repositories/111",
            Reply::json(404, r#"{"message":"Not Found"}"#),
        );
        rig.fake.reply(
            "GET",
            "/repos/jaehho/x/issues",
            Reply::json(
                200,
                r#"[{"number":1,"title":"Theirs","state":"open","body":null,"labels":[]}]"#,
            ),
        );

        assert_eq!(rig.go().await, Round::Done);

        assert_eq!(
            rig.issues_asked("jaehho/x"),
            asked,
            "their issues are not read"
        );
        let after = rig.snap();
        assert_eq!(after.links, before.links, "links and ids as they were");
        assert_eq!(after.pairs, before.pairs);
        assert_eq!(after.tasks, before.tasks, "no task completed or made");
        assert_eq!(after.log.len(), 1, "one row, for the finding");
        assert_eq!(after.log[0].kind, "repo-replaced");
        assert_eq!(after.log[0].by, "auto");
        let link = rig.link("jaehho/x");
        assert_eq!(link.state, Some(asst_core::api::LinkState::Replaced));
        assert_eq!(
            link.note.as_deref(),
            Some(
                "jaehho/x is a different repository now (GitHub id 222, not 111), so its \
                 issues are not read. To follow the new one, unlink jaehho/x and link it \
                 again; the list's open tasks then become issues there"
            )
        );
        assert_eq!(after.log[0].text, link.note.clone().unwrap());
        assert_eq!(link.since, Some(rig.now));
        assert_eq!(link.repo_id, Some(111));

        // Within the hour the name is not asked for again; nothing new
        rig.later(10);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.fake.count("/repos/jaehho/x"), 2, "the name, once");
        assert_eq!(rig.snap(), after);
        // After it, it is, and the same finding is not logged again
        rig.later(60);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.fake.count("/repos/jaehho/x"), 3);
        assert_eq!(rig.log().len(), 1);
        assert_eq!(rig.issues_asked("jaehho/x"), asked);
        let link = rig.link("jaehho/x");
        assert_eq!(link.state, Some(asst_core::api::LinkState::Replaced));
        assert_eq!(link.since.map(|s| s.timestamp()), Some(after.log[0].at));
    }

    #[tokio::test]
    async fn an_id_that_comes_back_confirms_the_link_again() {
        let mut rig = Rig::new(&["jaehho/x"]).await;
        rig.publish(111, "jaehho/x", false);
        rig.go().await;
        rig.fake
            .reply("GET", "/repositories/111", Reply::status(404));
        rig.publish(222, "jaehho/x", false);
        rig.fake
            .reply("GET", "/repositories/111", Reply::status(404));
        rig.go().await;
        assert!(rig.link("jaehho/x").state.is_some());
        // GitHub answers for the id again: the hold is lifted with the pass
        rig.publish(111, "jaehho/x", false);
        rig.later(1);
        assert_eq!(rig.go().await, Round::Done);
        let link = rig.link("jaehho/x");
        assert_eq!((link.state, link.error), (None, None));
        assert!(link.synced.is_some());
    }

    #[tokio::test]
    async fn a_repo_github_cannot_find_is_reported_not_deleted_or_logged() {
        let mut rig = Rig::new(&["jaehho/x"]).await;
        rig.publish(111, "jaehho/x", false);
        rig.go().await;
        rig.pair_up("jaehho/x", 3, "Three");
        let before = rig.snap();
        let asked = rig.issues_asked("jaehho/x");
        rig.fake
            .reply("GET", "/repositories/111", Reply::status(404));
        rig.fake.reply("GET", "/repos/jaehho/x", Reply::status(404));

        assert_eq!(rig.go().await, Round::Done);

        assert_eq!(rig.snap(), before, "404 is not evidence of anything");
        assert_eq!(rig.issues_asked("jaehho/x"), asked);
        let link = rig.link("jaehho/x");
        assert_eq!(link.state, Some(asst_core::api::LinkState::Unreachable));
        assert_eq!(
            link.note.as_deref(),
            Some("GitHub cannot find it: deleted, or the token cannot see it")
        );
        // The id answers again (the token was the trouble): back to normal
        rig.publish(111, "jaehho/x", false);
        rig.later(1);
        rig.go().await;
        assert_eq!(rig.link("jaehho/x").state, None);
    }

    #[tokio::test]
    async fn a_repo_github_cannot_find_for_two_weeks_says_how_to_unlink_it() {
        // Two weeks on the rig's clock, whatever the real date (#31)
        let mut rig = Rig::new(&["jaehho/x"]).await;
        rig.publish(111, "jaehho/x", false);
        rig.go().await;
        rig.fake
            .reply("GET", "/repositories/111", Reply::status(404));
        rig.fake.reply("GET", "/repos/jaehho/x", Reply::status(404));
        rig.go().await;
        let lost = rig.now;
        let note = "GitHub cannot find it: deleted, or the token cannot see it";

        rig.later(13 * 24 * 60);
        assert_eq!(rig.go().await, Round::Done);
        let link = rig.link("jaehho/x");
        assert_eq!(link.state, Some(asst_core::api::LinkState::Unreachable));
        assert_eq!((link.note.as_deref(), link.since), (Some(note), Some(lost)));

        rig.later(24 * 60);
        assert_eq!(rig.go().await, Round::Done);
        let link = rig.link("jaehho/x");
        assert_eq!(link.since, Some(lost), "the same hold");
        assert_eq!(
            link.note.unwrap(),
            format!("{note}; asst unlink jaehho/x if it is gone for good")
        );
    }

    #[tokio::test]
    async fn an_answer_that_settles_nothing_changes_nothing() {
        let cases: Vec<(&str, Reply, bool)> = vec![
            (
                "403 with retry-after",
                Reply::json(403, r#"{"message":"rate limit"}"#).header("retry-after", "60"),
                true,
            ),
            ("403", Reply::json(403, r#"{"message":"no"}"#), true),
            ("429", Reply::json(429, r#"{"message":"slow"}"#), true),
            ("500", Reply::status(500), true),
            (
                "not a record",
                Reply::json(200, r#"{"hello":"world"}"#),
                true,
            ),
            ("a timeout", Reply::hang(), false),
        ];
        for (label, reply, answered) in cases {
            let mut rig = Rig::new(&["jaehho/x"]).await;
            rig.publish(5, "jaehho/x", false);
            rig.go().await;
            rig.pair_up("jaehho/x", 3, "Three");
            let before = rig.snap();
            let asked = rig.issues_asked("jaehho/x");
            rig.fake.reply("GET", "/repositories/5", reply);

            let ended = rig.go().await;

            let expected = if answered {
                Round::Done
            } else {
                Round::Offline
            };
            assert_eq!(ended, expected, "{label}");
            assert_eq!(rig.snap(), before, "{label}: links, pairs, tasks and log");
            assert_eq!(rig.issues_asked("jaehho/x"), asked, "{label}");
            let link = rig.link("jaehho/x");
            assert_eq!(link.state, None, "{label}: no finding");
            assert_eq!(link.error.is_some(), answered, "{label}");
            assert_eq!(link.repo_id, Some(5), "{label}");
        }

        // A refused connection is the same: offline, nothing written
        let mut rig = Rig::new(&["jaehho/x"]).await;
        rig.publish(5, "jaehho/x", false);
        rig.go().await;
        let before = rig.snap();
        rig.gh = GitHub::with_base("tok", &FakeGitHub::refused_base().await).unwrap();
        assert_eq!(rig.go().await, Round::Offline);
        assert_eq!(rig.snap(), before);
        assert_eq!(rig.link("jaehho/x").state, None);
    }

    /// The two statuses the spec names among the answers that settle
    /// nothing and the table above leaves out. 401: the token is the
    /// trouble, so the round ends and asks for it again, and nothing is
    /// read or written. 410: GitHub's other word for gone, no more
    /// evidence of a deletion than a 404.
    #[tokio::test]
    async fn a_rejected_token_and_a_410_settle_nothing_either() {
        let mut rig = Rig::new(&["jaehho/x", "jaehho/y"]).await;
        rig.publish(5, "jaehho/x", false);
        rig.publish(6, "jaehho/y", false);
        rig.go().await;
        rig.pair_up("jaehho/x", 3, "Three");
        let before = rig.snap();
        let (x, y) = (rig.issues_asked("jaehho/x"), rig.issues_asked("jaehho/y"));

        rig.fake.reply(
            "GET",
            "/repositories/5",
            Reply::json(401, r#"{"message":"Bad credentials"}"#),
        );
        assert_eq!(rig.go().await, Round::Rejected);
        assert_eq!(rig.snap(), before, "links, pairs, tasks and log");
        assert_eq!(rig.issues_asked("jaehho/x"), x);
        assert_eq!(rig.issues_asked("jaehho/y"), y, "the round ended at x");
        let link = rig.link("jaehho/x");
        assert_eq!(link.state, None, "no finding");
        assert_eq!(link.error.as_deref(), Some("GitHub rejected the token"));

        // Gone for the id and for the name: reported, never taken for a
        // deletion, and nothing is logged
        rig.later(1);
        rig.fake.reply("GET", "/repositories/5", Reply::status(410));
        rig.fake.reply("GET", "/repos/jaehho/x", Reply::status(410));
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.snap(), before);
        assert_eq!(rig.issues_asked("jaehho/x"), x);
        assert_eq!(
            rig.link("jaehho/x").state,
            Some(asst_core::api::LinkState::Unreachable)
        );
        assert_eq!(rig.issues_asked("jaehho/y"), y + 1, "the other goes on");
    }

    #[tokio::test]
    async fn a_refusal_that_says_when_to_come_back_is_waited_out() {
        let mut rig = Rig::new(&["jaehho/a", "jaehho/b"]).await;
        rig.publish(1, "jaehho/a", false);
        rig.publish(2, "jaehho/b", false);
        rig.go().await;
        rig.fake.reply(
            "GET",
            "/repositories/1",
            Reply::json(403, "{}").header("retry-after", "120"),
        );
        let (a, b) = (rig.issues_asked("jaehho/a"), rig.issues_asked("jaehho/b"));

        rig.go().await;
        assert_eq!(rig.fake.count("/repositories/1"), 1);
        assert_eq!(rig.issues_asked("jaehho/a"), a);
        assert_eq!(
            rig.issues_asked("jaehho/b"),
            b + 1,
            "the other link goes on"
        );

        // Not before it said; then again
        rig.now += chrono::Duration::seconds(60);
        rig.go().await;
        assert_eq!(rig.fake.count("/repositories/1"), 1, "still waiting");
        rig.now += chrono::Duration::seconds(61);
        rig.go().await;
        assert_eq!(rig.fake.count("/repositories/1"), 2);

        // A refusal that names no time waits a quarter of an hour
        rig.fake.reply("GET", "/repositories/1", Reply::status(429));
        rig.later(3);
        rig.go().await;
        let asked = rig.fake.count("/repositories/1");
        rig.later(14);
        rig.go().await;
        assert_eq!(rig.fake.count("/repositories/1"), asked);
        rig.later(2);
        rig.go().await;
        assert_eq!(rig.fake.count("/repositories/1"), asked + 1);
        assert!(
            rig.link("jaehho/a")
                .error
                .unwrap()
                .contains("trying again at")
        );
    }

    #[tokio::test]
    async fn a_lost_connection_ends_the_round_and_a_trouble_with_one_link_does_not() {
        let mut rig = Rig::new(&["jaehho/a", "jaehho/b"]).await;
        rig.publish(1, "jaehho/a", false);
        rig.publish(2, "jaehho/b", false);
        rig.go().await;
        let b = rig.issues_asked("jaehho/b");

        rig.fake.reply("GET", "/repositories/1", Reply::status(500));
        rig.go().await;
        assert_eq!(rig.issues_asked("jaehho/b"), b + 1);

        rig.fake.reply("GET", "/repositories/1", Reply::hang());
        assert_eq!(rig.go().await, Round::Offline);
        assert_eq!(rig.issues_asked("jaehho/b"), b + 1, "the round ended at a");
    }

    #[tokio::test]
    async fn an_archive_is_logged_once_and_a_restart_does_not_log_it_again() {
        let mut rig = Rig::new(&["jaehho/mail-digest"]).await;
        let repo = "jaehho/mail-digest";
        rig.publish(9, repo, false);
        rig.go().await;
        assert_eq!(rig.row(repo).archived, Some(0));

        rig.publish(9, repo, true);
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        let log = rig.log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].kind, "repo-archived");
        assert_eq!(log[0].repo, repo);
        assert_eq!(log[0].by, "auto");
        assert_eq!(rig.row(repo).archived, Some(rig.now.timestamp()));
        assert_eq!(rig.issues_asked(repo), 2, "an archived repo still syncs");
        let link = rig.link(repo);
        assert_eq!(link.state, Some(asst_core::api::LinkState::Archived));
        assert_eq!(link.since, Some(rig.now));
        assert_eq!(
            link.note.as_deref(),
            Some("archived on GitHub, first seen 2026-10-18; no open tasks here")
        );

        // Seen again, with the tag and without it (a restart): nothing new
        rig.later(5);
        rig.go().await;
        rig.restart();
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.log().len(), 1);
        assert_eq!(rig.row(repo).archived, Some(rig.now.timestamp() - 600));

        // Live again: logged once, and the baseline is live
        rig.publish(9, repo, false);
        rig.go().await;
        rig.go().await;
        let log = rig.log();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].kind, "repo-unarchived");
        assert_eq!(rig.row(repo).archived, Some(0));
        assert_eq!(rig.link(repo).state, None);

        // Archived again after that is an event again
        rig.publish(9, repo, true);
        rig.go().await;
        assert_eq!(rig.log().len(), 3);
        assert_eq!(rig.log()[0].kind, "repo-archived");
    }

    #[tokio::test]
    async fn a_repo_met_archived_is_the_state_of_things_not_an_event() {
        let repo = "jaehho/mail-digest";
        // The upgrade day: the id is learned, and the flag is the baseline
        let mut rig = Rig::new(&[repo]).await;
        rig.publish(9, repo, true);
        assert_eq!(rig.go().await, Round::Done);
        assert!(rig.log().is_empty());
        assert_eq!(rig.row(repo).repo_id, Some(9));
        assert_eq!(rig.row(repo).archived, Some(rig.now.timestamp()));
        assert_eq!(rig.issues_asked(repo), 1);
        assert_eq!(
            rig.link(repo).state,
            Some(asst_core::api::LinkState::Archived)
        );
        rig.restart();
        rig.go().await;
        assert!(rig.log().is_empty());

        // A restored database: an id, and no baseline
        let mut rig = Rig::new(&[repo]).await;
        rig.daemon.store().gh_learn_id(repo, 9).unwrap();
        rig.publish(9, repo, true);
        assert_eq!(rig.go().await, Round::Done);
        assert!(rig.log().is_empty());
        assert_eq!(rig.row(repo).archived, Some(rig.now.timestamp()));
    }

    #[tokio::test]
    async fn two_links_to_one_repo_are_a_conflict_and_change_nothing() {
        // The same repo linked under two spellings of its name: the second
        // finds the first's id
        let mut rig = Rig::new(&["jaehho/lab"]).await;
        rig.publish(5, "jaehho/lab", false);
        rig.go().await;
        let other = {
            let mut store = rig.daemon.store();
            let lists = store.lists().unwrap();
            let lab = lists.iter().find(|l| l.name == "lab").unwrap();
            store
                .apply_lists(&[
                    RemoteList {
                        href: lab.href.clone(),
                        name: lab.name.clone(),
                        color: None,
                        order: None,
                        sync_token: Some("t1".into()),
                        ctag: None,
                        writable: true,
                    },
                    RemoteList {
                        href: "/cal/twice/".into(),
                        name: "twice".into(),
                        color: None,
                        order: None,
                        sync_token: Some("t1".into()),
                        ctag: None,
                        writable: true,
                    },
                ])
                .unwrap();
            store.gh_link("jaehho/LAB", "/cal/twice/").unwrap();
            "jaehho/LAB"
        };
        rig.fake.etagged(
            "/repos/jaehho/LAB",
            "\"x\"",
            &record(5, "jaehho/LAB", false),
        );
        rig.fake
            .reply("GET", "/repos/jaehho/LAB/issues", Reply::json(200, "[]"));
        let before = rig.snap();

        assert_eq!(rig.go().await, Round::Done);

        let after = rig.snap();
        assert_eq!(after.links, before.links, "no id learned, nothing moved");
        assert_eq!(after.pairs, before.pairs);
        assert_eq!(after.log.len(), 1);
        assert_eq!(after.log[0].kind, "rename-conflict");
        assert_eq!(after.log[0].repo, other);
        assert_eq!(rig.issues_asked(other), 0);
        let link = rig.link(other);
        assert_eq!(link.state, Some(asst_core::api::LinkState::Conflict));
        assert_eq!(
            link.note.as_deref(),
            Some(
                "jaehho/LAB is the same GitHub repository (id 5) as jaehho/lab, which is \
                 linked too. Nothing was changed, and this link's issues are not read until \
                 one of the two links is removed (asst unlink OWNER/REPO)."
            )
        );
        assert_eq!(after.log[0].text, link.note.clone().unwrap());
        assert_eq!(link.repo_id, None);
        // Told once, however many rounds
        rig.go().await;
        rig.go().await;
        assert_eq!(rig.log().len(), 1);
        assert_eq!(rig.link("jaehho/lab").state, None);
    }

    #[tokio::test]
    async fn a_rename_onto_a_linked_repo_is_a_conflict_and_changes_nothing() {
        // The footgun: the heal found `lab`, and `asst link` had already
        // made a link of that name
        let mut rig = Rig::new(&["jaehho/champalimaud", "jaehho/lab"]).await;
        rig.publish(LAB, "jaehho/lab", false);
        rig.go().await;
        let lab_issues = rig.pair_up("jaehho/lab", 7, "One");
        let issues = rig.pair_up("jaehho/champalimaud", 8, "Two");
        let before = rig.snap();
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", &issues);
        // lab's own issues, not the ones of the repo that moved onto it
        rig.fake.reply(
            "GET",
            "/repos/jaehho/lab/issues",
            Reply::json(200, &lab_issues),
        );
        let lab = rig.issues_asked("jaehho/lab");

        assert_eq!(rig.go().await, Round::Done);

        let after = rig.snap();
        assert_eq!(after.links, before.links);
        assert_eq!(after.pairs, before.pairs, "no pair dropped or moved");
        assert_eq!(after.tasks, before.tasks);
        assert_eq!(after.log.len(), 1);
        assert_eq!(after.log[0].kind, "rename-conflict");
        assert_eq!(after.log[0].repo, "jaehho/champalimaud");
        assert_eq!(
            rig.link("jaehho/champalimaud").state,
            Some(asst_core::api::LinkState::Conflict)
        );
        assert_eq!(
            after.log[0].text,
            "jaehho/champalimaud is now jaehho/lab, but jaehho/lab is already linked to \
             \"lab\". Nothing was changed, and this link's issues are not read until one of \
             the two links is removed (asst unlink OWNER/REPO)."
        );
        assert_eq!(
            rig.issues_asked("jaehho/champalimaud"),
            0,
            "the moved repo's issues are not read onto lab's tasks"
        );
        assert_eq!(
            rig.issues_asked("jaehho/lab"),
            lab + 1,
            "only its own issues"
        );
        rig.go().await;
        assert_eq!(rig.log().len(), 1);
    }

    #[tokio::test]
    async fn a_witnessed_rename_onto_a_linked_name_is_a_conflict_too() {
        let mut rig = Rig::new(&["jaehho/old", "jaehho/new"]).await;
        rig.publish(5, "jaehho/old", false);
        rig.publish(9, "jaehho/new", false);
        rig.go().await;
        let before = rig.snap();
        // The repo with id 5 is called `new` now, and `new` is linked
        rig.publish(5, "jaehho/new", false);

        assert_eq!(rig.go().await, Round::Done);

        let after = rig.snap();
        assert_eq!(after.links, before.links);
        assert_eq!(after.log.len(), 1);
        assert_eq!(after.log[0].kind, "rename-conflict");
        assert_eq!(
            rig.link("jaehho/old").state,
            Some(asst_core::api::LinkState::Conflict)
        );
        assert_eq!(
            rig.link("jaehho/old").note.as_deref(),
            Some(
                "jaehho/old is now jaehho/new, but jaehho/new is already linked to \"new\". \
                 Nothing was changed, and this link's issues are not read until one of the \
                 two links is removed (asst unlink OWNER/REPO)."
            )
        );
        assert_eq!(rig.link("jaehho/new").state, None, "the other link is fine");
    }

    #[tokio::test]
    async fn an_issue_listing_that_redirects_makes_the_next_round_look_again() {
        let mut rig = Rig::new(&["jaehho/x"]).await;
        rig.publish(5, "jaehho/x", false);
        rig.go().await;
        rig.fake.reply(
            "GET",
            "/repos/jaehho/x/issues",
            Reply::status(301).header("location", "https://api.github.com/repositories/5/issues"),
        );
        rig.drain_wake().await;
        assert_eq!(rig.go().await, Round::Done);
        assert!(rig.link("jaehho/x").error.is_some(), "not a sync");
        assert!(!rig.woken().await, "no hot loop on a redirect that stays");
        let mark = rig.fake.seen().len();

        rig.fake
            .reply("GET", "/repos/jaehho/x/issues", Reply::json(200, "[]"));
        rig.go().await;
        let again = &rig.fake.seen()[mark..];
        let ask = again
            .iter()
            .find(|r| r.path() == "/repositories/5")
            .expect("asked by id");
        assert_eq!(ask.header("if-none-match"), None, "not answered by a tag");
        assert_eq!(rig.link("jaehho/x").error, None);
    }
    const CHAMPALIMAUD: &str = "/cal/champalimaud/";

    /// The repo champalimaud, known by its id, is lab on GitHub now and the
    /// link has moved, but the server cannot be reached: the list waits.
    async fn waiting_to_follow() -> Rig {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        rig.lists.with(|s| s.fresh_fails = Some(Fail::Network));
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        rig.go().await;
        assert!(rig.row("jaehho/lab").follow_from.is_some());
        rig
    }

    fn kinds(log: &[LogRow]) -> Vec<&str> {
        log.iter().map(|r| r.kind.as_str()).collect()
    }

    #[tokio::test]
    async fn a_renamed_repo_renames_its_exactly_named_list_once() {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        assert!(rig.lists.calls().is_empty(), "nothing to follow yet");
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        // What the log holds at the moment the server is asked to rename
        let daemon = rig.daemon.clone();
        rig.lists.with(|s| {
            s.watch = Some(Box::new(move || {
                let log = daemon.store().gh_log_recent(None, 10).unwrap();
                log.iter().any(|r| r.kind == "list-renaming")
            }));
        });

        // Pass 1: the link moves, and the list follows it, once
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(
            rig.lists.with(|s| s.watched.clone()),
            [true],
            "the intent was written before the server was asked"
        );
        let row = rig.row("jaehho/lab");
        assert_eq!((row.list.as_str(), row.repo_id), (CHAMPALIMAUD, Some(LAB)));
        assert_eq!((&row.follow_from, row.follow_at), (&None, None), "followed");
        assert_eq!(
            rig.lists.calls(),
            ["fresh", "rename /cal/champalimaud/ lab"],
            "the server is read, then written once"
        );
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "lab");
        let log = rig.log();
        assert_eq!(kinds(&log), ["list-renamed", "repo-renamed"]);
        let sentence = "renamed list \"champalimaud\" to \"lab\": jaehho/champalimaud is now \
                        jaehho/lab (GitHub id 1379104005). Undo: asst list rename lab champalimaud";
        assert_eq!(log[0].text, sentence);
        assert_eq!(
            (
                log[0].repo.as_str(),
                log[0].list.as_deref(),
                log[0].by.as_str()
            ),
            ("jaehho/lab", Some(CHAMPALIMAUD), "auto")
        );
        let data: serde_json::Value =
            serde_json::from_str(log[0].data.as_deref().unwrap()).unwrap();
        assert_eq!(data["href"], CHAMPALIMAUD, "the undo and the proposals key");
        assert_eq!(
            (&data["from"], &data["to"]),
            (&"champalimaud".into(), &"lab".into())
        );
        let told = rig.notices();
        assert_eq!(told.len(), 1, "told once");
        assert_eq!(
            told[0],
            (
                "List \"champalimaud\" renamed to \"lab\"".to_string(),
                "jaehho/champalimaud is now jaehho/lab on GitHub, so its list is renamed on \
                 the server too. Undo: asst list rename lab champalimaud"
                    .to_string()
            ),
            "the notification is shorter than the row"
        );
        assert_eq!(rig.link("jaehho/lab").state, None, "nothing left to follow");

        // Pass 2: nothing to do and nothing to say
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.lists.calls().len(), 2, "the server is not asked again");
        assert_eq!(rig.log().len(), 2);
        assert!(rig.notices().is_empty());
        assert_eq!(rig.issues_asked("jaehho/lab"), 1, "and the issues go on");
    }

    #[tokio::test]
    async fn a_list_that_is_not_the_repos_to_rename_keeps_its_name() {
        struct Case {
            label: &'static str,
            config: Config,
            setup: fn(&Rig),
            slug: &'static str,
            why: &'static str,
        }
        let config = Config::default;
        let cases = [
            Case {
                label: "a name of its own",
                config: config(),
                setup: |rig| rig.lists.set_name(CHAMPALIMAUD, "Lab work"),
                slug: "custom",
                why: "the list is called \"Lab work\", not \"champalimaud\"",
            },
            Case {
                label: "the old name in another case",
                config: config(),
                setup: |rig| rig.lists.set_name(CHAMPALIMAUD, "Champalimaud"),
                slug: "custom",
                why: "the list is called \"Champalimaud\", not \"champalimaud\"",
            },
            Case {
                label: "already renamed by hand",
                config: config(),
                setup: |rig| rig.lists.set_name(CHAMPALIMAUD, "lab"),
                slug: "already-named",
                why: "the list is already named \"lab\"",
            },
            Case {
                label: "another list has the name, in any case",
                config: config(),
                setup: |rig| rig.lists.set_name("/cal/other/", "LAB"),
                slug: "clash",
                why: "another list is already named \"lab\"",
            },
            Case {
                label: "the inbox of the settings",
                config: Config {
                    inbox: Some("champalimaud".into()),
                    ..config()
                },
                setup: |_| {},
                slug: "inbox",
                why: "the list is the inbox",
            },
            Case {
                label: "the first list when there is no Inbox",
                config: config(),
                setup: |rig| rig.lists.remove(INBOX),
                slug: "inbox",
                why: "the list is the inbox",
            },
            Case {
                label: "a list shared read-only",
                config: config(),
                setup: |rig| rig.lists.set_writable(CHAMPALIMAUD, false),
                slug: "read-only",
                why: "the list is read-only",
            },
            Case {
                label: "follow_rename off",
                config: Config {
                    follow_rename: FollowRename::Off,
                    ..config()
                },
                setup: |_| {},
                slug: "off",
                why: "follow_rename is off",
            },
        ];
        for case in cases {
            let label = case.label;
            let mut rig = Rig::configured(&["jaehho/champalimaud"], case.config).await;
            rig.publish(LAB, "jaehho/champalimaud", false);
            rig.go().await;
            (case.setup)(&rig);
            let name = rig.lists.name(CHAMPALIMAUD);
            rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");

            assert_eq!(rig.go().await, Round::Done, "{label}");

            // The link follows the repo, whatever the list does
            let row = rig.row("jaehho/lab");
            assert_eq!((row.list.as_str(), row.repo_id), (CHAMPALIMAUD, Some(LAB)));
            assert_eq!((&row.follow_from, row.follow_at), (&None, None), "{label}");
            // The list is left alone, and the log says why
            assert_eq!(rig.lists.renames(), 0, "{label}");
            assert_eq!(rig.lists.name(CHAMPALIMAUD), name, "{label}");
            let log = rig.log();
            assert_eq!(kinds(&log), ["list-kept", "repo-renamed"], "{label}");
            assert_eq!(
                log[0].text,
                format!(
                    "jaehho/champalimaud is now jaehho/lab; its list was not renamed: {}",
                    case.why
                )
            );
            assert_eq!(
                (log[0].repo.as_str(), log[0].by.as_str()),
                ("jaehho/lab", "auto")
            );
            assert_eq!(log[0].list.as_deref(), Some(CHAMPALIMAUD), "{label}");
            let data: serde_json::Value =
                serde_json::from_str(log[0].data.as_deref().unwrap()).unwrap();
            assert_eq!(data["reason"], case.slug, "{label}");
            assert!(rig.notices().is_empty(), "{label}: nothing was done");
            assert_eq!(rig.link("jaehho/lab").state, None, "{label}");
            if case.slug == "off" {
                assert!(rig.lists.calls().is_empty(), "off asks the server nothing");
            }

            // And it is not asked again
            let calls = rig.lists.calls().len();
            rig.later(5);
            rig.go().await;
            assert_eq!(rig.log().len(), 2, "{label}");
            assert_eq!(rig.lists.calls().len(), calls, "{label}");
        }
    }

    #[tokio::test]
    async fn a_server_out_of_reach_waits_and_does_not_end_the_github_round() {
        // E7: the lost connection of the list side is the very error that
        // ends a round when GitHub's side has it
        let mut rig = Rig::new(&["jaehho/champalimaud", "jaehho/zeta"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.publish(2, "jaehho/zeta", false);
        rig.go().await;
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        rig.lists.with(|s| s.fresh_fails = Some(Fail::Network));
        let zeta = rig.issues_asked("jaehho/zeta");

        // Cannot even read the lists: the marker stays, the later link syncs
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.issues_asked("jaehho/zeta"), zeta + 1, "zeta was synced");
        assert!(rig.link("jaehho/zeta").synced.is_some());
        assert!(
            rig.row("jaehho/lab").follow_from.is_some(),
            "the marker stays"
        );
        assert_eq!(kinds(&rig.log()), ["repo-renamed"]);
        assert_eq!(rig.lists.renames(), 0);
        assert!(rig.notices().is_empty());
        let note = rig.link("jaehho/lab").note.unwrap();
        assert!(note.contains("the list is still called \"champalimaud\""));

        // Read, and then the write fails: the intent is in the log
        rig.lists.with(|s| {
            s.fresh_fails = None;
            s.rename_fails = Some(Fail::Network);
        });
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.issues_asked("jaehho/zeta"), zeta + 2);
        assert!(rig.row("jaehho/lab").follow_from.is_some());
        let log = rig.log();
        assert_eq!(kinds(&log), ["list-renaming", "repo-renamed"]);
        assert!(
            log[0]
                .text
                .starts_with("renaming list \"champalimaud\" to \"lab\":")
        );
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "champalimaud");
        assert!(rig.notices().is_empty());

        // Again, it is not written twice: the next pass is the same intent
        rig.later(5);
        rig.go().await;
        assert_eq!(kinds(&rig.log()), ["list-renaming", "repo-renamed"]);

        // Back online: the next pass renames, and the intent becomes the deed
        rig.lists.with(|s| s.rename_fails = None);
        rig.later(5);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "lab");
        let log = rig.log();
        assert_eq!(kinds(&log), ["list-renamed", "repo-renamed"]);
        assert!(
            log[0]
                .text
                .starts_with("renamed list \"champalimaud\" to \"lab\":")
        );
        assert!(
            !log[0].text.contains("interruption"),
            "it was not found done"
        );
        assert_eq!(rig.row("jaehho/lab").follow_from, None);
        assert_eq!(rig.notices().len(), 1, "told once, when it was done");
        assert_eq!(rig.link("jaehho/lab").state, None);
    }

    #[tokio::test]
    async fn a_rename_not_followed_in_thirty_days_is_dropped_without_asking_the_server() {
        // A minute short of the thirty days, with the server back: it follows
        let mut rig = waiting_to_follow().await;
        rig.lists.with(|s| s.fresh_fails = None);
        rig.later(30 * 24 * 60 - 1);
        rig.go().await;
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "lab");
        assert_eq!(kinds(&rig.log()), ["list-renamed", "repo-renamed"]);

        // A minute past them: dropped, and the server is never asked
        let mut rig = waiting_to_follow().await;
        rig.lists.with(|s| s.fresh_fails = None);
        let asked = rig.lists.calls().len();
        rig.later(30 * 24 * 60 + 1);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.lists.calls().len(), asked, "no word from the server");
        assert_eq!(rig.row("jaehho/lab").follow_from, None);
        let log = rig.log();
        assert_eq!(kinds(&log), ["list-kept", "repo-renamed"]);
        assert_eq!(
            log[0].text,
            "jaehho/champalimaud is now jaehho/lab; its list was not renamed: asstd could \
             not do it for 30 days and gave up"
        );
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "champalimaud");
        assert!(rig.notices().is_empty());
        assert_eq!(rig.link("jaehho/lab").state, None, "nothing left waiting");
    }

    #[tokio::test]
    async fn a_rename_that_was_begun_and_not_finished_is_told_as_it_turned_out() {
        // The write got through and its reply was lost: the same as a crash
        // between the write and the row that says so
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        rig.lists
            .with(|s| s.rename_reply_lost = Some(Fail::Network));
        rig.go().await;
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "lab", "done on the server");
        assert_eq!(kinds(&rig.log()), ["list-renaming", "repo-renamed"]);
        assert!(rig.row("jaehho/lab").follow_from.is_some());
        assert!(rig.notices().is_empty());

        // A restart, and the name is already the new one: finished, not redone
        rig.restart();
        rig.lists.with(|s| s.rename_reply_lost = None);
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.lists.renames(), 1, "not written again");
        let log = rig.log();
        assert_eq!(kinds(&log), ["list-renamed", "repo-renamed"]);
        assert_eq!(
            log[0].text,
            "renamed list \"champalimaud\" to \"lab\" (completed after an interruption): \
             jaehho/champalimaud is now jaehho/lab (GitHub id 1379104005). \
             Undo: asst list rename lab champalimaud"
        );
        assert_eq!(rig.row("jaehho/lab").follow_from, None);
        assert_eq!(rig.notices().len(), 1, "told, since it never was");

        // The other way: the write never got through, and someone else gave
        // the list a name meanwhile. That name is theirs.
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        rig.lists.with(|s| s.rename_fails = Some(Fail::Network));
        rig.go().await;
        assert_eq!(kinds(&rig.log()), ["list-renaming", "repo-renamed"]);
        rig.lists.with(|s| s.rename_fails = None);
        rig.lists.set_name(CHAMPALIMAUD, "Lab notes");
        rig.restart();
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.lists.renames(), 1, "not written over theirs");
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "Lab notes");
        let log = rig.log();
        assert_eq!(
            kinds(&log),
            ["list-kept", "repo-renamed"],
            "the intent is closed"
        );
        assert_eq!(
            log[0].text,
            "jaehho/champalimaud is now jaehho/lab; its list was not renamed: the list was \
             renamed to \"Lab notes\" meanwhile"
        );
        assert_eq!(rig.row("jaehho/lab").follow_from, None);
        assert!(rig.notices().is_empty());
    }

    #[tokio::test]
    async fn a_server_that_says_no_closes_the_intent_as_kept() {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        // Shared read-only with us in a way the cached list did not show
        rig.lists.with(|s| s.rename_fails = Some(Fail::Status(403)));

        assert_eq!(rig.go().await, Round::Done);

        let log = rig.log();
        assert_eq!(kinds(&log), ["list-kept", "repo-renamed"]);
        assert_eq!(
            log[0].text,
            "jaehho/champalimaud is now jaehho/lab; its list was not renamed: the server \
             refused it (the server answered 403)"
        );
        assert_eq!(rig.row("jaehho/lab").follow_from, None);
        assert_eq!(rig.lists.renames(), 1, "asked once");
        assert!(rig.notices().is_empty());
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.lists.renames(), 1, "and not again");

        // A server in trouble is not a refusal: it is waited out
        for status in [500, 503, 423] {
            let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
            rig.publish(LAB, "jaehho/champalimaud", false);
            rig.go().await;
            rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
            rig.lists
                .with(|s| s.rename_fails = Some(Fail::Status(status)));
            rig.go().await;
            assert_eq!(
                kinds(&rig.log()),
                ["list-renaming", "repo-renamed"],
                "{status}"
            );
            assert!(rig.row("jaehho/lab").follow_from.is_some(), "{status}");
        }
    }

    #[tokio::test]
    async fn three_lists_renamed_in_an_hour_is_enough() {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        // Three renames, 10, 20 and 30 minutes ago
        for minutes in [10, 20, 30] {
            let repo = format!("jaehho/other{minutes}");
            rig.daemon
                .store()
                .gh_log_add(&NewLog {
                    at: rig.now - chrono::Duration::minutes(minutes),
                    repo: &repo,
                    list: Some("/cal/else/"),
                    kind: "list-renamed",
                    text: "renamed list",
                    data: None,
                    by: "auto",
                })
                .unwrap();
        }
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");

        // The link moves, the list waits: nothing logged for the waiting
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.row("jaehho/lab").list, CHAMPALIMAUD);
        assert!(
            rig.row("jaehho/lab").follow_from.is_some(),
            "the marker waits"
        );
        assert_eq!(rig.lists.renames(), 0);
        let log = rig.log();
        assert_eq!(log.len(), 4, "the three, and the repo's rename");
        assert_eq!(log[0].kind, "repo-renamed");
        assert!(rig.notices().is_empty());
        rig.later(10);
        rig.go().await;
        assert_eq!(rig.lists.renames(), 0, "still three in the hour");
        assert_eq!(rig.log().len(), 4);

        // The oldest is out of the hour: two are left, and the list goes
        rig.later(21);
        assert_eq!(rig.go().await, Round::Done);
        assert_eq!(rig.lists.renames(), 1);
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "lab");
        assert_eq!(rig.log()[0].kind, "list-renamed");
        assert_eq!(rig.log().len(), 5);
        assert_eq!(rig.notices().len(), 1);
    }

    /// Needs `ASST_TEST_DB`, a copy of the live database made with
    /// `sqlite3 <db> ".backup <copy>"`. GitHub is a fake that agrees with
    /// what the copy holds (every repo exists under its name, its issues are
    /// its pairs, mail-digest is archived), so what a first round changes is
    /// what the upgrade changes.
    #[tokio::test]
    #[ignore = "needs ASST_TEST_DB, a copy of the live database"]
    async fn a_copy_of_the_live_database_learns_its_ids_and_nothing_else_changes() {
        let path = std::env::var("ASST_TEST_DB").expect("ASST_TEST_DB");
        let zone: Tz = "America/New_York".parse().unwrap();
        let store = Store::open(std::path::Path::new(&path), zone).unwrap();
        let mut rig = Rig::over(store, zone, Config::default()).await;
        let before = rig.snap();
        assert!(before.links.iter().all(|l| l.repo_id.is_none()));
        let pairs: usize = before.pairs.iter().map(|(_, p)| p.len()).sum();
        println!("{} links, {pairs} pairs", before.links.len());
        for (i, row) in before.links.iter().enumerate() {
            let archived = row.repo.ends_with("/mail-digest");
            rig.publish(7000 + i as u64, &row.repo, archived);
            let issues: Vec<_> = rig
                .daemon
                .store()
                .gh_pairs(&row.repo)
                .unwrap()
                .into_iter()
                .map(|p| {
                    let label = match p.priority {
                        1 => "P1",
                        5 => "P2",
                        9 => "P3",
                        _ => "",
                    };
                    serde_json::json!({
                        "number": p.number,
                        "title": p.title,
                        "state": if p.open { "open" } else { "closed" },
                        "body": p.body,
                        "labels": if label.is_empty() { vec![] } else { vec![serde_json::json!({ "name": label })] },
                    })
                })
                .collect();
            rig.fake.reply(
                "GET",
                &format!("/repos/{}/issues", row.repo),
                Reply::json(200, &serde_json::Value::Array(issues).to_string()),
            );
        }

        for pass in 1..=2 {
            assert_eq!(rig.go().await, Round::Done, "round {pass}");
            let after = rig.snap();
            assert_eq!(after.pairs, before.pairs, "round {pass}: pairs");
            assert_eq!(after.tasks, before.tasks, "round {pass}: tasks");
            assert!(after.log.is_empty(), "round {pass}: no log row");
            assert_eq!(after.links.len(), before.links.len());
            for (was, now) in before.links.iter().zip(&after.links) {
                assert_eq!((&was.repo, &was.list), (&now.repo, &now.list));
                assert!(now.repo_id.is_some(), "{}: id learned", now.repo);
                assert_eq!((&now.follow_from, now.follow_at), (&None, None));
                let archived = now.repo.ends_with("/mail-digest");
                assert_eq!(
                    now.archived.is_some_and(|t| t > 0),
                    archived,
                    "{}",
                    now.repo
                );
            }
            let ids: std::collections::HashSet<_> = after.links.iter().map(|l| l.repo_id).collect();
            assert_eq!(ids.len(), after.links.len(), "ids are distinct");
            let looked: Vec<_> = rig
                .daemon
                .links(rig.now)
                .unwrap()
                .into_iter()
                .filter(|l| l.state.is_some())
                .map(|l| {
                    (
                        l.repo,
                        l.state.unwrap().as_str(),
                        l.note.unwrap_or_default(),
                    )
                })
                .collect();
            println!("round {pass}: {looked:?}");
            assert!(
                looked
                    .iter()
                    .all(|(repo, state, _)| repo.ends_with("/mail-digest") && *state == "archived"),
                "only mail-digest needs a look: {looked:?}"
            );
        }
    }

    // -- a review for robustness: things that went wrong, now pinned -------

    #[tokio::test]
    async fn a_second_rename_before_the_list_followed_still_renames_the_list() {
        // The server is out of reach for the first rename, and GitHub
        // renames the repo again before it is back: the list is still the
        // one named for the repo as it was when the wait began.
        let mut rig = waiting_to_follow().await;
        rig.rename_on_github(LAB, "jaehho/lab", "jaehho/lab2", "[]");
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.rows().len(), 1);
        assert_eq!(rig.row("jaehho/lab2").list, CHAMPALIMAUD);

        rig.lists.with(|s| s.fresh_fails = None);
        rig.later(5);
        rig.go().await;

        assert_eq!(rig.lists.name(CHAMPALIMAUD), "lab2");
        let log = rig.log();
        assert_eq!(log[0].kind, "list-renamed", "{:?}", kinds(&log));
        assert_eq!(rig.row("jaehho/lab2").follow_from, None);
        assert_eq!(rig.notices().len(), 1);
    }

    #[tokio::test]
    async fn a_rename_and_back_before_the_list_followed_leaves_the_list_alone() {
        let mut rig = waiting_to_follow().await;
        rig.rename_on_github(LAB, "jaehho/lab", "jaehho/champalimaud", "[]");
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.row("jaehho/champalimaud").list, CHAMPALIMAUD);

        rig.lists.with(|s| s.fresh_fails = None);
        rig.later(5);
        rig.go().await;

        assert_eq!(rig.lists.renames(), 0);
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "champalimaud");
        assert_eq!(rig.row("jaehho/champalimaud").follow_from, None);
        assert!(rig.notices().is_empty());
    }

    #[tokio::test]
    async fn a_wait_too_long_to_count_does_not_end_the_github_task() {
        for (label, reply) in [
            (
                "retry-after",
                Reply::status(429).header("retry-after", "10000000000000"),
            ),
            (
                "the window's reset",
                Reply::status(403)
                    .header("x-ratelimit-remaining", "0")
                    .header("x-ratelimit-reset", "99999999999999"),
            ),
            (
                "retry-after at the end of the numbers",
                Reply::status(429).header("retry-after", "18446744073709551615"),
            ),
        ] {
            let mut rig = Rig::new(&["jaehho/x", "jaehho/y"]).await;
            rig.publish(5, "jaehho/x", false);
            rig.publish(6, "jaehho/y", false);
            rig.go().await;
            rig.fake.reply("GET", "/repositories/5", reply);

            // A panic here would end the task `run` is, silently
            assert_eq!(rig.go().await, Round::Done, "{label}");

            // And the wait is a wait, not forever
            rig.fake.etagged(
                "/repositories/5",
                &etag(5, "jaehho/x", false),
                &record(5, "jaehho/x", false),
            );
            let asked = rig.fake.count("/repositories/5");
            rig.later(24 * 60);
            rig.go().await;
            assert_eq!(rig.fake.count("/repositories/5"), asked + 1, "{label}");
        }
    }

    #[tokio::test]
    async fn a_304_that_nothing_asked_for_is_not_a_look() {
        let mut rig = Rig::new(&["jaehho/x"]).await;
        rig.publish(5, "jaehho/x", false);
        rig.go().await;
        // A new process has no record to be unchanged from
        rig.restart();
        rig.pair_up("jaehho/x", 3, "Three");
        let before = rig.snap();
        let asked = rig.issues_asked("jaehho/x");
        rig.fake.reply("GET", "/repositories/5", Reply::status(304));

        assert_eq!(rig.go().await, Round::Done);

        assert_eq!(rig.snap(), before);
        assert_eq!(rig.issues_asked("jaehho/x"), asked, "nothing was confirmed");
        assert!(rig.link("jaehho/x").error.is_some());
    }

    #[tokio::test]
    async fn the_old_name_made_again_after_a_rename_is_not_the_link() {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        let issues = rig.pair_up("jaehho/champalimaud", 7, "One");
        rig.go().await;
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", &issues);
        rig.go().await;
        // Someone makes `champalimaud` again, with other issues
        rig.publish(999, "jaehho/champalimaud", false);
        rig.fake.reply(
            "GET",
            "/repos/jaehho/champalimaud/issues",
            Reply::json(
                200,
                r#"[{"number":1,"title":"Not ours","state":"open","body":null,"labels":[]}]"#,
            ),
        );
        let before = rig.snap();
        let asked = rig.issues_asked("jaehho/champalimaud");

        rig.later(5);
        rig.go().await;
        rig.later(5);
        rig.go().await;

        assert_eq!(rig.issues_asked("jaehho/champalimaud"), asked);
        assert_eq!(rig.snap().pairs, before.pairs);
        assert_eq!(rig.snap().tasks, before.tasks);
        assert_eq!(rig.row("jaehho/lab").repo_id, Some(LAB));
    }

    // -- a world that changes under the daemon -----------------------------

    /// What GitHub is, as a test can change it: repos with ids, names they
    /// had, and issues, and one failure to give the next request of a kind.
    #[derive(Clone)]
    struct Repo {
        id: u64,
        name: String,
        /// Names it answered to before, newest last: they redirect.
        former: Vec<String>,
        /// Every name it has had, in short, for the lists named after it.
        had: Vec<String>,
        archived: bool,
        alive: bool,
        issues: Vec<(u32, String)>,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Aim {
        Id,
        Name,
        Issues,
    }

    #[derive(Default)]
    struct World {
        repos: Vec<Repo>,
        next_id: u64,
        fault: Option<(Aim, Reply)>,
    }

    enum Found {
        Current(Repo),
        Moved(Repo),
        Nothing,
    }

    impl Found {
        fn is_nothing(&self) -> bool {
            matches!(self, Found::Nothing)
        }

        /// No repo is called that now (one it was called before is no one).
        fn is_nothing_alive(&self) -> bool {
            !matches!(self, Found::Current(_))
        }
    }

    impl World {
        fn find(&self, name: &str) -> Found {
            if let Some(r) = self.repos.iter().find(|r| r.alive && r.name == name) {
                return Found::Current(r.clone());
            }
            match self
                .repos
                .iter()
                .find(|r| r.alive && r.former.iter().any(|f| f == name))
            {
                Some(r) => Found::Moved(r.clone()),
                None => Found::Nothing,
            }
        }

        fn rename(&mut self, at: usize, to: &str) {
            let r = &mut self.repos[at];
            let old = std::mem::replace(&mut r.name, to.to_string());
            r.former.push(old);
            r.former.retain(|f| f != to);
            r.had.push(short(to).to_string());
        }

        /// Deleted, and made again by someone under the same name.
        fn replace(&mut self, at: usize) {
            let name = self.repos[at].name.clone();
            self.repos[at].alive = false;
            let id = self.next_id;
            self.next_id += 1;
            self.repos.push(Repo {
                id,
                had: vec![short(&name).to_string()],
                name,
                former: Vec::new(),
                archived: false,
                alive: true,
                issues: vec![(1, "Theirs".into())],
            });
        }
    }

    fn listing(issues: &[(u32, String)]) -> String {
        let items: Vec<String> = issues
            .iter()
            .map(|(n, t)| {
                format!(r#"{{"number":{n},"title":"{t}","state":"open","body":null,"labels":[]}}"#)
            })
            .collect();
        format!("[{}]", items.join(","))
    }

    fn described(req: &asst_core::testing::Seen, r: &Repo) -> Reply {
        let tag = etag(r.id, &r.name, r.archived);
        if req.header("if-none-match") == Some(tag.as_str()) {
            Reply::status(304).header("etag", &tag)
        } else {
            Reply::json(200, &record(r.id, &r.name, r.archived)).header("etag", &tag)
        }
    }

    /// The fake answers from the world, whatever its names are now.
    fn serve_world(fake: &FakeGitHub, world: &Arc<Mutex<World>>, names: &[String], ids: &[u64]) {
        let base = fake.base();
        for name in names {
            let (w, b) = (world.clone(), base.clone());
            let own = name.clone();
            fake.on("GET", &format!("/repos/{name}"), move |req| {
                let w = w.lock().unwrap();
                if let Some((Aim::Name, reply)) = &w.fault {
                    return reply.clone();
                }
                match w.find(&own) {
                    Found::Current(r) => described(req, &r),
                    Found::Moved(r) => {
                        Reply::status(301).header("location", &format!("{b}/repositories/{}", r.id))
                    }
                    Found::Nothing => Reply::json(404, r#"{"message":"Not Found"}"#),
                }
            });
            let (w, b) = (world.clone(), base.clone());
            let own = name.clone();
            fake.on("GET", &format!("/repos/{name}/issues"), move |_| {
                let w = w.lock().unwrap();
                if let Some((Aim::Issues, reply)) = &w.fault {
                    return reply.clone();
                }
                match w.find(&own) {
                    Found::Current(r) => Reply::json(200, &listing(&r.issues)),
                    Found::Moved(r) => Reply::status(301)
                        .header("location", &format!("{b}/repositories/{}/issues", r.id)),
                    Found::Nothing => Reply::json(404, r#"{"message":"Not Found"}"#),
                }
            });
        }
        for id in ids {
            let (w, id) = (world.clone(), *id);
            fake.on("GET", &format!("/repositories/{id}"), move |req| {
                let w = w.lock().unwrap();
                if let Some((Aim::Id, reply)) = &w.fault {
                    return reply.clone();
                }
                match w.repos.iter().find(|r| r.alive && r.id == id) {
                    Some(r) => described(req, r),
                    None => Reply::json(404, r#"{"message":"Not Found"}"#),
                }
            });
        }
    }

    /// Small numbers from a seed, the same every time.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, below: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) % below
        }
    }

    /// ASST_SOAK_SEEDS=77-150 runs those seeds only.
    fn soak_seeds(all: std::ops::RangeInclusive<u64>) -> std::ops::RangeInclusive<u64> {
        std::env::var("ASST_SOAK_SEEDS")
            .ok()
            .and_then(|v| {
                let (from, to) = v.split_once('-')?;
                Some(from.parse().ok()?..=to.parse().ok()?)
            })
            .unwrap_or(all)
    }

    /// The same few things, in a different order for each seed, are done to
    /// GitHub and to the server while the daemon goes round. Whatever
    /// happens, it writes nothing to GitHub, deletes nothing, never takes
    /// another repo for a linked one, and never renames a list that is not
    /// named for its repo.
    #[tokio::test]
    async fn whatever_happens_to_the_repos_nothing_is_lost_or_written() {
        the_world_changes(1..=2, 16, 3, true).await;
    }

    /// The same for a long time: `cargo test -p asstd soak -- --ignored`
    /// (about 6 seconds a seed).
    #[tokio::test]
    #[ignore = "takes minutes"]
    async fn soak_whatever_happens_to_the_repos() {
        let range = soak_seeds(1..=150);
        the_world_changes(range.clone(), 60, 4, true).await;
        the_world_changes(range, 40, 4, false).await;
    }

    /// The upgrade day with the world already moving: no id is known yet,
    /// so a name is trusted as it was linked (a repo made again or a name
    /// taken before the first look is not told from the repo), and the rest
    /// holds all the same.
    #[tokio::test]
    async fn whatever_happens_on_the_upgrade_day_nothing_is_lost_or_written() {
        the_world_changes(1..=1, 14, 3, false).await;
    }

    async fn the_world_changes(
        seeds: std::ops::RangeInclusive<u64>,
        steps: usize,
        count: usize,
        learned: bool,
    ) {
        const FRESH: usize = 70;
        let started = std::time::Instant::now();
        for seed in seeds {
            let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut trace: Vec<String> = Vec::new();
            let own: Vec<String> = (0..count)
                .map(|i| format!("o/r{i}"))
                .chain((0..FRESH).map(|i| format!("o/n{i}")))
                .collect();
            let mut names = own.clone();
            names.extend(own.iter().map(|n| format!("o2/{}", short(n))));
            let repos: Vec<&str> = names[..count].iter().map(String::as_str).collect();
            let mut rig = Rig::new(&repos).await;
            rig.gh = GitHub::with_base("tok", &rig.fake.base())
                .unwrap()
                .with_timeout(Duration::from_millis(400));
            let world = Arc::new(Mutex::new(World {
                next_id: 500,
                ..World::default()
            }));
            for (i, name) in repos.iter().enumerate() {
                let issues = vec![(1, format!("T{i}a")), (2, format!("T{i}b"))];
                for (number, title) in &issues {
                    let list = rig.row(name).list;
                    let task = rig
                        .daemon
                        .store()
                        .create(&list, &[Edit::Summary(title.clone())], rig.now)
                        .unwrap();
                    let pair = Pair {
                        number: *number,
                        uid: task.task.uid,
                        title: title.clone(),
                        open: true,
                        body: None,
                        priority: 0,
                    };
                    rig.daemon.store().gh_pair(name, &pair).unwrap();
                }
                world.lock().unwrap().repos.push(Repo {
                    id: 100 + i as u64,
                    name: name.to_string(),
                    former: Vec::new(),
                    had: vec![short(name).to_string()],
                    archived: false,
                    alive: true,
                    issues,
                });
            }
            let ids: Vec<u64> = (100..140).collect();
            serve_world(&rig.fake, &world, &names, &ids);
            // A busy machine may time out the first look: try again
            for _ in 0..5 {
                if !learned {
                    break;
                }
                rig.go().await;
                if rig.rows().iter().all(|r| r.repo_id.is_some()) {
                    break;
                }
            }
            let hrefs: Vec<String> = rig.rows().into_iter().map(|r| r.list).collect();
            let known: HashMap<String, u64> = hrefs
                .iter()
                .enumerate()
                .map(|(i, href)| (href.clone(), 100 + i as u64))
                .collect();
            assert!(
                !learned
                    || rig
                        .rows()
                        .iter()
                        .all(|r| known[&r.list] == r.repo_id.unwrap())
            );
            let sorted = |mut tasks: Vec<(String, String, bool)>| {
                tasks.sort();
                tasks
            };
            let tasks_before = sorted(rig.snap().tasks);
            let pairs_before: usize = rig.snap().pairs.iter().map(|(_, p)| p.len()).sum();
            // Names a list may have: its own, what its repo was called, and
            // what someone called it
            let mut allowed: HashMap<String, Vec<String>> = hrefs
                .iter()
                .map(|h| (h.clone(), vec![rig.lists.name(h)]))
                .collect();
            // What someone named a list stays so: it is not the repo's name
            let mut theirs: HashMap<String, String> = HashMap::new();
            let mut fresh = 0;
            let mut asked = rig.fake.seen().len();

            for step in 0..steps {
                // What happens before this round
                let mut happened = Vec::new();
                for _ in 0..1 + dice.roll(2) {
                    let pick = dice.roll(count as u64) as usize;
                    let what = dice.roll(19);
                    // Before an id is known, a name is the repo: nothing
                    // that makes the name another repo's is asked of it
                    let what = if !learned && [5, 6, 16].contains(&what) {
                        99
                    } else {
                        what
                    };
                    let mut w = world.lock().unwrap();
                    match what {
                        0..=3 if fresh < FRESH => {
                            let to = format!("o/n{fresh}");
                            fresh += 1;
                            if w.repos[pick].alive && w.find(&to).is_nothing() {
                                happened.push(format!("{} -> {to}", w.repos[pick].name));
                                w.rename(pick, &to);
                            }
                        }
                        4 => {
                            let r = &mut w.repos[pick];
                            r.archived = !r.archived;
                            happened.push(format!("{} archived={}", r.name, r.archived));
                        }
                        5 => {
                            let at = (0..w.repos.len()).find(|i| {
                                w.repos[*i].alive && w.repos[*i].id == known[&hrefs[pick]]
                            });
                            if let Some(at) = at {
                                happened
                                    .push(format!("{} deleted and made again", w.repos[at].name));
                                w.replace(at);
                            }
                        }
                        6 => {
                            // Two repos change names
                            let other = (pick + 1 + dice.roll(count as u64 - 1) as usize) % count;
                            let ids = (known[&hrefs[pick]], known[&hrefs[other]]);
                            let at = |w: &World, id: u64| {
                                w.repos.iter().position(|r| r.alive && r.id == id)
                            };
                            if let (Some(a), Some(b)) = (at(&w, ids.0), at(&w, ids.1)) {
                                let (na, nb) = (w.repos[a].name.clone(), w.repos[b].name.clone());
                                happened.push(format!("{na} and {nb} swap"));
                                w.rename(a, "o/tmp");
                                w.rename(b, &na);
                                w.rename(a, &nb);
                            }
                        }
                        7 => {
                            let aim = [Aim::Id, Aim::Name, Aim::Issues][dice.roll(3) as usize];
                            let reply = match dice.roll(9) {
                                0 => Reply::json(403, "{}").header("retry-after", "30"),
                                1 => Reply::json(403, "{}"),
                                2 => Reply::json(429, "{}"),
                                3 => Reply::status(500),
                                4 => Reply::json(404, "{}"),
                                5 => Reply::json(200, "{\"hello\":1}"),
                                // Only a record that did not change is
                                // 304 for an id; it is no fault to lie about
                                6 if aim != Aim::Id => Reply::status(304),
                                6 => Reply::status(504),
                                7 => Reply::status(502),
                                // A hang costs the whole wait, each round
                                _ if dice.roll(4) == 0 => Reply::hang(),
                                _ => Reply::status(503),
                            };
                            happened.push(format!("{aim:?} fails with {}", reply.status));
                            w.fault = Some((aim, reply));
                        }
                        8 | 9 => {
                            w.fault = None;
                            happened.push("GitHub is well".into());
                        }
                        10 => {
                            drop(w);
                            let fail = [Fail::Network, Fail::Status(500), Fail::Status(403)]
                                [dice.roll(3) as usize];
                            happened.push(format!("the server fails {fail:?}"));
                            rig.lists.with(|s| match dice.roll(3) {
                                0 => s.fresh_fails = Some(fail),
                                1 => s.rename_fails = Some(fail),
                                _ => s.rename_reply_lost = Some(fail),
                            });
                        }
                        11 | 12 => {
                            drop(w);
                            rig.lists.with(|s| {
                                s.fresh_fails = None;
                                s.rename_fails = None;
                                s.rename_reply_lost = None;
                            });
                            happened.push("the server is well".into());
                        }
                        13 => {
                            drop(w);
                            let custom = format!("Mine {step}");
                            happened.push(format!("{} is named {custom}", hrefs[pick]));
                            rig.lists.set_name(&hrefs[pick], &custom);
                            allowed.get_mut(&hrefs[pick]).unwrap().push(custom.clone());
                            theirs.insert(hrefs[pick].clone(), custom);
                        }
                        14 => {
                            drop(w);
                            happened.push("a restart".into());
                            rig.restart();
                        }
                        16 => {
                            // Someone takes a name the repo left
                            let old = w.repos[pick].former.last().cloned();
                            if let Some(old) = old.filter(|o| w.find(o).is_nothing_alive()) {
                                happened.push(format!("a stranger makes {old}"));
                                let id = w.next_id;
                                w.next_id += 1;
                                w.repos.push(Repo {
                                    id,
                                    had: vec![short(&old).to_string()],
                                    name: old,
                                    former: Vec::new(),
                                    archived: false,
                                    alive: true,
                                    issues: vec![(1, "Theirs".into())],
                                });
                            }
                        }
                        17 => {
                            // To another owner, the same name
                            if w.repos[pick].alive {
                                let to = format!("o2/{}", short(&w.repos[pick].name));
                                if w.find(&to).is_nothing() {
                                    happened.push(format!("{} -> {to}", w.repos[pick].name));
                                    w.rename(pick, &to);
                                }
                            }
                        }
                        18 => {
                            if w.repos[pick].alive {
                                happened.push(format!("{} is deleted", w.repos[pick].name));
                                w.repos[pick].alive = false;
                            }
                        }
                        15 => {
                            // The clock is wrong: behind, or a month ahead
                            drop(w);
                            let jump = [-90, -10, 40 * 24 * 60][dice.roll(3) as usize];
                            happened.push(format!("the clock jumps {jump} minutes"));
                            rig.later(jump);
                        }
                        _ => {}
                    }
                }
                let minutes = [0, 1, 5, 5, 20, 90][dice.roll(6) as usize];
                rig.later(minutes);
                trace.push(format!("{step}: {happened:?} +{minutes}m"));

                let ended = rig.go().await;

                // Nothing was written to GitHub, whatever it did
                let seen = rig.fake.seen();
                let new = &seen[asked..];
                asked = seen.len();
                let at = format!("seed {seed} step {step}\n{}", trace.join("\n"));
                assert!(
                    new.iter().all(|r| r.method == "GET"),
                    "a write to GitHub: {:?}\n{at}",
                    new.iter().find(|r| r.method != "GET")
                );
                let identity = new
                    .iter()
                    .filter(|r| {
                        r.path().starts_with("/repositories/") || !r.path().ends_with("/issues")
                    })
                    .count();
                assert!(identity <= 2 * count, "{identity} identity requests\n{at}");
                let _ = ended;

                // Nothing lost
                let snap = rig.snap();
                assert_eq!(snap.links.len(), count, "a link was lost\n{at}");
                assert_eq!(
                    sorted(snap.tasks.clone()),
                    tasks_before,
                    "a task changed\n{at}"
                );
                let pairs: usize = snap.pairs.iter().map(|(_, p)| p.len()).sum();
                assert_eq!(pairs, pairs_before, "a pair was lost\n{at}");
                // The id is the repo's, and stays
                for row in &snap.links {
                    let id = row.repo_id.unwrap_or(known[&row.list]);
                    assert_eq!(id, known[&row.list], "{}\n{at}", row.repo);
                }
                // A list is called what it was, what its repo was called,
                // or what someone made it
                for (i, href) in hrefs.iter().enumerate() {
                    let name = rig.lists.name(href);
                    let had = world.lock().unwrap().repos[i].had.clone();
                    assert!(
                        allowed[href].contains(&name) || had.contains(&name),
                        "{href} is called {name:?}\n{at}"
                    );
                }
                for (href, custom) in &theirs {
                    assert_eq!(&rig.lists.name(href), custom, "a name of theirs\n{at}");
                }
                // A list is renamed from the name of the repo it was named for
                for row in snap.log.iter().filter(|r| r.kind.starts_with("list-ren")) {
                    let data: serde_json::Value =
                        serde_json::from_str(row.data.as_deref().unwrap()).unwrap();
                    let word = |key: &str| data[key].as_str().unwrap().to_string();
                    assert_eq!(
                        word("from"),
                        short(&word("repo_from")),
                        "{}\n{at}",
                        row.text
                    );
                    assert_eq!(word("to"), short(&word("repo_to")), "{}\n{at}", row.text);
                }
                let hour = (rig.now - chrono::Duration::hours(1)).timestamp();
                // (a clock set back has rows from its future, which count
                // against the daemon and not against this)
                let renamed = snap
                    .log
                    .iter()
                    .filter(|r| {
                        r.kind == "list-renamed" && r.at > hour && r.at <= rig.now.timestamp()
                    })
                    .count();
                assert!(
                    renamed <= limits::RENAMES_PER_HOUR,
                    "{renamed} lists in an hour\n{at}"
                );
                for row in &snap.log {
                    assert!(
                        [
                            "repo-renamed",
                            "repo-archived",
                            "repo-unarchived",
                            "repo-replaced",
                            "rename-conflict",
                            "list-renaming",
                            "list-renamed",
                            "list-kept",
                        ]
                        .contains(&row.kind.as_str()),
                        "{}\n{at}",
                        row.kind
                    );
                }
                // A word is said once, not every round
                for pair in snap.log.windows(2) {
                    let (new, old) = (&pair[0], &pair[1]);
                    assert!(
                        !(new.repo == old.repo
                            && new.kind == old.kind
                            && new.data == old.data
                            && [
                                "repo-replaced",
                                "rename-conflict",
                                "repo-archived",
                                "repo-unarchived"
                            ]
                            .contains(&new.kind.as_str())),
                        "{} twice\n{at}",
                        new.kind
                    );
                }
            }

            // The world is well again: the links settle, and then rest
            {
                let mut w = world.lock().unwrap();
                w.fault = None;
            }
            rig.lists.with(|s| {
                s.fresh_fails = None;
                s.rename_fails = None;
                s.rename_reply_lost = None;
            });
            // (a busy machine may time a request out: that round is not one)
            let mut last = None;
            for _ in 0..8 {
                rig.later(70);
                for _ in 0..4 {
                    if rig.go().await != Round::Offline {
                        break;
                    }
                }
                let snap = rig.snap();
                if last.as_ref() == Some(&snap) {
                    break;
                }
                last = Some(snap);
            }
            rig.later(70);
            for _ in 0..4 {
                if rig.go().await != Round::Offline {
                    break;
                }
            }
            let at = format!("seed {seed}, settled\n{}", trace.join("\n"));
            assert_eq!(Some(rig.snap()), last, "it did not rest\n{at}");
            let w = world.lock().unwrap();
            for row in rig.rows() {
                let link = rig.link(&row.repo);
                let truth = w.repos.iter().find(|r| r.alive && r.id == known[&row.list]);
                // A link that is not where its repo is says why
                let right = truth.is_some_and(|r| r.name == row.repo);
                assert!(
                    right || link.state.is_some(),
                    "{} is {truth:?}, and says nothing\n{at}",
                    row.repo,
                    truth = truth.map(|r| r.name.clone())
                );
            }
        }
        println!("the world: {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_repo_whose_issues_cannot_be_read_still_has_its_list_follow() {
        let mut rig = waiting_to_follow().await;
        rig.lists.with(|s| s.fresh_fails = None);
        rig.fake.reply(
            "GET",
            "/repos/jaehho/lab/issues",
            Reply::json(410, r#"{"message":"Issues are disabled for this repo"}"#),
        );
        rig.later(5);

        assert_eq!(rig.go().await, Round::Done);

        assert_eq!(rig.lists.name(CHAMPALIMAUD), "lab");
        assert_eq!(rig.row("jaehho/lab").follow_from, None);
        assert!(rig.link("jaehho/lab").error.is_some(), "and the sync fails");
        assert_eq!(rig.notices().len(), 1);

        // A lost connection is the round's end, and the list waits for it
        let mut rig = waiting_to_follow().await;
        rig.lists.with(|s| s.fresh_fails = None);
        rig.fake
            .reply("GET", "/repos/jaehho/lab/issues", Reply::hang());
        rig.later(5);
        assert_eq!(rig.go().await, Round::Offline);
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "champalimaud");
        assert!(rig.row("jaehho/lab").follow_from.is_some());
    }

    #[tokio::test]
    async fn a_redirect_that_cannot_be_followed_to_a_record_changes_nothing() {
        // The old name moved, and the id it moved to is out of reach: a
        // timeout, an error, a refusal or not there
        for (label, reply, ends) in [
            ("a timeout", Reply::hang(), Round::Offline),
            ("a 500", Reply::status(500), Round::Done),
            ("a 403", Reply::json(403, "{}"), Round::Done),
            ("a 404", Reply::status(404), Round::Done),
            ("not a record", Reply::json(200, "[]"), Round::Done),
        ] {
            let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
            let issues = rig.pair_up("jaehho/champalimaud", 7, "One");
            rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", &issues);
            rig.fake
                .reply("GET", &format!("/repositories/{LAB}"), reply);
            let before = rig.snap();

            assert_eq!(rig.go().await, ends, "{label}");

            assert_eq!(rig.snap(), before, "{label}");
            assert_eq!(rig.row("jaehho/champalimaud").repo_id, None, "{label}");
            assert_eq!(rig.issues_asked("jaehho/champalimaud"), 0, "{label}");
            assert!(rig.lists.calls().is_empty(), "{label}");
        }
    }

    #[tokio::test]
    async fn a_rename_begun_and_then_made_again_is_closed_and_the_list_follows_the_last() {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        // The write to the server fails: the intent is in the log
        rig.lists.with(|s| s.rename_fails = Some(Fail::Status(503)));
        rig.go().await;
        assert_eq!(kinds(&rig.log()), ["list-renaming", "repo-renamed"]);
        // GitHub renames it again, and the server is back
        rig.rename_on_github(LAB, "jaehho/lab", "jaehho/lab2", "[]");
        rig.lists.with(|s| s.rename_fails = None);
        rig.later(5);
        rig.go().await;
        rig.later(5);
        rig.go().await;

        assert_eq!(rig.lists.name(CHAMPALIMAUD), "lab2");
        let log = rig.log();
        // The first intent is not left saying it is being done
        assert!(
            !log.iter().any(|r| r.kind == "list-renaming"),
            "{:?}",
            kinds(&log)
        );
        assert_eq!(
            kinds(&log).iter().filter(|k| **k == "list-renamed").count(),
            1
        );
        assert_eq!(rig.row("jaehho/lab2").follow_from, None);
    }

    #[tokio::test]
    async fn the_upgrade_in_a_bad_hour_learns_what_it_can_and_says_nothing() {
        let names: Vec<String> = (0..6).map(|i| format!("jaehho/p{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        for (label, trouble, ends) in [
            ("a 500", Reply::status(500), Round::Done),
            ("a hang", Reply::hang(), Round::Offline),
        ] {
            let mut rig = Rig::new(&refs).await;
            for (i, name) in refs.iter().enumerate() {
                rig.publish(10 + i as u64, name, i == 4);
            }
            rig.fake.reply("GET", "/repos/jaehho/p2", trouble);
            let lists = rig.daemon.lists().unwrap();

            assert_eq!(rig.go().await, ends, "{label}");

            let known = rig.rows().iter().filter(|r| r.repo_id.is_some()).count();
            assert!((2..6).contains(&known), "{label}: {known} learned");
            assert!(rig.row("jaehho/p2").repo_id.is_none(), "{label}");
            assert!(rig.log().is_empty(), "{label}");
            assert_eq!(rig.daemon.lists().unwrap(), lists, "{label}");
            assert!(rig.lists.calls().is_empty(), "{label}");

            // The hour passes
            rig.publish(12, "jaehho/p2", false);
            rig.later(20);
            assert_eq!(rig.go().await, Round::Done, "{label}");
            assert!(rig.rows().iter().all(|r| r.repo_id.is_some()), "{label}");
            assert!(rig.log().is_empty(), "{label}: learning is no event");
            assert_eq!(rig.row("jaehho/p4").archived.map(|t| t > 0), Some(true));
            let before = rig.snap();
            rig.go().await;
            assert_eq!(rig.snap(), before, "{label}: and then it rests");
        }
    }

    #[tokio::test]
    async fn a_rename_the_server_refuses_to_take_for_a_month_lapses_with_its_intent() {
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        rig.lists.with(|s| s.rename_fails = Some(Fail::Status(500)));
        rig.go().await;
        assert_eq!(kinds(&rig.log()), ["list-renaming", "repo-renamed"]);

        // Tried every time it is looked at, not for ever
        rig.later(60 * 24 * 29);
        rig.go().await;
        assert_eq!(rig.lists.renames(), 2);
        rig.later(60 * 24 * 2);
        rig.go().await;
        assert_eq!(rig.lists.renames(), 2, "not tried again");
        let log = rig.log();
        assert_eq!(kinds(&log), ["list-kept", "repo-renamed"]);
        assert!(log[0].text.contains("gave up"), "{}", log[0].text);
        assert_eq!(rig.row("jaehho/lab").follow_from, None);
        assert_eq!(rig.lists.name(CHAMPALIMAUD), "champalimaud");

        // One that was done meanwhile is told as done, however late
        let mut rig = Rig::new(&["jaehho/champalimaud"]).await;
        rig.publish(LAB, "jaehho/champalimaud", false);
        rig.go().await;
        rig.rename_on_github(LAB, "jaehho/champalimaud", "jaehho/lab", "[]");
        rig.lists.with(|s| s.rename_fails = Some(Fail::Status(500)));
        rig.go().await;
        rig.lists.set_name(CHAMPALIMAUD, "lab");
        rig.later(60 * 24 * 40);
        rig.go().await;
        assert_eq!(kinds(&rig.log()), ["list-renamed", "repo-renamed"]);
    }

    #[tokio::test]
    async fn names_passed_on_between_two_repos_settle_in_the_rounds_that_follow() {
        // `b` is called `c` now, and then `a` is called `b`: whichever link
        // is looked at first finds its new name taken. Nothing is lost, and
        // once the other has moved, it follows.
        let mut rig = Rig::new(&["jaehho/a", "jaehho/b"]).await;
        rig.publish(1, "jaehho/a", false);
        rig.publish(2, "jaehho/b", false);
        rig.go().await;
        rig.publish(2, "jaehho/c", false);
        rig.publish(1, "jaehho/b", false);
        rig.fake
            .reply("GET", "/repos/jaehho/c/issues", Reply::json(200, "[]"));
        let before = rig.snap();

        rig.go().await;
        assert_eq!(rig.row("jaehho/c").repo_id, Some(2));
        assert_eq!(
            rig.link("jaehho/a").state,
            Some(asst_core::api::LinkState::Conflict)
        );
        assert_eq!(rig.snap().pairs.len(), before.pairs.len());

        rig.later(5);
        rig.go().await;
        assert_eq!(rig.row("jaehho/b").repo_id, Some(1));
        assert_eq!(rig.row("jaehho/c").repo_id, Some(2));
        assert_eq!(rig.rows().len(), 2);
        assert_eq!(rig.link("jaehho/b").state, None, "the hold is lifted");
        assert_eq!(rig.link("jaehho/c").state, None);
        // Each list followed its own repo
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.lists.name("/cal/a/"), "b");
        assert_eq!(rig.lists.name("/cal/b/"), "c");
        let renamed: Vec<_> = rig
            .log()
            .into_iter()
            .filter(|r| r.kind == "list-renamed")
            .collect();
        assert_eq!(renamed.len(), 2);
    }

    #[tokio::test]
    async fn renames_the_server_took_without_saying_so_count_towards_the_hour() {
        // Four repos are renamed at once, and the server takes every rename
        // and loses every reply: it is the same as four renames in an hour,
        // and the limit is three
        let repos = ["jaehho/a", "jaehho/b", "jaehho/c", "jaehho/d"];
        let mut rig = Rig::new(&repos).await;
        for (i, repo) in repos.iter().enumerate() {
            rig.publish(10 + i as u64, repo, false);
        }
        rig.go().await;
        for (i, repo) in repos.iter().enumerate() {
            let new = format!("{repo}2");
            rig.rename_on_github(10 + i as u64, repo, &new, "[]");
        }
        rig.lists
            .with(|s| s.rename_reply_lost = Some(Fail::Network));

        rig.go().await;
        rig.later(5);
        rig.go().await;

        assert_eq!(rig.lists.renames(), 3, "{:?}", rig.lists.calls());
        // The fourth waits for the hour, and then goes
        rig.lists.with(|s| s.rename_reply_lost = None);
        rig.later(70);
        rig.go().await;
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.lists.renames(), 4);
        for name in ["a2", "b2", "c2", "d2"] {
            let href = format!("/cal/{}/", &name[..1]);
            assert_eq!(rig.lists.name(&href), name);
        }
        assert!(rig.log().iter().all(|r| r.kind != "list-renaming"));
    }

    #[tokio::test]
    async fn an_organisation_renamed_moves_every_link_and_asks_the_server_nothing() {
        let repos = ["old/a", "old/b", "old/c", "old/d"];
        let mut rig = Rig::new(&repos).await;
        for (i, repo) in repos.iter().enumerate() {
            rig.publish(10 + i as u64, repo, false);
        }
        rig.go().await;
        let lists = rig.daemon.lists().unwrap();
        for (i, repo) in repos.iter().enumerate() {
            let new = repo.replace("old/", "new/");
            rig.rename_on_github(10 + i as u64, repo, &new, "[]");
        }

        assert_eq!(rig.go().await, Round::Done);

        for name in ["new/a", "new/b", "new/c", "new/d"] {
            let row = rig.row(name);
            assert_eq!((&row.follow_from, row.follow_at), (&None, None), "{name}");
        }
        assert!(rig.lists.calls().is_empty(), "{:?}", rig.lists.calls());
        assert_eq!(rig.daemon.lists().unwrap(), lists);
        assert_eq!(rig.log().len(), 4, "the four renames, and nothing else");
        assert!(rig.notices().is_empty());
    }

    #[tokio::test]
    async fn a_clock_set_back_does_not_stretch_a_wait_or_the_hour_between_lookups() {
        let mut rig = Rig::new(&["jaehho/x"]).await;
        rig.publish(5, "jaehho/x", false);
        rig.go().await;

        // A refusal asks for half an hour; then the clock goes back three
        rig.fake.reply(
            "GET",
            "/repositories/5",
            Reply::json(429, "{}").header("retry-after", "1800"),
        );
        rig.go().await;
        let asked = rig.fake.count("/repositories/5");
        rig.later(10);
        rig.go().await;
        assert_eq!(rig.fake.count("/repositories/5"), asked, "waiting");
        rig.later(-180);
        rig.publish(5, "jaehho/x", false);
        rig.go().await;
        assert_eq!(
            rig.fake.count("/repositories/5"),
            asked + 1,
            "a wait that is more than the longest one is not one"
        );
        assert_eq!(rig.link("jaehho/x").error, None);

        // The name asked for once, and the clock goes back two hours
        rig.fake.reply("GET", "/repositories/5", Reply::status(404));
        rig.fake.reply("GET", "/repos/jaehho/x", Reply::status(404));
        rig.later(5);
        rig.go().await;
        let named = rig.fake.count("/repos/jaehho/x");
        rig.later(5);
        rig.go().await;
        assert_eq!(rig.fake.count("/repos/jaehho/x"), named, "once an hour");
        rig.later(-120);
        rig.go().await;
        assert_eq!(rig.fake.count("/repos/jaehho/x"), named + 1);
        assert_eq!(
            rig.link("jaehho/x").state,
            Some(asst_core::api::LinkState::Unreachable)
        );
    }
}
