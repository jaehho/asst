//! asst: tasks from the terminal. Everything goes through asstd.

// std's `println!` and `print!` panic when stdout is a pipe that has
// closed (`asst today | head`). These end the program quietly, as a shell
// tool ends, wherever they are used below.
macro_rules! println {
    () => { $crate::out::write_stdout(format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::out::write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

macro_rules! print {
    ($($arg:tt)*) => { $crate::out::write_stdout(format_args!($($arg)*)) };
}

mod bar;
mod out;
mod projects;

use std::collections::BTreeMap;
use std::io::Read;
use std::process::ExitCode;

use anyhow::{Context, anyhow, bail};
use asst_core::api::{
    AddSpec, Added, AsstProxy, Change, LinkView, ListChange, ListSpec, ListView, RestoredNotes,
    Settings, SettingsChange, StatusView, SyncState, TaskView,
};
use asst_core::fmt;
use asst_core::github::FollowRename;
use asst_core::store::{GH_LOG_ALL, LogRow, Query, Replaced, Store, View};
use asst_core::sync::Report;
use asst_core::task::priority_level;
use asst_core::track;
use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use futures_util::StreamExt;
use out::Style;

#[derive(Parser)]
#[command(
    name = "asst",
    version,
    about = "Tasks on your CalDAV server",
    disable_help_subcommand = true
)]
struct Cli {
    /// Print JSON instead of text
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Overdue and due today (the default)
    Today,
    /// Due after today
    Upcoming,
    /// Open tasks, in one list or all
    Ls { list: Option<String> },
    /// Completed tasks, newest first
    Completed {
        list: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
        /// Delete them all instead, on every device (asks first)
        #[arg(long)]
        clear: bool,
        #[arg(long, requires = "clear")]
        yes: bool,
    },
    /// Open tasks whose title or notes contain the text
    Find {
        #[arg(required = true)]
        text: Vec<String>,
    },
    /// Add a task, e.g. `asst add Call the bank #errands tomorrow 5pm p1`
    Add {
        #[arg(required = true)]
        text: Vec<String>,
        #[arg(short, long)]
        list: Option<String>,
        /// A date in words: `fri 9am`, `sep 20`
        #[arg(short, long)]
        due: Option<String>,
        /// 1 (high) to 4 (none)
        #[arg(short, long, value_parser = clap::value_parser!(u8).range(1..=4))]
        priority: Option<u8>,
        #[arg(short, long)]
        note: Option<String>,
        /// `every monday`, `daily`, or an RRULE
        #[arg(long)]
        repeat: Option<String>,
        /// Where it came from (`kind:id`); adding the same source again is a no-op
        #[arg(long)]
        source: Option<String>,
        /// Take the text as the title; don't read dates, #list or p1 in it
        #[arg(long)]
        literal: bool,
    },
    /// Tie a list to a GitHub repo: its issues are synced both ways.
    /// `asst link owner/repo` uses the list the repo is linked to, else the
    /// list named for it, making that if there is none; without arguments,
    /// show the ties
    Link {
        /// The list, or with no repo, `owner/repo`
        list: Option<String>,
        #[arg(requires = "list", value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// Drop the tie to a repo; its issues and the list are left as they stand
    Unlink {
        #[arg(value_name = "OWNER/REPO")]
        repo: String,
    },
    /// Open an issue for a task another app filed into a public repo's
    /// list, which is otherwise kept off it (`asst show` says so). The
    /// issue is public, notes and all
    Publish { id: String },
    /// What the ties to GitHub repos need: lists to rename, retired repos,
    /// old labels. Reads and proposes; changes nothing. `asst log` is what
    /// asstd did by itself, `asst restore` undoes one kind
    Projects {
        #[command(subcommand)]
        action: Option<ProjectsCmd>,
    },
    /// What asstd changed or decided by itself, newest first: about the
    /// links to GitHub repos, and the titles and notes that were changed in
    /// two places, of which one had to give way
    Log(LogArgs),
    /// Put back the notes or the title that a row of the log says were
    /// replaced. What the task has now goes to the log, so this can be undone
    /// the same way
    Restore {
        #[arg(value_name = "ROW")]
        row: i64,
    },
    /// Show a task in the window
    Open { id: String },
    /// Show one task
    Show {
        id: String,
        /// The iCalendar object instead
        #[arg(long)]
        raw: bool,
    },
    /// Complete tasks (a repeating task moves to its next date)
    Done {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Mark completed tasks open again
    Reopen {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Change a task
    Edit {
        id: String,
        #[arg(short, long)]
        title: Option<String>,
        /// A date in words, or `none`
        #[arg(short, long)]
        due: Option<String>,
        #[arg(short, long, value_parser = clap::value_parser!(u8).range(1..=4))]
        priority: Option<u8>,
        /// The notes; an empty string clears them
        #[arg(short, long)]
        note: Option<String>,
        /// Move it to another list
        #[arg(short, long)]
        list: Option<String>,
        /// `every monday`, an RRULE, or `none`
        #[arg(long)]
        repeat: Option<String>,
    },
    /// Delete tasks
    Rm {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Copy a task: everything kept, with a new id
    Dup { id: String },
    /// Lists, with their open tasks
    Lists,
    /// Make, rename, recolor or delete a list
    List {
        #[command(subcommand)]
        action: ListCmd,
    },
    /// Show asstd's settings, or change them
    Settings {
        /// The list tasks go to when none is named; `default` for the usual pick
        #[arg(long)]
        inbox: Option<String>,
        /// Seconds between checks for changes on the server (at least 15)
        #[arg(long)]
        interval: Option<u64>,
        /// Minutes for a reminder's Snooze buttons, one to three: `10,30,60`
        #[arg(long, value_delimiter = ',', num_args = 1..)]
        snooze: Option<Vec<u64>>,
        /// Give a task with a due time a reminder (yes/no)
        #[arg(long, value_parser = clap::builder::BoolishValueParser::new())]
        alarm_at_due: Option<bool>,
        /// Minutes before the due time that reminder rings (0: at the due time)
        #[arg(long)]
        alarm_before: Option<u32>,
        /// What a list does when its repo is renamed: `list` renames a list
        /// named exactly for the old repo, `off` leaves it (and says so)
        #[arg(long, value_enum)]
        follow_rename: Option<Follow>,
    },
    /// Sync with the server now
    Sync,
    /// Account and sync state
    Status,
    /// Sign in to a Nextcloud server (opens the browser)
    Login {
        server: String,
        /// Use an app password you made yourself, read from stdin
        #[arg(long, requires = "password_stdin")]
        username: Option<String>,
        #[arg(long, requires = "username")]
        password_stdin: bool,
        /// Print the sign-in URL instead of opening it
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign out, and forget the tasks stored here
    Logout,
    /// Project tags and ActivityWatch ingest (blocks, planned=0)
    Track {
        #[command(subcommand)]
        cmd: TrackCmd,
    },
    /// A waybar module: prints a JSON line whenever tasks change
    Bar,
    /// Start asst in the tray at login (per user); no argument shows the setting
    Autostart {
        #[arg(value_enum)]
        state: Option<OnOff>,
    },
}

/// `asst autostart`'s two words.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(clap::Args)]
struct LogArgs {
    /// How many rows (the log keeps 1000 at the most)
    #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=1000))]
    limit: u32,
    /// Only this repo's rows
    #[arg(long, value_name = "OWNER/REPO")]
    repo: Option<String>,
    /// Print the notes or the title this row says were replaced, whole, and
    /// nothing else. The row's undo command has its number
    #[arg(long, alias = "notes", value_name = "ROW", conflicts_with_all = ["limit", "repo"])]
    text: Option<i64>,
}

#[derive(Subcommand)]
enum ProjectsCmd {
    /// The same as `asst log`
    Log(LogArgs),
    /// The same as `asst restore`
    Restore {
        #[arg(value_name = "ROW")]
        row: i64,
    },
}

#[derive(Subcommand)]
enum TrackCmd {
    /// AFK-clipped tagged spans → blocks (replaces the day's actual blocks)
    Ingest {
        /// Calendar day (local). Default: today.
        #[arg(long)]
        date: Option<String>,
        /// Print spans without writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Tag rollup for a day (from a live AW query)
    Tags {
        #[arg(long)]
        date: Option<String>,
    },
    /// [[rule]] stubs for untagged sources
    Suggest {
        #[arg(long)]
        date: Option<String>,
    },
    /// Where the time went: projects, deep stretches, switch load
    Report {
        /// End day (local, inclusive). Default: today.
        #[arg(long)]
        to: Option<String>,
        /// How many days back from `to` (including it). Default: 7.
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
}

/// `--follow-rename`'s two words.
#[derive(Clone, Copy, ValueEnum)]
enum Follow {
    List,
    Off,
}

impl From<Follow> for FollowRename {
    fn from(f: Follow) -> FollowRename {
        match f {
            Follow::List => FollowRename::List,
            Follow::Off => FollowRename::Off,
        }
    }
}

#[derive(Subcommand)]
enum ListCmd {
    /// A new list on the server
    New {
        #[arg(required = true)]
        name: Vec<String>,
        /// `#rrggbb`
        #[arg(long)]
        color: Option<String>,
    },
    /// Rename a list
    Rename {
        list: String,
        #[arg(required = true)]
        name: Vec<String>,
    },
    /// Change a list's color (`#rrggbb`)
    Color { list: String, color: String },
    /// Delete a list and every task in it
    Rm {
        list: String,
        /// Don't ask first
        #[arg(short, long)]
        yes: bool,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("asst: {}", message(&e));
            ExitCode::FAILURE
        }
    }
}

/// D-Bus errors read `org.freedesktop.DBus.Error.Failed: …`; keep the message.
fn message(e: &anyhow::Error) -> String {
    match e.downcast_ref::<zbus::Error>() {
        Some(zbus::Error::FDO(fdo)) if matches!(**fdo, zbus::fdo::Error::ServiceUnknown(_)) => {
            "asstd is not running (systemctl --user start asstd)".into()
        }
        Some(z) => asst_core::api::reply_text(z).unwrap_or_else(|| format!("{e:#}")),
        None => format!("{e:#}"),
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    if let Some(Cmd::Bar) = cli.command {
        return bar::run().await;
    }
    if let Some(Cmd::Track { cmd }) = cli.command {
        return track_run(cmd, cli.json);
    }
    if let Some(Cmd::Autostart { state }) = cli.command {
        return autostart_run(state, cli.json);
    }
    let conn = zbus::Connection::session()
        .await
        .context("connecting to the session bus")?;
    let proxy = AsstProxy::new(&conn).await?;
    let style = Style::detect();
    let json = cli.json;
    let zone = asst_core::time::local_zone();
    let now = Utc::now().with_timezone(&zone);

    let show_json = |raw: &str| -> anyhow::Result<()> {
        if style.is_terminal() {
            let v: serde_json::Value = serde_json::from_str(raw)?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            println!("{raw}");
        }
        Ok(())
    };

    let list_tasks = |raw: &str, show_list: bool, empty: &str| -> anyhow::Result<()> {
        if json {
            return show_json(raw);
        }
        let tasks: Vec<TaskView> = serde_json::from_str(raw)?;
        if tasks.is_empty() {
            println!("{}", style.dim(empty));
        }
        for t in &tasks {
            println!("{}", out::task_line(&style, t, now, show_list));
        }
        Ok(())
    };

    let q = |view: View, list: Option<String>, text: Option<String>, limit: Option<u32>| {
        serde_json::to_string(&Query {
            view,
            list,
            text,
            limit,
        })
        .expect("query serializes")
    };

    match cli.command.unwrap_or(Cmd::Today) {
        Cmd::Today => list_tasks(
            &proxy.tasks(&q(View::Today, None, None, None)).await?,
            true,
            "Nothing due today.",
        )?,
        Cmd::Upcoming => list_tasks(
            &proxy.tasks(&q(View::Upcoming, None, None, None)).await?,
            true,
            "Nothing scheduled.",
        )?,
        Cmd::Ls { list } => {
            let one = list.is_some();
            let query = Query {
                list,
                ..asst_core::api::query(View::Open)
            };
            list_tasks(
                &proxy.tasks(&serde_json::to_string(&query)?).await?,
                !one,
                "No open tasks.",
            )?
        }
        Cmd::Completed {
            list,
            clear: true,
            yes,
            ..
        } => {
            let lists: Vec<ListView> = serde_json::from_str(&proxy.lists().await?)?;
            let target = match &list {
                Some(key) => Some(
                    lists
                        .iter()
                        .find(|l| &l.href == key || l.name.eq_ignore_ascii_case(key.trim()))
                        .ok_or_else(|| anyhow::anyhow!("no list is named {key:?}"))?,
                ),
                None => None,
            };
            let (n, from) = match target {
                Some(l) => (l.done, format!("“{}”", l.name)),
                None => (
                    lists.iter().filter(|l| l.writable).map(|l| l.done).sum(),
                    "every list".to_string(),
                ),
            };
            if n == 0 {
                println!("Nothing completed.");
                return Ok(());
            }
            if !yes
                && !confirm(&format!(
                    "Delete {n} completed task{} from {from}, on every device?",
                    if n == 1 { "" } else { "s" }
                ))?
            {
                println!("Kept.");
                return Ok(());
            }
            let gone = proxy
                .delete_completed(target.map_or("", |l| l.href.as_str()))
                .await?;
            if json {
                println!("{gone}");
            } else {
                println!("{} {gone}", style.dim("Deleted:"));
            }
        }
        Cmd::Completed { list, limit, .. } => {
            let one = list.is_some();
            list_tasks(
                &proxy
                    .tasks(&q(View::Completed, list, None, Some(limit)))
                    .await?,
                !one,
                "Nothing completed.",
            )?
        }
        Cmd::Find { text } => list_tasks(
            &proxy
                .tasks(&q(View::Open, None, Some(text.join(" ")), None))
                .await?,
            true,
            "No matches.",
        )?,

        Cmd::Add {
            text,
            list,
            due,
            priority,
            note,
            repeat,
            source,
            literal,
        } => {
            let spec = AddSpec {
                text: text.join(" "),
                parse: !literal,
                list,
                due_text: due,
                priority,
                description: note,
                repeat_text: repeat,
                source,
                ..AddSpec::default()
            };
            let raw = proxy.add(&serde_json::to_string(&spec)?).await?;
            if json {
                return show_json(&raw);
            }
            let added: Added = serde_json::from_str(&raw)?;
            let verb = if added.existed {
                "Already there:"
            } else {
                "Added"
            };
            println!(
                "{} {}",
                style.dim(verb),
                out::task_line(&style, &added.task, now, true)
            );
        }

        Cmd::Show { id, raw } => {
            if raw {
                print!("{}", proxy.ics(&id).await?);
                return Ok(());
            }
            let text = proxy.get(&id).await?;
            if json {
                return show_json(&text);
            }
            let t: TaskView = serde_json::from_str(&text)?;
            println!("{}", style.bold(&t.task.summary));
            let row = |k: &str, v: String| println!("  {:<10} {v}", style.dim(k));
            row("id", t.task.uid.clone());
            row("list", t.list_name.clone());
            row("status", t.task.status.as_str().to_string());
            if let Some(d) = &t.task.due {
                row("due", fmt::due_label(d, now));
            }
            if let Some(r) = out::repeats(&t.task, zone) {
                row("repeats", r);
            }
            if t.task.priority > 0 {
                row("priority", format!("p{}", priority_level(t.task.priority)));
            }
            for at in t.task.alarm_instants(zone) {
                row(
                    "reminder",
                    fmt::due_label(&asst_core::time::When::Utc { at }, now),
                );
            }
            if let Some(s) = &t.task.source {
                row("source", s.clone());
            }
            row("origin", t.origin.to_string());
            if let Some(repo) = &t.kept_off {
                row(
                    "github",
                    format!(
                        "no issue: {repo} is public (`asst publish {}` opens one)",
                        t.id
                    ),
                );
            }
            if t.pending {
                row("sync", "waiting to be sent".into());
            }
            if let Some(d) = &t.task.description {
                println!();
                for line in d.lines() {
                    println!("  {line}");
                }
            }
        }

        Cmd::Done { ids } => {
            for id in ids {
                let raw = proxy.complete(&id).await?;
                if json {
                    println!("{raw}");
                    continue;
                }
                let t: TaskView = serde_json::from_str(&raw)?;
                match (&t.task.rrule, &t.task.due) {
                    (Some(_), Some(next)) if t.task.is_open() => {
                        println!(
                            "{} {}; next {}",
                            style.dim("Done:"),
                            t.task.summary,
                            fmt::due_label(next, now)
                        )
                    }
                    _ => println!("{} {}", style.dim("Done:"), t.task.summary),
                }
            }
        }
        Cmd::Reopen { ids } => {
            for id in ids {
                let raw = proxy.reopen(&id).await?;
                if json {
                    println!("{raw}");
                    continue;
                }
                let t: TaskView = serde_json::from_str(&raw)?;
                println!("{} {}", style.dim("Reopened:"), t.task.summary);
            }
        }
        Cmd::Edit {
            id,
            title,
            due,
            priority,
            note,
            list,
            repeat,
        } => {
            let change = Change {
                summary: title,
                description: note.map(|n| Some(n).filter(|n| !n.is_empty())),
                due_text: due,
                priority,
                list,
                repeat_text: repeat,
                ..Change::default()
            };
            if change == Change::default() {
                bail!("nothing to change; see `asst edit --help`");
            }
            let raw = proxy.edit(&id, &serde_json::to_string(&change)?).await?;
            if json {
                return show_json(&raw);
            }
            let t: TaskView = serde_json::from_str(&raw)?;
            println!("{}", out::task_line(&style, &t, now, true));
        }
        Cmd::Link { list, repo } => match (list, repo) {
            (Some(list), Some(repo)) => {
                let raw = proxy.link(list.trim(), repo.trim()).await?;
                if json {
                    return show_json(&raw);
                }
                let l: LinkView = serde_json::from_str(&raw)?;
                println!("{} {} ⇄ {}", style.dim("Linked:"), l.name, l.repo);
            }
            (Some(repo), None) => {
                let repo = repo.trim();
                if !asst_core::github::valid_repo(repo) {
                    bail!(
                        "{repo:?} is not owner/repo; `asst link <list> <owner/repo>` names the list"
                    );
                }
                // A repo already linked keeps its list, whatever that is
                // called now: the link follows the repo, not the name.
                let links: Vec<LinkView> = serde_json::from_str(&proxy.links().await?)?;
                if let Some(linked) = link_of_repo(&links, repo) {
                    let raw = proxy.link(&linked.list, &linked.repo).await?;
                    if json {
                        return show_json(&raw);
                    }
                    let l: LinkView = serde_json::from_str(&raw)?;
                    println!("{} {} ⇄ {}", style.dim("Linked:"), l.name, l.repo);
                    return Ok(());
                }
                let name = repo.split_once('/').map_or(repo, |(_, n)| n);
                let lists: Vec<ListView> = serde_json::from_str(&proxy.lists().await?)?;
                let existing = lists
                    .iter()
                    .find(|l| l.writable && l.name.eq_ignore_ascii_case(name));
                let made = match existing {
                    Some(_) => None,
                    None => {
                        let spec = ListSpec {
                            name: name.to_string(),
                            color: None,
                        };
                        let raw = proxy.create_list(&serde_json::to_string(&spec)?).await?;
                        Some(serde_json::from_str::<ListView>(&raw)?)
                    }
                };
                let href = made
                    .as_ref()
                    .or(existing)
                    .map(|l| l.href.clone())
                    .unwrap_or_default();
                let raw = proxy.link(&href, repo).await?;
                if json {
                    return show_json(&raw);
                }
                let l: LinkView = serde_json::from_str(&raw)?;
                if made.is_some() {
                    println!("{} {}", style.dim("Created:"), l.name);
                }
                println!("{} {} ⇄ {}", style.dim("Linked:"), l.name, l.repo);
            }
            (None, _) => {
                let raw = proxy.links().await?;
                if json {
                    return show_json(&raw);
                }
                let links: Vec<LinkView> = serde_json::from_str(&raw)?;
                println!("{}", out::links_text(&style, &links));
            }
        },
        Cmd::Unlink { repo } => {
            if !proxy.unlink(repo.trim()).await? {
                bail!("{repo} isn't linked");
            }
            if !json {
                println!("{} {repo}", style.dim("Unlinked:"));
            }
        }
        Cmd::Publish { id } => {
            let raw = proxy.publish(&id).await?;
            if json {
                return show_json(&raw);
            }
            let t: TaskView = serde_json::from_str(&raw)?;
            match &t.issue {
                Some(issue) => println!(
                    "{} {} is #{}",
                    style.dim("Already:"),
                    t.task.summary,
                    issue.number
                ),
                None => println!(
                    "{} {} (on the next pass)",
                    style.dim("Publishing:"),
                    t.task.summary
                ),
            }
        }
        Cmd::Projects { action: None } => {
            let facts = projects::gather(&proxy).await?;
            let log = facts.log.clone();
            let report = projects::build(facts);
            if json {
                return show_json(&serde_json::to_string(&report)?);
            }
            println!("{}", out::projects_text(&style, &report, zone));
            if let Some(line) = out::log_pointer(&style, &log, Utc::now(), zone) {
                println!("\n{line}");
            }
        }
        Cmd::Log(LogArgs { limit, repo, text })
        | Cmd::Projects {
            action: Some(ProjectsCmd::Log(LogArgs { limit, repo, text })),
        } => {
            // A row that is asked for by its number can be any the log keeps
            let limit = match text {
                Some(_) => GH_LOG_ALL,
                None => limit,
            };
            let raw = match proxy
                .link_log(repo.as_deref().map_or("", str::trim), limit)
                .await
            {
                Ok(raw) => raw,
                Err(e) if projects::is_unknown_method(&e) => bail!(projects::OLD_DAEMON),
                Err(e) => return Err(e.into()),
            };
            if let Some(id) = text {
                let rows: Vec<LogRow> = serde_json::from_str(&raw)?;
                let row = rows.iter().find(|r| r.id == id);
                let Some(old) = row.and_then(Replaced::of) else {
                    bail!("the log has no replaced notes or title in row {id}");
                };
                println!("{}", old.text);
                return Ok(());
            }
            if json {
                return show_json(&raw);
            }
            let rows: Vec<LogRow> = serde_json::from_str(&raw)?;
            let asked = repo.as_deref().map(str::trim).filter(|r| !r.is_empty());
            println!("{}", out::log_text(&style, &rows, zone, asked));
        }
        Cmd::Restore { row }
        | Cmd::Projects {
            action: Some(ProjectsCmd::Restore { row }),
        } => {
            let raw = match proxy.restore_notes(row).await {
                Ok(raw) => raw,
                Err(e) if projects::is_unknown_method(&e) => bail!(projects::NO_RESTORE),
                Err(e) => return Err(e.into()),
            };
            if json {
                return show_json(&raw);
            }
            let done: RestoredNotes = serde_json::from_str(&raw)?;
            println!("{}", out::restored_text(&style, &done));
        }
        Cmd::Open { id } => {
            let t: TaskView = serde_json::from_str(&proxy.get(&id).await?)?;
            // Not `?`: an unknown name here is the window's, not asstd's.
            if let Err(e) = asst_core::api::open_in_window(&conn, &t.href, None).await {
                let why = match &e {
                    zbus::Error::FDO(fdo)
                        if matches!(**fdo, zbus::fdo::Error::ServiceUnknown(_)) =>
                    {
                        "nothing on the bus starts it".to_string()
                    }
                    other => asst_core::api::reply_text(other).unwrap_or_else(|| other.to_string()),
                };
                bail!(
                    "the window didn't open: {why} (is asst-gtk installed, with its D-Bus service file?)"
                );
            }
        }
        Cmd::Rm { ids } => {
            for id in ids {
                let t: TaskView = serde_json::from_str(&proxy.get(&id).await?)?;
                proxy.delete(&id).await?;
                if !json {
                    println!("{} {}", style.dim("Deleted:"), t.task.summary);
                }
            }
        }

        Cmd::Dup { id } => {
            let raw = proxy.duplicate(&id).await?;
            if json {
                return show_json(&raw);
            }
            let t: TaskView = serde_json::from_str(&raw)?;
            println!(
                "{} {}",
                style.dim("Copied:"),
                out::task_line(&style, &t, now, true)
            );
        }

        Cmd::List { action } => match action {
            ListCmd::New { name, color } => {
                let spec = ListSpec {
                    name: name.join(" "),
                    color,
                };
                let raw = proxy.create_list(&serde_json::to_string(&spec)?).await?;
                if json {
                    return show_json(&raw);
                }
                let l: ListView = serde_json::from_str(&raw)?;
                println!("{} {}", style.dim("Created:"), l.name);
            }
            ListCmd::Rename { list, name } => {
                let change = ListChange {
                    name: Some(name.join(" ")),
                    ..ListChange::default()
                };
                let raw = proxy
                    .update_list(&list, &serde_json::to_string(&change)?)
                    .await?;
                if json {
                    return show_json(&raw);
                }
                let l: ListView = serde_json::from_str(&raw)?;
                println!("{} {}", style.dim("Renamed:"), l.name);
            }
            ListCmd::Color { list, color } => {
                let change = ListChange {
                    color: Some(color),
                    ..ListChange::default()
                };
                let raw = proxy
                    .update_list(&list, &serde_json::to_string(&change)?)
                    .await?;
                if json {
                    return show_json(&raw);
                }
                let l: ListView = serde_json::from_str(&raw)?;
                println!(
                    "{} {} is {}",
                    style.dim("Recolored:"),
                    l.name,
                    l.color.unwrap_or_default()
                );
            }
            ListCmd::Rm { list, yes } => {
                let lists: Vec<ListView> = serde_json::from_str(&proxy.lists().await?)?;
                let named: Vec<&ListView> = lists
                    .iter()
                    .filter(|l| l.href == list || l.name.eq_ignore_ascii_case(list.trim()))
                    .collect();
                let target = match named.as_slice() {
                    [one] => *one,
                    [] => bail!("no list is named {list:?} (give its full name)"),
                    _ => bail!(
                        "{} lists are named {list:?}; give its href (see `asst --json lists`)",
                        named.len()
                    ),
                };
                if !yes
                    && !confirm(&format!(
                        "Delete “{}” and all its tasks ({} open)? Nextcloud keeps it in its trash bin.",
                        target.name, target.open
                    ))?
                {
                    println!("Kept.");
                    return Ok(());
                }
                proxy.delete_list(&target.href).await?;
                if !json {
                    println!("{} {}", style.dim("Deleted:"), target.name);
                }
            }
        },

        Cmd::Settings {
            inbox,
            interval,
            snooze,
            alarm_at_due,
            alarm_before,
            follow_rename,
        } => {
            let change = SettingsChange {
                inbox: inbox.map(|i| Some(i).filter(|i| !i.eq_ignore_ascii_case("default"))),
                interval,
                snooze,
                alarm_at_due,
                alarm_before,
                follow_rename: follow_rename.map(FollowRename::from),
            };
            let raw = if change == SettingsChange::default() {
                proxy.settings().await?
            } else {
                proxy.set_settings(&serde_json::to_string(&change)?).await?
            };
            if json {
                return show_json(&raw);
            }
            let s: Settings = serde_json::from_str(&raw)?;
            let lists: Vec<ListView> = serde_json::from_str(&proxy.lists().await?)?;
            let inbox = match (s.inbox, lists.iter().find(|l| l.inbox)) {
                (Some(name), _) => name,
                (None, Some(l)) => format!("{} {}", l.name, style.dim("(default)")),
                (None, None) => style.dim("(default)"),
            };
            let row = |k: &str, v: String| println!("{k:<13} {v}");
            row("inbox", inbox);
            row("interval", format!("{} s", s.interval));
            let snooze: Vec<String> = s.snooze.iter().map(|m| fmt::minutes(*m)).collect();
            row("snooze", snooze.join(", "));
            row(
                "alarm-at-due",
                if s.alarm_at_due { "yes" } else { "no" }.into(),
            );
            row(
                "alarm-before",
                match s.alarm_before {
                    0 => "at the due time".into(),
                    m => format!("{} before", fmt::minutes(u64::from(m))),
                },
            );
            row("follow-rename", out::follow_rename_words(s.follow_rename));
        }

        Cmd::Lists => {
            let raw = proxy.lists().await?;
            if json {
                return show_json(&raw);
            }
            let lists: Vec<ListView> = serde_json::from_str(&raw)?;
            for l in lists {
                let mut line = format!("{:>4}  {}", l.open, l.name);
                if l.inbox {
                    line.push_str(&style.dim("  (inbox)"));
                }
                if !l.writable {
                    line.push_str(&style.dim("  (read-only)"));
                }
                println!("{line}");
            }
        }
        Cmd::Sync => {
            let raw = proxy.sync().await?;
            if json {
                return show_json(&raw);
            }
            let r: Report = serde_json::from_str(&raw)?;
            if !r.changed() {
                println!("Up to date.");
            } else {
                let mut parts = Vec::new();
                if r.pushed > 0 {
                    parts.push(format!("{} sent", r.pushed));
                }
                if r.fetched > 0 {
                    parts.push(format!("{} received", r.fetched));
                }
                if r.removed > 0 {
                    parts.push(format!("{} removed", r.removed));
                }
                if parts.is_empty() {
                    parts.push("lists updated".into());
                }
                println!("Synced: {}.", parts.join(", "));
            }
            for p in r.problems {
                eprintln!("{}", style.yellow(&p));
            }
        }
        Cmd::Status => {
            let raw = proxy.status().await?;
            if json {
                return show_json(&raw);
            }
            print_status(&style, &serde_json::from_str(&raw)?);
            // Links are an extra: a daemon that cannot list them still has a status
            if let Ok(raw) = proxy.links().await
                && let Ok(links) = serde_json::from_str::<Vec<LinkView>>(&raw)
                && let Some(line) = out::links_status(&style, &links)
            {
                println!("{line}");
            }
        }

        Cmd::Login {
            server,
            username,
            password_stdin,
            no_browser,
        } => {
            if let (Some(user), true) = (username, password_stdin) {
                let mut password = String::new();
                std::io::stdin().read_to_string(&mut password)?;
                let raw = proxy
                    .login_password(&server, &user, password.trim())
                    .await?;
                if json {
                    return show_json(&raw);
                }
                print_status(&style, &serde_json::from_str(&raw)?);
                return Ok(());
            }
            // Subscribe first: the answer can come before we'd be listening.
            let mut done = proxy.receive_login_done().await?;
            let url = proxy.login(&server).await?;
            if no_browser {
                println!("Open this to sign in:\n  {url}");
            } else {
                println!(
                    "Opening the sign-in page in your browser. If nothing opens, go to:\n  {url}"
                );
                let _ = std::process::Command::new("xdg-open")
                    .arg(&url)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            let signal = done
                .next()
                .await
                .ok_or_else(|| anyhow!("asstd went away during sign-in"))?;
            let args = signal.args()?;
            if !args.ok {
                bail!("sign-in failed: {}", args.message);
            }
            let status: StatusView = serde_json::from_str(&proxy.status().await?)?;
            print_status(&style, &status);
        }
        Cmd::Logout => {
            proxy.logout().await?;
            println!(
                "Signed out; the app password is gone from the keyring. Revoke it on the server under Settings → Security."
            );
        }
        Cmd::Bar => unreachable!("handled above"),
        Cmd::Track { .. } => unreachable!("handled above"),
        Cmd::Autostart { .. } => unreachable!("handled above"),
    }
    Ok(())
}

/// Ask on the terminal; anything but yes is no.
fn confirm(question: &str) -> anyhow::Result<bool> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        bail!("not asking without a terminal; pass --yes");
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// The link that already ties `repo` (GitHub names ignore case) to a list.
fn link_of_repo<'a>(links: &'a [LinkView], repo: &str) -> Option<&'a LinkView> {
    links.iter().find(|l| l.repo.eq_ignore_ascii_case(repo))
}

fn print_status(style: &Style, s: &StatusView) {
    match (&s.username, &s.server) {
        (Some(u), Some(server)) => println!("Signed in as {u} on {server}"),
        _ => println!("Not signed in. Run `asst login <server>`."),
    }
    let state = match s.state {
        SyncState::Idle => style.green("up to date"),
        SyncState::Syncing => "syncing".to_string(),
        SyncState::Offline => style.yellow("offline"),
        SyncState::Error => style.red("error"),
        SyncState::NoAccount => style.dim("no account"),
    };
    let last = s
        .last_sync
        .map(|t| format!(", last sync {}", out::ago(t)))
        .unwrap_or_default();
    println!("Sync: {state}{last}");
    if let Some(m) = &s.message {
        println!("  {}", style.dim(m));
    }
    if let Some(why) = &s.location {
        println!("Location reminders: {}", style.yellow(why));
    }
    if let Some(f) = s.recent_fault(chrono::Utc::now()) {
        let ended = style.yellow(&format!("ended by a fault {}", out::ago(f.at)));
        println!("asstd: {ended} (journalctl --user -u asstd)");
        println!("  {}", style.dim(&f.what));
    }
    if s.pending > 0 {
        println!(
            "{} change{} waiting to be sent",
            s.pending,
            if s.pending == 1 { "" } else { "s" }
        );
    }
}

/// `asst autostart`: the entry Preferences' Start at login writes, with no
/// daemon. A compositor line that starts asst counts as on and is reported,
/// never edited; `on` writes no entry beside it, as Preferences shows no
/// switch then.
fn autostart_run(state: Option<OnOff>, as_json: bool) -> anyhow::Result<()> {
    use asst_core::autostart;
    let compositor = autostart::started_by_compositor();
    let change = match state {
        Some(OnOff::On) => compositor.is_none().then_some(true),
        Some(OnOff::Off) => Some(false),
        None => None,
    };
    if let Some(on) = change {
        autostart::set(on)
            .with_context(|| format!("changing {}", autostart::tilde(&autostart::entry())))?;
    }
    let entry = autostart::entry_is_on().then(autostart::entry);
    let on = compositor.is_some() || entry.is_some();
    if as_json {
        let path = |p: &std::path::Path| p.display().to_string();
        let v = serde_json::json!({
            "on": on,
            "entry": entry.as_deref().map(path),
            "compositor": compositor.as_deref().map(path),
        });
        if Style::detect().is_terminal() {
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            println!("{v}");
        }
        return Ok(());
    }
    println!("Start at login: {}", if on { "on" } else { "off" });
    if let Some(config) = &compositor {
        let config = autostart::tilde(config);
        if state == Some(OnOff::Off) {
            println!("Still started by {config}; remove that line to stop it.");
        } else {
            println!("Started by {config}");
        }
    } else if on && !autostart::session_reads_autostart() {
        println!(
            "This session may not run autostart entries: start `{}` from its config.",
            autostart::COMMAND
        );
    }
    // Preferences greys its switch out in this state; here the entry is
    // the person's call, but they hear what it will do.
    if on && !asst_core::config::background_in_window() {
        println!(
            "“Run in background” is off in Preferences, so the window opens at login, not the tray."
        );
    }
    Ok(())
}

/// `asst track` talks to aw-server and SQLite directly: a batch tool, not
/// the daemon's D-Bus surface. asstd owns day-to-day task writes; this
/// replaces a day's actual blocks in one transaction. aw-server is the one
/// config.toml names, as for asstd; with ActivityWatch off there, every
/// subcommand refuses rather than report an empty day.
fn track_run(cmd: TrackCmd, as_json: bool) -> anyhow::Result<()> {
    let config = asst_core::config::Config::load()?;
    let client = track::AwClient::from_address(&config.activitywatch)?
        .ok_or_else(|| anyhow!("ActivityWatch is off in config.toml"))?;
    match cmd {
        TrackCmd::Ingest { date, dry_run } => {
            let date = date.unwrap_or_else(track::today);
            let report = track::collect_day(&client, &date)?;
            if dry_run {
                if as_json {
                    let spans: Vec<_> = report
                        .spans
                        .iter()
                        .map(|s| {
                            serde_json::json!({
                                "start": s.start.to_rfc3339(),
                                "end": s.end.to_rfc3339(),
                                "tag": s.tag,
                                "task_uid": s.task_uid,
                                "label": s.label,
                                "detail": s.detail,
                                "composition": s.composition,
                                "source": s.source,
                            })
                        })
                        .collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "date": report.date,
                            "focused_seconds": report.focused_seconds,
                            "tags": report.tags,
                            "spans": spans,
                        }))?
                    );
                } else {
                    println!(
                        "awq-style dry run {}  focused {:.1}h  {} spans",
                        report.date,
                        report.focused_seconds / 3600.0,
                        report.spans.len()
                    );
                    let mut tags: Vec<_> = report.tags.iter().collect();
                    tags.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(std::cmp::Ordering::Equal));
                    for (k, v) in tags.into_iter().take(20) {
                        println!("  {k:<40} {:.1}h", v / 3600.0);
                    }
                }
                return Ok(());
            }
            let (_, start, end) = track::day_window(&date)?;
            let start_dt = chrono::DateTime::parse_from_rfc3339(&start)?.with_timezone(&Utc);
            let end_dt = chrono::DateTime::parse_from_rfc3339(&end)?.with_timezone(&Utc);
            let zone = asst_core::time::local_zone();
            let mut store = Store::open(&asst_core::config::state_dir().join("asst.db"), zone)?;
            track::purge_legacy_import(&store)?;
            let n = track::ingest_spans(&mut store, start_dt, end_dt, &report.spans)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "date": report.date,
                        "ingested": n,
                        "focused_seconds": report.focused_seconds,
                        "tags": report.tags,
                    }))?
                );
            } else {
                println!(
                    "ingested {n} blocks for {}  focused {:.1}h",
                    report.date,
                    report.focused_seconds / 3600.0
                );
            }
            Ok(())
        }
        TrackCmd::Tags { date } => {
            let date = date.unwrap_or_else(track::today);
            let report = track::collect_day(&client, &date)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report.tags)?);
            } else {
                let mut tags: Vec<_> = report.tags.iter().collect();
                tags.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(std::cmp::Ordering::Equal));
                for (k, v) in tags {
                    println!("{k:<40} {:.1}h", v / 3600.0);
                }
            }
            Ok(())
        }
        TrackCmd::Suggest { date } => {
            let date = date.unwrap_or_else(track::today);
            let report = track::collect_day(&client, &date)?;
            print!("{}", track::suggest_rules(&report.spans));
            Ok(())
        }
        TrackCmd::Report { to, days } => {
            let end = to.unwrap_or_else(track::today);
            let end_d: chrono::NaiveDate = end.parse()?;
            let mut collected: Vec<(String, track::IngestReport)> = Vec::new();
            for i in 0..days {
                let d = end_d - chrono::Duration::days(i64::from(days) - 1 - i64::from(i));
                let ds = d.to_string();
                match track::collect_day(&client, &ds) {
                    Ok(r) => collected.push((ds, r)),
                    Err(e) => eprintln!("asst track report {ds}: {e}"),
                }
            }
            let lines = track::build_report(&collected);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&lines)?);
                return Ok(());
            }
            let mut week: BTreeMap<String, f64> = BTreeMap::new();
            for l in &lines {
                for (k, v) in &l.projects {
                    *week.entry(k.clone()).or_default() += v;
                }
            }
            println!(
                "asst track report  {} .. {}  {} days",
                lines.first().map(|l| l.date.as_str()).unwrap_or("-"),
                lines.last().map(|l| l.date.as_str()).unwrap_or("-"),
                lines.len()
            );
            let focused: f64 = lines.iter().map(|l| l.focused_hours).sum();
            println!("  at desk (not-afk)  {focused:.1}h");
            println!("\nprojects (fractional, minutes):");
            let mut week: Vec<_> = week.into_iter().collect();
            week.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            for (k, v) in week.into_iter().take(15) {
                println!("  {k:<24} {v:6.0}m  {:4.1}h", v / 60.0);
            }
            println!("\nday by day:");
            for l in &lines {
                println!(
                    "  {}  {:>4.1}h  {} switches ({} thrash <2m)",
                    l.date, l.focused_hours, l.switches, l.thrash
                );
                for s in l.stretches.iter().take(3) {
                    if s.minutes < 15.0 {
                        continue;
                    }
                    let name = s.detail.as_deref().unwrap_or(&s.tag);
                    let comp = s
                        .composition
                        .as_deref()
                        .map(|c| format!("  [{c}]"))
                        .unwrap_or_default();
                    println!(
                        "      {:>5.0}m  {}{}",
                        s.minutes,
                        if s.tag == "untagged" {
                            name.to_string()
                        } else {
                            format!("{} · {}", s.tag, name)
                        },
                        comp
                    );
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(repo: &str, name: &str) -> LinkView {
        LinkView {
            repo: repo.into(),
            list: format!("/cal/{name}/"),
            name: name.into(),
            ..LinkView::default()
        }
    }

    #[test]
    fn a_linked_repo_keeps_its_list_whatever_it_is_called() {
        // The repo was renamed, the list was not: the name would not find it
        let links = [
            link("jaehho/lab", "champalimaud"),
            link("jaehho/dash", "dash"),
        ];
        assert_eq!(link_of_repo(&links, "jaehho/lab"), Some(&links[0]));
        assert_eq!(link_of_repo(&links, "Jaehho/Dash"), Some(&links[1]));
        assert_eq!(link_of_repo(&links, "jaehho/other"), None);
        assert_eq!(link_of_repo(&[], "jaehho/lab"), None);
    }

    #[test]
    fn a_list_follows_its_repo_or_not_and_there_is_no_third_word() {
        let change = |word: &str| {
            let cli = Cli::try_parse_from(["asst", "settings", "--follow-rename", word]).ok()?;
            match cli.command {
                Some(Cmd::Settings { follow_rename, .. }) => follow_rename.map(FollowRename::from),
                _ => None,
            }
        };
        assert_eq!(change("list"), Some(FollowRename::List));
        assert_eq!(change("off"), Some(FollowRename::Off));
        assert_eq!(change("on"), None);
        assert_eq!(change("yes"), None);
        // Left out, the setting is left alone
        let cli = Cli::try_parse_from(["asst", "settings", "--interval", "300"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Cmd::Settings {
                follow_rename: None,
                ..
            })
        ));
    }

    /// `asst projects` reads and proposes. It reaches the database only
    /// through `Store::label_totals` (read-only, migrating nothing), writes
    /// no file, and names nothing that deletes or links.
    #[test]
    fn the_report_names_nothing_that_changes_anything() {
        let text = include_str!("projects.rs");
        let code = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
        assert!(code.len() > 1000, "the code was found");
        for word in [
            "delete_list",
            "gh_unlink",
            "remove_list",
            "DELETE FROM",
            "Store::open",
            "fs::write",
            "File::create",
            ".link(",
            ".unlink(",
        ] {
            assert!(!code.contains(word), "projects.rs names {word}");
        }
    }

    /// Every call another program makes (`contract/consumers.json`) still
    /// parses: a renamed command or flag fails here, not in dash or lab.
    #[test]
    fn every_consumer_call_still_parses() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contract/consumers.json");
        let consumers: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        for (who, c) in consumers.as_object().unwrap() {
            let calls = c["calls"].as_array().unwrap();
            assert!(!calls.is_empty(), "{who} makes no call");
            for call in calls {
                let argv: Vec<&str> = std::iter::once("asst")
                    .chain(call.as_array().unwrap().iter().map(|a| a.as_str().unwrap()))
                    .collect();
                if let Err(e) = Cli::try_parse_from(&argv) {
                    panic!(
                        "{who} calls `{}`, which asst no longer takes:\n{e}",
                        argv.join(" ")
                    );
                }
            }
        }
    }
}
