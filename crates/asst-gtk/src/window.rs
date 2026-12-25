//! The window: the sidebar, and a view's tasks, one of them open in place.
//! What it shows comes from asstd, and every change goes back to it over
//! D-Bus.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;
use std::pin::pin;
use std::rc::Rc;
use std::time::{Duration, Instant};

use asst_core::api::{
    Added, Change, LinkView, ListChange, ListSpec, ListView, RESTART_GRACE, ReplacedText,
    RestoredNotes, Settings, SettingsChange, StatusView, SyncState, TaskView, query,
};
use asst_core::fmt;
use asst_core::github::plain_lines;
use asst_core::store::{Query, StoreError, TextField, View};
use asst_core::time::When;
use chrono::{DateTime, Duration as Days, NaiveDate, Timelike, Utc};
use chrono_tz::Tz;
use futures_util::StreamExt;
use futures_util::future::join_all;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk, gio, glib};
use relm4::{Component, ComponentParts, ComponentSender, RelmApp, adw};
use tokio::time::timeout;

use crate::addcard::{AddCard, Sent, Target};
use crate::content::{self, Opts};
use crate::editor::{Editor, TypedEdit, put_typed};
use crate::model::{self, Counts, Data, LinkEdit, Nav, Quadrant, Sort, ViewOpts};
use crate::motion;
use crate::pickers::{self, DateOpts};
use crate::prefs::{PrefPatch, Prefs};
use crate::sidebar::{self, Reach, Sidebar};
use crate::tray::{self, Tray};
use crate::ui::{self, Item};
use crate::{client, daygrid, dialogs, find, plan, settings};

pub type Tx = relm4::Sender<Msg>;

/// How long a repeating task's new date stays lit (`.due-chip.rolled`).
const ROLLED_MS: u32 = 1200;
/// A keyboard or wheel zoom gliding to its target.
const GLIDE_MS: u32 = 260;

/// Seconds an Undo for a change to the sidebar stays on screen: long enough
/// to read where the view can be added back.
const UNDO_SECS: u32 = 6;

/// How long quitting waits for asstd to answer what was sent.
pub const QUIT_WAIT: Duration = Duration::from_secs(5);
/// How long it then takes to send what was still in line, no answers awaited.
pub const LEAVE_WAIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Window,
    /// In the tray, with no window, as login does.
    Background,
    /// Started by the bus for an action, such as opening a task from a
    /// reminder: the action shows the window.
    Service,
}

pub fn run(start: Start) {
    let app = RelmApp::new(crate::devel::app_id())
        .with_args(Vec::new())
        .visible_on_activate(false);
    let gapp = relm4::main_application();
    // Starting asst again shows the window it already has, except from a
    // login script, which shouldn't open one. (Registering to find out
    // would start the app before relm4 is listening for it.)
    if start == Start::Background && running(crate::devel::app_id()) {
        return;
    }
    if start == Start::Service {
        gapp.set_flags(gapp.flags() | gio::ApplicationFlags::IS_SERVICE);
    }
    // Without the tray to come back from, starting hidden would leave no way in.
    let quiet = Cell::new(start == Start::Background && Prefs::load().background);
    gapp.connect_activate(move |app| {
        if quiet.replace(false) {
            return;
        }
        if let Some(window) = app
            .windows()
            .into_iter()
            .find(|w| w.is::<adw::ApplicationWindow>())
        {
            window.present();
        }
    });
    relm4::set_global_css(crate::CSS);
    app.run::<Window>(());
}

/// `asst-gtk add`: activate `add-task` in the asst that is running, or in
/// the one the bus starts. A launcher never becomes the app itself, and
/// registering it fails when there is neither. GTK takes the compositor's
/// activation token out of the environment and sends it along, so the window
/// may take focus.
pub fn show_add_card() -> glib::ExitCode {
    let app = gtk::Application::new(
        Some(crate::devel::app_id()),
        gio::ApplicationFlags::IS_LAUNCHER,
    );
    // Handled here, the run ends without the plain activation it would send.
    app.connect_handle_local_options(|app, _| {
        ControlFlow::Break(match app.register(None::<&gio::Cancellable>) {
            Ok(()) if !app.is_remote() => {
                eprintln!("asst-gtk: add: no session bus");
                glib::ExitCode::FAILURE
            }
            Ok(()) => {
                app.activate_action("add-task", None);
                glib::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("asst-gtk: add: {e}");
                glib::ExitCode::FAILURE
            }
        })
    });
    app.run_with_args::<&str>(&[])
}

/// Whether an instance owns the app's name on the session bus.
fn running(app_id: &str) -> bool {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>) else {
        return false;
    };
    bus.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        Some(&(app_id,).to_variant()),
        Some(glib::VariantTy::new("(b)").expect("valid type")),
        gio::DBusCallFlags::NONE,
        2000,
        None::<&gio::Cancellable>,
    )
    .ok()
    .and_then(|reply| reply.get::<(bool,)>())
    .is_some_and(|(owned,)| owned)
}

#[derive(Debug, Clone)]
pub enum Batch {
    Complete,
    Delete,
    Priority(u8),
    Date(NaiveDate),
    Move(String),
    Copy,
}

/// What a list made on the spot is for.
#[derive(Debug, Clone)]
pub enum Then {
    /// The add card's list.
    AddCard,
    /// Where this task goes.
    Move(String),
}

#[derive(Debug)]
pub enum Msg {
    Navigate(Nav),
    /// Step the Day view by whole days (−1 yesterday, +1 tomorrow).
    DayStep(i32),
    /// Day shows the week around its day (true), or the one day.
    DayWeek(bool),
    /// Open this day in Day, from a date in the week.
    DayOpen(chrono::NaiveDate),
    /// Change the day-grid zoom (pixels per hour). `hold` pins a minute at
    /// a y from the top of the viewport so the view does not jump.
    Zoom(f64, Option<(f64, f64)>),
    /// A frame of an animated zoom: record the scale, rebuild nothing.
    ZoomQuiet(f64),
    /// Zoom by a factor (Ctrl+scroll, Ctrl+= / Ctrl+-).
    ZoomBy(f64, Option<(f64, f64)>),
    ToggleSidebar,
    Refresh,
    Tick,
    Focused,
    SyncNow,
    /// A row was clicked or got Enter.
    Activate(String),
    /// Open a task in place.
    Open(String),
    /// Close it, folding the card back to a row first.
    CloseEditor,
    /// The card has folded: the row can take its place.
    Folded(String),
    /// A row's checkbox.
    Check(String, bool),
    CompleteNow(String, u64),
    Complete(String),
    Reopen(String),
    Edit(String, Box<Change>),
    /// The title or notes typed in the open task.
    Typed(Box<TypedEdit>),
    /// Put back the words elsewhere that a typed edit replaced.
    TakeBack(Box<TypedEdit>),
    /// Put back words that asstd's log keeps.
    Restore(ReplacedText),
    EditMany(Vec<(String, Change)>),
    /// New custom-order numbers after a drag.
    Reorder(Vec<(String, i64)>),
    Delete(String),
    Undelete(String),
    /// The undo toast is gone: delete for real unless undone.
    DeleteNow(String),
    Duplicate(String),
    Copy(String),
    Move(String, String),
    /// Open a picker from the menu of the task with this href, or this
    /// UID once a move has changed its href, from the task as it is now, on
    /// its row (the menu's anchor, or the row that shows it by then) at a
    /// point.
    Pick(
        (String, String),
        crate::row::Picker,
        glib::SendWeakRef<gtk::Widget>,
        gdk::Rectangle,
    ),
    DropTask(String, Nav),
    /// Dropped on a matrix box: move priority and due so it lands there.
    DropQuadrant(String, Quadrant),
    /// Place or move a day-plan slot: href, start minutes, duration minutes.
    PlanSet(String, u32, u32),
    /// A keyboard nudge of a placed slot, same arguments. It says nothing:
    /// the block moves where it is watched, and the opposite arrow takes
    /// it back.
    PlanNudge(String, u32, u32),
    /// Take a task off the day plan.
    PlanUnplace(String),
    /// Undo a plan change: restore this slot on `date`, or take the task
    /// off when there was none. Carries what the toast is holding.
    PlanUndo(String, chrono::NaiveDate, Option<(u32, u32)>),
    /// The Day view's button: this day's unfinished blocks to the next day.
    PlanCarry,
    /// Fold the tray's No date section open or shut.
    ToggleNoDate,
    /// The keyboard came to this task's row (Tab, a click): the cursor goes
    /// there, so the keys that act on the cursor task act on what has the
    /// focus.
    CursorTo(String),
    /// Take a carry back.
    PlanUncarry(model::Carried),
    /// A new task, and whether the add card was left with it typed.
    Add(Box<Sent>, bool),
    ShowAdd(Option<Target>),
    HideAdd,
    /// The add card has folded away.
    AddFolded,
    SelectMode(bool),
    SelectToggle(String),
    Batch(Batch),
    SetViewOpts(ViewOpts),
    NewList,
    /// Take back a task added by leaving the add card.
    Unadd(String),
    /// Run the work command in the checkout of the task's issue's repo.
    StartWork(String),
    /// Open an issue for a task kept off its list's public repo.
    Publish(String),
    /// A link, in the browser.
    OpenUrl(String),
    /// A list made from a picker that found none by that name, and what
    /// to do with it once it exists.
    MakeList(String, Then),
    EditList(String),
    /// href (none for a new list), name, color, icon, and the change to its
    /// GitHub tie
    SaveList(Option<String>, String, String, Option<String>, LinkEdit),
    AskDeleteList(String),
    DeleteList(String),
    /// A list's completed tasks, or every list's: ask first.
    AskDeleteCompleted(Option<String>),
    DeleteCompleted(Option<String>),
    /// Lists dragged into a new order (hrefs, top to bottom): the ones on
    /// show trade the places they held, the others keep theirs.
    ReorderLists(Vec<String>),
    /// Sort A-Z, once; the Undo is `SetListOrder`.
    SortLists,
    /// Put back an order as it was saved, and whether it was by name.
    SetListOrder(Vec<String>, bool),
    /// Put a list away, or bring it back.
    Archive(String, bool),
    /// New tasks go to this list from now on (`config.toml`'s `inbox`).
    UseAsInbox(String),
    /// A list's open tasks to the clipboard, as Markdown.
    CopyList(String),
    /// A task's iCalendar object, to a file.
    SaveIcs(String),
    /// Search Nominatim for a place for a location reminder.
    PlaceSearch(String),
    /// Ctrl+V: a task from the clipboard's text.
    Paste,
    /// The add card with this text in it.
    AddText(String),
    /// Show the window at a task: the `open-task` action, as a reminder's
    /// notification sends it.
    OpenTask(String),
    /// Show the window with the add card open: the `add-task` action. A card
    /// already open keeps what is in it.
    AddTask,
    /// Show the window at a day in the Day view: the `open-day` action, as
    /// an event's reminder sends it.
    OpenDay(chrono::NaiveDate),
    /// The chooser for when to ring a task's reminder again: the
    /// `snooze-task` action, from a notification's Snooze….
    SnoozePrompt(String),
    /// Light or dark changed.
    ThemeChanged,
    QuickFind,
    /// Go to where a task lives and open it.
    Reveal(String),
    Preferences,
    Shortcuts,
    About,
    /// One preference changed in the dialog (see `PrefPatch`).
    PatchPrefs(PrefPatch),
    /// Take a view out of the sidebar.
    HideView(Nav),
    /// Put a view in the sidebar, at the place given (clamped) else last.
    ShowView(Nav, Option<usize>),
    /// A tile earlier (negative) or later in the sidebar.
    MoveView(Nav, i32),
    /// Back to the default sidebar.
    ResetSidebar,
    /// The sidebar as it was, as saved (`None`: the default): the Undo of
    /// the migration to Inbox and Day, and of a reset.
    RestoreSidebar(Option<Vec<String>>),
    /// The saved sidebar, replaced on load by Inbox and Day (see
    /// `Prefs::migrated_from`), now that there is a window to say so in.
    SidebarMigrated(Vec<String>),
    SetSettings(Box<SettingsChange>),
    SignIn(String),
    SignOut,
    CancelSignIn,
    /// A popover closed or typing left the editor: a rebuild held back for
    /// it can happen now.
    Resume,
    Key(Key),
    /// The window's close button, Ctrl+W or the compositor: into the tray
    /// when running in the background, otherwise quit.
    CloseWindow,
    /// Send what is waiting (typing, checks and deletes held for undo), then
    /// quit.
    Quit,
    /// The typing is on its way: send the rest and go.
    QuitSent,
    ShowWindow,
    /// A click on the tray icon: show the window, or put it away.
    TrayClick,
    /// A scripted click or key, in development builds.
    Drive(String),
    /// Write the machine-readable state dump (devel `dump`), to `path`.
    /// Empty path prints it on the log.
    Dump(String),
}

#[derive(Debug, Clone, Copy)]
pub enum Key {
    Down,
    Up,
    First,
    Last,
    Open,
    Toggle,
    Add,
    Find,
    /// `d`, pressed twice as vim has it.
    Delete,
    /// The Delete key: deliberate on its own, with Undo a toast away.
    Remove,
    /// Put the cursor task on the day plan: at its own time, else the first
    /// free slot.
    PlanPlace,
    /// Nudge the focused block's start by ±15 minutes.
    PlanNudge(i32),
    /// The Up (-1) or Down (1) arrow: steps the cursor like `k` and `j`,
    /// except in Day on a task with a slot, which it nudges.
    Arrow(i32),
    /// Zoom the day grid in or out (Ctrl+= / Ctrl+-).
    ZoomIn,
    ZoomOut,
    Priority(u8),
    Today,
    Tomorrow,
    NextWeek,
    /// Go `i32` places (1 or -1) on in the walk, wrapping: `[ ]` through the
    /// tiles, `{ }` through the lists, Ctrl+PgUp/PgDn through both.
    Step(Walk, i32),
    Sync,
    Select,
    Escape,
    /// Move the keyboard among the sidebar's tiles and rows (`j`, `k`, the
    /// arrows, `g`, `G`), while it is in the sidebar.
    Reach(Reach),
    /// Esc in the sidebar: back to the task column.
    ToColumn,
    NewList,
    Shortcuts,
    Preferences,
    Sidebar,
    Close,
    Quit,
    Paste,
    Go(Nav0),
}

#[derive(Debug, Clone, Copy)]
pub enum Nav0 {
    Inbox,
    Today,
    Scheduled,
    /// The Nth shown tile (Alt+N), counting from 0.
    Tile(usize),
    /// The Nth shown list (Ctrl+N), counting from 0.
    List(usize),
}

/// What a step key goes through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Walk {
    Tiles,
    Lists,
    /// The tiles, then the lists.
    Both,
}

pub struct Loaded {
    lists: Vec<ListView>,
    open: Vec<TaskView>,
    status: StatusView,
    links: Vec<LinkView>,
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Loaded({} lists, {} open)",
            self.lists.len(),
            self.open.len()
        )
    }
}

#[derive(Debug)]
pub enum Cmd {
    Loaded(u64, client::Result<Loaded>),
    CompletedLoaded(u64, client::Result<Vec<TaskView>>),
    /// Tracked blocks for the Day view.
    BlocksLoaded(u64, client::Result<Vec<asst_core::api::BlockView>>),
    /// Calendar events on a day, for the Day view.
    EventsLoaded(
        u64,
        chrono::NaiveDate,
        client::Result<Vec<asst_core::api::EventView>>,
    ),
    Changed,
    /// timedated says the machine's time zone changed.
    Zone,
    Status(StatusView),
    LoginDone(bool, String),
    LoginUrl(client::Result<String>),
    Settings(client::Result<Settings>),
    /// The daemon's settings for Preferences, which opens with them.
    Preferences(client::Result<Settings>),
    /// The daemon refused a change to its settings: why, and the settings
    /// it has.
    Refused(String, Option<Settings>),
    Toast(client::Result<String>),
    /// asstd's answer to `Msg::Typed`.
    Typed(Box<TypedEdit>, client::Result<()>),
    /// A sync replaced a text that was changed elsewhere.
    Replaced(ReplacedText),
    /// The task it is in, `None` when there is none any more.
    ReplacedIn(ReplacedText, client::Result<Option<Box<TaskView>>>),
    /// asstd's answer to `Msg::Restore`, with what `times_sent` was then.
    Restored(ReplacedText, u32, client::Result<Box<RestoredNotes>>),
    /// asstd's answer to a task's delete, with its href.
    Deleted(String, client::Result<()>),
    /// A list was deleted on the server: its href, and what to say.
    ListDeleted(String, client::Result<String>),
    Completed(String, client::Result<TaskView>),
    /// Whether it was added by leaving the add card, which says so.
    Added(bool, Box<Sent>, client::Result<Added>),
    Opened(client::Result<TaskView>),
    /// The icon a list just made is to have, and the list.
    /// A task the snooze chooser is for, as the daemon has it, and the
    /// lengths of the Snooze buttons it has now.
    SnoozeAsk(String, client::Result<TaskView>, Option<Vec<u64>>),
    /// The new list's icon, the list, and what became of its GitHub tie
    /// (a sentence to toast, or why not).
    ListSaved(
        Option<String>,
        client::Result<ListView>,
        client::Result<String>,
    ),
    /// The add card's.
    ListMade(client::Result<ListView>),
    /// A new list and the task moved into it.
    MovedToNew(client::Result<(ListView, client::Result<TaskView>)>),
    /// A task's iCalendar object, to save.
    Ics(String, client::Result<String>),
    /// Places found for a location reminder's search.
    Places(Result<Vec<asst_core::nominatim::Place>, String>),
    Closed,
}

/// Where the keyboard goes after the next rebuild of the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refocus {
    /// Where it was.
    Keep,
    /// The cursor's row.
    Row,
    /// The title of the task open in place.
    Editor,
    /// The column and none of its rows: the open task's card went away without
    /// him, and the letters he was typing are for no other task (#88).
    Column,
}

/// The last build of the view, in the terms animations compare against.
#[derive(Debug, Default)]
struct Built {
    /// `Nav::key`; none before the first build with data.
    nav: Option<String>,
    completing: HashSet<String>,
    adding: bool,
    selecting: bool,
    /// A task was open in place: the other rows were dimmed.
    editing: bool,
}

/// A checked task on its way out.
#[derive(Debug, Clone)]
enum Completing {
    /// Struck through, waiting out the moment to undo.
    Waiting(u64),
    /// Sent; shown checked until the daemon's data moves on. Holds the due
    /// date it had, to notice a repeating task moving to its next one.
    Sent(Option<When>),
}

pub struct Window {
    nav: Nav,
    /// Tracked blocks for the Day view.
    blocks: Vec<asst_core::api::BlockView>,
    /// Calendar events by the day they were asked for. A day not loaded
    /// yet draws none until its events arrive; one asked for again keeps
    /// its last events until the new ones replace them.
    events: HashMap<chrono::NaiveDate, Vec<asst_core::api::EventView>>,
    /// Which local day the Day view shows. Tracked blocks and plan slots
    /// both follow this cursor; slots are keyed by date, so this is just
    /// the day the grid is looking at.
    day_day: chrono::NaiveDate,
    /// The date the window last took for today (`follow_today`).
    today: chrono::NaiveDate,
    /// The Day tray's No date section is unfolded. Not kept: it starts shut.
    no_date_open: bool,
    /// Minute pinned at a viewport y across the next zoom rebuild.
    lists: Vec<ListView>,
    open: Vec<TaskView>,
    completed: Option<Vec<TaskView>>,
    status: Option<StatusView>,
    /// The lists tied to GitHub repos, and how the last pass went.
    links: Vec<LinkView>,
    settings: Option<Settings>,
    error: Option<String>,
    loaded: bool,
    prefs: Prefs,
    zone: Tz,
    cursor: Option<String>,
    /// With no cursor: how many rows stand before the place it had, where `j`
    /// and `k` go on from.
    gap: Option<usize>,
    /// The task open in place.
    editing: Option<String>,
    /// Grow the editor into its card once the next rebuild has placed it.
    expand: bool,
    /// The open task's card is folding; its row comes back after.
    folding: Option<String>,
    refocus: Refocus,
    /// The focus was on the column itself when another page took its place.
    left_column: bool,
    adding: Option<Target>,
    /// The add card is folding away.
    add_folding: bool,
    /// `add-task` came while the tasks were not on screen: the card opens
    /// with them.
    add_once_loaded: bool,
    select_mode: bool,
    selected: HashSet<String>,
    completing: HashMap<String, Completing>,
    /// Repeating tasks checked and moved on to their next date, whose date
    /// lights up in the next build.
    rolled: HashSet<String>,
    /// What the view was last built with, to tell what is new in the next.
    built: Built,
    /// Rebuilds for the daemon's news wait until then, so rows opening or
    /// folding finish on the widgets they started on.
    settle_until: Option<Instant>,
    serial: u64,
    /// Deleted tasks, each with the Undo toast its delete waits for, if any.
    hidden: HashMap<String, Option<adw::Toast>>,
    /// Lost texts of tasks in `hidden`, offered once the delete is undone.
    under_delete: Vec<ReplacedText>,
    /// How often a typed text was sent, by the task's UID and the field.
    sent: HashMap<(String, TextField), u32>,
    load_generation: u64,
    completed_generation: u64,
    blocks_generation: u64,
    dirty: bool,
    shown: u64,
    /// The parts of the view key at the last rebuild, and which of them
    /// moved to cause it (`dump` reports it; "forced" when none did).
    key_parts: Vec<(&'static str, u64)>,
    /// The tracked blocks and the clock as last drawn on the Day grid,
    /// which takes both in place.
    shown_tracked: u64,
    shown_clock: u64,
    rebuilt_for: String,
    pending_d: Option<Instant>,
    /// The toast for the last change to the window's own state (plan,
    /// sidebar, archive), on screen or waiting, which the next one replaces.
    edit_toast: Option<adw::Toast>,
    /// Quitting, once what was sent is answered.
    leaving: bool,
    last_focus_sync: Option<Instant>,
    signing_in: Option<String>,
    sign_in_error: Option<String>,
}

pub struct SignIn {
    entry: gtk::Entry,
    button: gtk::Button,
    waiting: gtk::Box,
    again: gtk::LinkButton,
    error: gtk::Label,
}

pub struct Widgets {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    /// How many toasts are up, or waiting to be, that only a press ends.
    staying: Rc<Cell<usize>>,
    /// The words that those toasts offer back.
    offered: Rc<RefCell<Vec<Lost>>>,
    outer: adw::OverlaySplitView,
    sidebar: Rc<Sidebar>,
    header_title: gtk::Label,
    stack: gtk::Stack,
    /// The task column's scroller. Entering a view, and leaving the add
    /// card, put the keyboard here: on the column but on no button in it,
    /// as the first focusable child (Day's Carry, say) would take Space
    /// and Enter.
    scroller: gtk::ScrolledWindow,
    clamp: adw::Clamp,
    rows: Vec<(String, gtk::Widget)>,
    editor: Rc<Editor>,
    /// The daemon's status for what counts the time since a sync as it
    /// passes: Preferences and the sync button's tooltip.
    status: Rc<RefCell<Option<StatusView>>>,
    add_card: Rc<AddCard>,
    select_revealer: gtk::Revealer,
    select_label: gtk::Label,
    error_page: adw::StatusPage,
    signin: SignIn,
    view_button: gtk::MenuButton,
    more_button: gtk::MenuButton,
    /// Up while running in the background.
    tray: Option<Rc<Tray>>,
    /// The Preferences dialog last opened, to say in it what the daemon
    /// refused.
    preferences: Option<settings::Open>,
    /// Set once what was waiting has been sent, so the window can go.
    quitting: Rc<Cell<bool>>,
}

/// Whether a click on `target` is on nothing in particular: not a row, a
/// button, a field, a scrollbar or a popover.
fn on_background(target: &gtk::Widget) -> bool {
    ![
        gtk::ListBoxRow::static_type(),
        gtk::Button::static_type(),
        gtk::Text::static_type(),
        gtk::TextView::static_type(),
        gtk::Scrollbar::static_type(),
        gtk::Popover::static_type(),
    ]
    .into_iter()
    .any(|t| target.ancestor(t).is_some())
}

/// An entry row (by its title) or an entry (by its placeholder) whose
/// words contain `title`, lowercase.
fn entry_titled(x: &gtk::Widget, title: &str) -> bool {
    x.downcast_ref::<adw::EntryRow>()
        .is_some_and(|r| r.title().to_lowercase().contains(title))
        || x.downcast_ref::<gtk::Entry>().is_some_and(|e| {
            e.placeholder_text()
                .is_some_and(|p| p.to_lowercase().contains(title))
        })
}

/// A button's words, lowercase: its label, or the labels inside it.
fn button_words(b: &gtk::Button) -> String {
    if let Some(l) = b.label() {
        return l.to_lowercase();
    }
    let mut words = String::new();
    let mut stack: Vec<gtk::Widget> = b.child().into_iter().collect();
    while let Some(w) = stack.pop() {
        if let Some(l) = w.downcast_ref::<gtk::Label>() {
            words.push_str(&l.text().to_lowercase());
            words.push(' ');
        }
        let mut child = w.last_child();
        while let Some(c) = child {
            child = c.prev_sibling();
            stack.push(c);
        }
    }
    words
}

/// The first widget under the open dialog, a window of its own like the
/// snooze chooser, or else the window (breadth first), that `want` likes,
/// for scripted checks.
fn dialog_widget(w: &Widgets, want: impl Fn(&gtk::Widget) -> bool) -> Option<gtk::Widget> {
    let main: gtk::Widget = w.window.clone().upcast();
    let mut queue: std::collections::VecDeque<gtk::Widget> = w
        .window
        .visible_dialog()
        .map(|d| d.upcast())
        .into_iter()
        .chain(
            gtk::Window::list_toplevels()
                .into_iter()
                .filter(|t| *t != main && t.is_visible()),
        )
        // The window itself, last: its own buttons (Carry, …).
        .chain(Some(main.clone()))
        .collect();
    while let Some(widget) = queue.pop_front() {
        if want(&widget) {
            return Some(widget);
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            queue.push_back(c);
        }
    }
    None
}

/// The widget under `root` with this name, to give the keyboard back to a
/// button that a rebuild replaced.
fn named(root: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
    ui::descendant(root, |w| w.widget_name() == name)
}

fn toast(w: &Widgets, text: &str) {
    add_toast(
        w,
        adw::Toast::builder()
            .title(glib::markup_escape_text(text))
            .timeout(3)
            .build(),
    );
}

/// A toast that is there until it is dismissed or its button is pressed.
/// Not over a held delete's toast, whose delete goes out only as it ends.
fn stay(
    w: &Widgets,
    delete_held: bool,
    text: &str,
    button: &str,
    act: impl Fn() + 'static,
) -> adw::Toast {
    let toast = adw::Toast::builder()
        .title(glib::markup_escape_text(text))
        .button_label(button)
        .timeout(0)
        .build();
    toast.connect_button_clicked(move |_| act());
    let staying = w.staying.clone();
    toast.connect_dismissed(move |_| staying.set(staying.get() - 1));
    if delete_held {
        w.toasts.add_toast(toast.clone());
    } else {
        add_toast(w, toast.clone());
    }
    w.staying.set(w.staying.get() + 1);
    toast
}

/// Words that a task's title or notes had elsewhere, and lost to those from
/// here.
#[derive(Debug, Clone, PartialEq)]
struct Lost {
    uid: String,
    field: TextField,
    words: String,
}

impl Lost {
    /// A card trims the text that asstd keeps whole.
    fn new(uid: &str, field: TextField, text: &str) -> Lost {
        Lost {
            uid: uid.into(),
            field,
            words: plain_lines(text).trim().into(),
        }
    }
}

/// Offer lost words back for `task` (its title). The open card and asstd can
/// both report the same ones, and one toast is enough.
fn offer(w: &Widgets, delete_held: bool, lost: Lost, task: Option<&str>, act: impl Fn() + 'static) {
    if w.offered.borrow().contains(&lost) {
        return;
    }
    let said = match (lost.field, task) {
        (TextField::Title, _) => format!(
            "The title also changed elsewhere, to {}",
            quoted(&lost.words)
        ),
        (TextField::Notes, Some(task)) => {
            format!("The notes of {} also changed elsewhere", quoted(task))
        }
        (TextField::Notes, None) => "The notes also changed elsewhere".into(),
    };
    let toast = stay(w, delete_held, &said, "Use the Other", act);
    w.offered.borrow_mut().push(lost.clone());
    let offered = w.offered.clone();
    toast.connect_dismissed(move |_| offered.borrow_mut().retain(|o| *o != lost));
}

/// That the title, if it was one, or the notes are the others now.
fn taken(w: &Widgets, title: Option<&str>, undo: impl Fn() + 'static) {
    let said = match title {
        Some(title) => format!("Title changed to {}", quoted(title)),
        None => "Notes changed".into(),
    };
    let toast = adw::Toast::builder()
        .title(glib::markup_escape_text(&said))
        .button_label("Undo")
        .timeout(4)
        .build();
    toast.connect_button_clicked(move |_| undo());
    add_toast(w, toast);
}

/// Over a toast that stays, which would hold the next ones back, a held
/// delete's among them, and comes back after them.
fn add_toast(w: &Widgets, toast: adw::Toast) {
    if w.staying.get() > 0 {
        toast.set_priority(adw::ToastPriority::High);
    }
    w.toasts.add_toast(toast);
}

fn moved_to(task: &str, list: &str) -> String {
    format!("Moved {} to {list}", quoted(task))
}

fn quoted(s: &str) -> String {
    let short: String = s.chars().take(40).collect();
    if short.len() < s.len() {
        format!("“{short}…”")
    } else {
        format!("“{short}”")
    }
}

impl Component for Window {
    type Init = ();
    type Input = Msg;
    type Output = ();
    type CommandOutput = Cmd;
    type Root = adw::ApplicationWindow;
    type Widgets = Widgets;

    fn init_root() -> adw::ApplicationWindow {
        crate::load_icons();
        let prefs = Prefs::load();
        let window = adw::ApplicationWindow::builder()
            .title("asst")
            .default_width(prefs.width)
            .default_height(prefs.height)
            .width_request(360)
            .height_request(300)
            .build();
        if prefs.maximized {
            window.maximize();
        }
        if crate::devel::enabled() {
            window.add_css_class("devel");
        }
        // The palette in style.css has a lighter set for dark mode.
        let style = adw::StyleManager::default();
        let set_dark = {
            let window = window.clone();
            move |s: &adw::StyleManager| {
                if s.is_dark() {
                    window.add_css_class("dark");
                } else {
                    window.remove_css_class("dark");
                }
            }
        };
        set_dark(&style);
        style.connect_dark_notify(set_dark);
        window
    }

    fn init(
        _: (),
        window: adw::ApplicationWindow,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let tx: Tx = sender.input_sender().clone();
        let mut prefs = Prefs::load();
        // A migration is saved at once, with the old file kept beside it:
        // else `schema` is never stored and every launch would do it again.
        // (`init_root` and quick add load the file too, and never save.)
        let migrated = prefs.migrated_from.take();
        if migrated.is_some() {
            Prefs::back_up_v0();
            prefs.save();
        }

        // -- sidebar
        let status: Rc<RefCell<Option<StatusView>>> = Rc::default();
        let sidebar = Sidebar::new(tx.clone(), status.clone());

        // -- content header
        let header = adw::HeaderBar::new();
        header.add_css_class("flat");
        let sidebar_toggle = gtk::Button::from_icon_name("dock-left-symbolic");
        sidebar_toggle.add_css_class("flat");
        ui::tip(&sidebar_toggle, "Show or hide the sidebar", "Ctrl+B");
        {
            let tx = tx.clone();
            sidebar_toggle.connect_clicked(move |_| tx.emit(Msg::ToggleSidebar));
        }
        header.pack_start(&sidebar_toggle);
        let header_title = gtk::Label::new(None);
        header_title.add_css_class("heading");
        let title_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .child(&header_title)
            .build();
        header.set_title_widget(Some(&title_revealer));

        let more_button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("List menu")
            .build();
        more_button.add_css_class("flat");
        header.pack_end(&more_button);
        let view_button = gtk::MenuButton::builder()
            .icon_name("view-sort-descending-rtl-symbolic")
            .tooltip_text("View options")
            .build();
        view_button.add_css_class("flat");
        header.pack_end(&view_button);

        // -- the column of tasks
        let clamp = adw::Clamp::builder()
            .maximum_size(864)
            .tightening_threshold(600)
            .build();
        clamp.add_css_class("view-clamp");
        let scroller = gtk::ScrolledWindow::builder()
            .child(&clamp)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        {
            let title_revealer = title_revealer.clone();
            scroller
                .vadjustment()
                .connect_value_changed(move |a| title_revealer.set_reveal_child(a.value() > 48.0));
        }
        ui::scroll_while_dragging(&scroller);
        // A click on the column's background closes the open task. Rows,
        // buttons and fields do their own thing (another row opens instead).
        {
            let click = gtk::GestureClick::new();
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let tx = tx.clone();
            click.connect_pressed(move |g, _, x, y| {
                if g.widget()
                    .and_then(|w| w.pick(x, y, gtk::PickFlags::DEFAULT))
                    .is_some_and(|target| on_background(&target))
                {
                    tx.emit(Msg::CloseEditor);
                }
            });
            scroller.add_controller(click);
        }

        // Entering a view leaves the keyboard on the scroller, and a scrolled
        // window answers Tab there by moving on past its column: send it in.
        {
            let keys = gtk::EventControllerKey::new();
            let clamp = clamp.clone();
            keys.connect_key_pressed(move |c, key, _, state| {
                let plain = !state.intersects(
                    gdk::ModifierType::SHIFT_MASK
                        | gdk::ModifierType::CONTROL_MASK
                        | gdk::ModifierType::ALT_MASK,
                );
                if key == gdk::Key::Tab
                    && plain
                    && c.widget().is_some_and(|w| w.is_focus())
                    && clamp.child_focus(gtk::DirectionType::TabForward)
                {
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            scroller.add_controller(keys);
        }

        let error_page = adw::StatusPage::builder()
            .icon_name("dialog-warning-symbolic")
            .title("Can't reach asstd")
            .build();
        {
            let retry = gtk::Button::with_label("Try Again");
            retry.add_css_class("pill");
            retry.set_halign(gtk::Align::Center);
            let tx = tx.clone();
            retry.connect_clicked(move |_| tx.emit(Msg::Refresh));
            error_page.set_child(Some(&retry));
        }
        let (signin_page, signin) = sign_in_page(&tx);
        let loading = adw::StatusPage::new();
        loading.set_child(Some(&adw::Spinner::new()));

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&loading, Some("loading"));
        stack.add_named(&scroller, Some("tasks"));
        stack.add_named(&error_page, Some("error"));
        stack.add_named(&signin_page, Some("signin"));

        let editor = Editor::new(tx.clone());

        // -- selection bar
        let select_bar = gtk::ActionBar::new();
        select_bar.add_css_class("select-bar");
        let select_label = gtk::Label::new(Some("0 selected"));
        select_label.add_css_class("heading");
        select_bar.set_center_widget(Some(&select_label));
        {
            let complete = gtk::Button::from_icon_name("check-round-outline-symbolic");
            complete.set_tooltip_text(Some("Complete"));
            let tx2 = tx.clone();
            complete.connect_clicked(move |_| tx2.emit(Msg::Batch(Batch::Complete)));
            select_bar.pack_start(&complete);

            let date = gtk::MenuButton::builder()
                .icon_name("month-symbolic")
                .tooltip_text("Date")
                .build();
            let tx2 = tx.clone();
            let sunday_first = prefs.sunday_first;
            date.set_create_popup_func(move |mb| {
                let tx2 = tx2.clone();
                mb.set_popover(Some(&pickers::date_popover(
                    Default::default(),
                    DateOpts {
                        sunday_first,
                        full: false,
                        clear: false,
                    },
                    move |s| {
                        if let Some(d) = s.due {
                            tx2.emit(Msg::Batch(Batch::Date(d.local_date(pickers::zone()))));
                        }
                    },
                )));
            });
            select_bar.pack_start(&date);

            let priority = gtk::MenuButton::builder()
                .icon_name("flag-outline-thick-symbolic")
                .tooltip_text("Priority")
                .build();
            let tx2 = tx.clone();
            priority.set_create_popup_func(move |mb| {
                let tx2 = tx2.clone();
                mb.set_popover(Some(&pickers::priority_popover(0, move |l| {
                    tx2.emit(Msg::Batch(Batch::Priority(l)))
                })));
            });
            select_bar.pack_start(&priority);

            let move_to = gtk::MenuButton::builder()
                .icon_name("arrow3-right-symbolic")
                .tooltip_text("Move to a list")
                .build();
            let tx2 = tx.clone();
            move_to.set_create_popup_func(move |mb| {
                let tx2 = tx2.clone();
                let lists = CURRENT_LISTS.with(|l| l.borrow().clone());
                mb.set_popover(Some(&pickers::list_popover(&lists, None, move |to| {
                    tx2.emit(Msg::Batch(Batch::Move(to)))
                })));
            });
            select_bar.pack_start(&move_to);

            let copy = gtk::Button::from_icon_name("clipboard-symbolic");
            copy.set_tooltip_text(Some("Copy to clipboard"));
            let tx2 = tx.clone();
            copy.connect_clicked(move |_| tx2.emit(Msg::Batch(Batch::Copy)));
            select_bar.pack_start(&copy);

            let delete = gtk::Button::from_icon_name("user-trash-symbolic");
            delete.set_tooltip_text(Some("Delete"));
            delete.add_css_class("destructive-action");
            let tx2 = tx.clone();
            delete.connect_clicked(move |_| tx2.emit(Msg::Batch(Batch::Delete)));
            select_bar.pack_end(&delete);

            let done = gtk::Button::with_label("Done");
            let tx2 = tx.clone();
            done.connect_clicked(move |_| tx2.emit(Msg::SelectMode(false)));
            select_bar.pack_end(&done);
        }
        let select_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .child(&select_bar)
            .build();

        let main_view = adw::ToolbarView::new();
        main_view.add_top_bar(&header);
        main_view.set_content(Some(&stack));
        main_view.add_bottom_bar(&select_revealer);

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&main_view));

        let outer = adw::OverlaySplitView::builder()
            .sidebar(&sidebar.root)
            .content(&toasts)
            .min_sidebar_width(260.0)
            .max_sidebar_width(300.0)
            .build();
        window.set_content(Some(&outer));

        let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            720.0,
            adw::LengthUnit::Sp,
        ));
        narrow.add_setter(&outer, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(narrow);

        let add_card = AddCard::for_window(tx.clone());
        {
            let tx = tx.clone();
            add_card.on_create_list(move |name| tx.emit(Msg::MakeList(name, Then::AddCard)));
        }
        add_card.set_defaults(prefs.default_priority, prefs.read_dates);
        let unread = add_card.take_from_disk();

        // View options: sort, show completed, priorities.
        {
            let tx = tx.clone();
            view_button.set_create_popup_func(move |mb| {
                let tx = tx.clone();
                mb.set_popover(Some(&view_menu(tx)));
            });
        }
        {
            let tx = tx.clone();
            more_button.set_create_popup_func(move |mb| {
                let tx = tx.clone();
                mb.set_popover(Some(&more_menu(tx)));
            });
        }

        // -- keys
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let tx = tx.clone();
            let window = window.clone();
            keys.connect_key_pressed(move |_, key, _, state| key_action(&window, key, state, &tx));
        }
        window.add_controller(keys);

        {
            let tx = tx.clone();
            window.connect_is_active_notify(move |w| {
                if w.is_active() {
                    tx.emit(Msg::Focused);
                }
            });
        }
        if crate::devel::enabled() {
            crate::devel::install(&window, tx.clone());
        }
        {
            let tx = tx.clone();
            adw::StyleManager::default().connect_dark_notify(move |_| tx.emit(Msg::ThemeChanged));
        }
        {
            // On the bus, for a reminder's notification (and anything else)
            // to show a task.
            let open = gio::SimpleAction::new("open-task", Some(glib::VariantTy::STRING));
            let open_tx = tx.clone();
            open.connect_activate(move |_, id| {
                if let Some(id) = id.and_then(|v| v.str()) {
                    open_tx.emit(Msg::OpenTask(id.to_string()));
                }
            });
            relm4::main_application().add_action(&open);
            // For a key that shows the window to add a task.
            let add = gio::SimpleAction::new("add-task", None);
            let add_tx = tx.clone();
            add.connect_activate(move |_, _| add_tx.emit(Msg::AddTask));
            relm4::main_application().add_action(&add);
            // An event's reminder shows its day.
            let day = gio::SimpleAction::new("open-day", Some(glib::VariantTy::STRING));
            let day_tx = tx.clone();
            day.connect_activate(move |_, date| {
                let date = date.and_then(|v| v.str()).and_then(|d| d.parse().ok());
                if let Some(date) = date {
                    day_tx.emit(Msg::OpenDay(date));
                }
            });
            relm4::main_application().add_action(&day);
            let snooze = gio::SimpleAction::new("snooze-task", Some(glib::VariantTy::STRING));
            let tx = tx.clone();
            snooze.connect_activate(move |_, id| {
                if let Some(id) = id.and_then(|v| v.str()) {
                    tx.emit(Msg::SnoozePrompt(id.to_string()));
                }
            });
            relm4::main_application().add_action(&snooze);
        }
        let quitting = Rc::new(Cell::new(false));
        {
            let tx = tx.clone();
            let quitting = quitting.clone();
            window.connect_close_request(move |_| {
                if quitting.get() {
                    return glib::Propagation::Proceed;
                }
                tx.emit(Msg::CloseWindow);
                glib::Propagation::Stop
            });
        }
        let tray = prefs
            .background
            .then(|| Tray::start(tx.clone(), tray::State::default()));
        {
            let tx = tx.clone();
            glib::timeout_add_seconds_local(60, move || {
                tx.emit(Msg::Tick);
                glib::ControlFlow::Continue
            });
        }
        {
            let tx = tx.clone();
            ui::when_popovers_close(move || tx.emit(Msg::Resume));
        }

        // Follow the daemon: Changed, StatusChanged, LoginDone, TextReplaced,
        // restarts.
        sender.command(|out, shutdown| {
            shutdown
                .register(async move {
                    loop {
                        if let Ok(proxy) = client::proxy().await
                            && let (Ok(mut changed), Ok(mut status), Ok(mut login), Ok(mut replaced), Ok(mut owner)) = (
                                proxy.receive_changed().await,
                                proxy.receive_status_changed().await,
                                proxy.receive_login_done().await,
                                proxy.receive_text_replaced().await,
                                proxy.inner().receive_owner_changed().await,
                            )
                        {
                            loop {
                                tokio::select! {
                                    Some(_) = changed.next() => { out.emit(Cmd::Changed); }
                                    Some(s) = status.next() => {
                                        if let Some(v) = s.args().ok().and_then(|a| serde_json::from_str(a.status).ok()) {
                                            out.emit(Cmd::Status(v));
                                        }
                                    }
                                    Some(l) = login.next() => {
                                        if let Ok(a) = l.args() {
                                            out.emit(Cmd::LoginDone(a.ok, a.message.to_string()));
                                        }
                                    }
                                    Some(r) = replaced.next() => {
                                        if let Some(old) = r.args().ok().and_then(|a| serde_json::from_str(a.replaced).ok()) {
                                            out.emit(Cmd::Replaced(old));
                                        }
                                    }
                                    Some(new) = owner.next() => {
                                        if new.is_none() {
                                            // One restarted on purpose is back at once.
                                            let _ = tokio::time::timeout(RESTART_GRACE, owner.next()).await;
                                        }
                                        out.emit(Cmd::Changed);
                                    }
                                    else => break,
                                }
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                })
                .drop_on_shutdown()
        });

        // Follow the machine to another time zone (#34).
        sender.command(|out, shutdown| {
            shutdown
                .register(async move {
                    let changes = match zbus::Connection::system().await {
                        Ok(system) => asst_core::timedate::changes(&system).await,
                        Err(e) => Err(e),
                    };
                    let mut changes = match changes {
                        Ok(c) => c,
                        Err(e) => {
                            eprintln!("asst-gtk: not following time zone changes: {e}");
                            return;
                        }
                    };
                    // The window read the zone before this match existed,
                    // so a move in between went unheard; read it again.
                    out.emit(Cmd::Zone);
                    while let Some(signal) = changes.next().await {
                        if signal
                            .args()
                            .is_ok_and(|a| asst_core::timedate::moves_zone(&a))
                        {
                            out.emit(Cmd::Zone);
                        }
                    }
                })
                .drop_on_shutdown()
        });

        let nav = Nav::from_key(&prefs.view).unwrap_or(Nav::Inbox);
        let today = pickers::now().date_naive();
        let mut model = Window {
            nav,
            lists: Vec::new(),
            open: Vec::new(),
            completed: None,
            blocks: Vec::new(),
            events: HashMap::new(),
            day_day: today,
            today,
            no_date_open: false,
            status: None,
            links: Vec::new(),
            settings: None,
            error: None,
            loaded: false,
            prefs,
            zone: pickers::zone(),
            cursor: None,
            gap: None,
            editing: None,
            expand: false,
            folding: None,
            refocus: Refocus::Keep,
            left_column: false,
            adding: None,
            add_folding: false,
            add_once_loaded: false,
            select_mode: false,
            selected: HashSet::new(),
            completing: HashMap::new(),
            rolled: HashSet::new(),
            built: Built::default(),
            settle_until: None,
            serial: 0,
            hidden: HashMap::new(),
            under_delete: Vec::new(),
            sent: HashMap::new(),
            load_generation: 0,
            completed_generation: 0,
            blocks_generation: 0,
            dirty: false,
            shown: 0,
            key_parts: Vec::new(),
            shown_tracked: 0,
            shown_clock: 0,
            rebuilt_for: String::new(),
            pending_d: None,
            edit_toast: None,
            leaving: false,
            last_focus_sync: None,
            signing_in: None,
            sign_in_error: None,
        };
        let widgets = Widgets {
            window: window.clone(),
            toasts,
            staying: Rc::default(),
            offered: Rc::default(),
            outer,
            sidebar,
            header_title,
            stack,
            scroller,
            clamp,
            rows: Vec::new(),
            editor,
            status,
            add_card,
            select_revealer,
            select_label,
            error_page,
            signin,
            view_button,
            more_button,
            tray,
            preferences: None,
            quitting,
        };
        if let Some(old) = migrated {
            // Said when the window first shows, not at login in the tray,
            // where ten seconds go by with nobody looking.
            let old = Cell::new(Some(old));
            let tx = tx.clone();
            widgets.window.connect_map(move |_| {
                if let Some(old) = old.take() {
                    tx.emit(Msg::SidebarMigrated(old));
                }
            });
        }
        if let Some(said) = unread {
            let toast = adw::Toast::builder()
                .title(glib::markup_escape_text(&said))
                .timeout(10)
                .build();
            let (toast, toasts) = (Cell::new(Some(toast)), widgets.toasts.clone());
            widgets.window.connect_map(move |_| {
                if let Some(toast) = toast.take() {
                    toasts.add_toast(toast);
                }
            });
        }
        model.reload(&sender);
        sender.oneshot_command(async { Cmd::Settings(client::settings().await) });
        ComponentParts { model, widgets }
    }

    fn update_with_view(
        &mut self,
        w: &mut Widgets,
        msg: Msg,
        sender: ComponentSender<Self>,
        root: &adw::ApplicationWindow,
    ) {
        let tx: Tx = sender.input_sender().clone();
        // Not something done in the window: a rebuild for it can wait out
        // an animation.
        let passive = matches!(msg, Msg::Resume | Msg::Tick | Msg::Focused);
        match msg {
            Msg::DayStep(delta) => {
                let day = self.day_day + chrono::Duration::days(i64::from(delta));
                self.day_day = day;
                // An open card follows the day on view, keeping its text.
                if self.nav == Nav::Day && matches!(self.adding, Some(Target::Day(_))) {
                    self.adding = Some(Target::Day(day));
                    w.add_card.set_target(Target::Day(day));
                    self.say_whether_the_card_moves(w);
                }
                self.reload_blocks(&sender, day);
                self.shown = 0;
            }
            Msg::DayWeek(week) => {
                if self.prefs.day_week != week {
                    self.prefs.day_week = week;
                    self.prefs.save();
                    let day = self.day_day;
                    self.reload_blocks(&sender, day);
                    self.shown = 0;
                }
            }
            Msg::DayOpen(day) => {
                if self.prefs.day_week {
                    self.prefs.day_week = false;
                    self.prefs.save();
                }
                self.reload_blocks(&sender, day);
                self.shown = 0;
            }
            Msg::ToggleNoDate => {
                self.no_date_open = !self.no_date_open;
                self.shown = 0;
            }
            Msg::CursorTo(href) => {
                // Painted here, as a walk with the keys paints it: nothing
                // rebuilds for a move of the cursor.
                if self.cursor.as_ref() != Some(&href) && w.rows.iter().any(|(h, _)| *h == href) {
                    for (h, row) in &w.rows {
                        if *h == href {
                            row.add_css_class("cursor");
                        } else {
                            row.remove_css_class("cursor");
                        }
                    }
                    self.cursor = Some(href);
                }
                return;
            }
            Msg::Zoom(px, _hold) => {
                // The gesture already moved the grid and redrew the chips
                // it needed to (daygrid::zoom_now), so nothing is rebuilt.
                // The hold only lets the zoom be saved once it settles.
                self.prefs.day_zoom = model::clamp_px_per_hour(px);
                self.hold(&sender, Duration::from_millis(160));
                return;
            }
            Msg::ZoomQuiet(px) => {
                self.prefs.day_zoom = model::clamp_px_per_hour(px);
                return;
            }
            Msg::ZoomBy(factor, hold) => {
                // Keys and wheel clicks glide to the target; the gestures
                // already track the hand and send `Zoom` instead.
                let to = model::clamp_px_per_hour(self.prefs.day_zoom * factor);
                let tx = sender.input_sender().clone();
                let ms = motion::lasts(GLIDE_MS).as_millis() as u32;
                daygrid::glide(
                    to,
                    hold,
                    ms,
                    {
                        let tx = tx.clone();
                        move |px| tx.emit(Msg::ZoomQuiet(px))
                    },
                    move |px| tx.emit(Msg::Zoom(px, hold)),
                );
                return;
            }
            Msg::Navigate(nav) => {
                let nav = model::canonical_nav(nav, &self.lists);
                if nav != self.nav {
                    self.nav = nav;
                    self.prefs.view = self.nav.key();
                    self.prefs.save();
                    if self.adding.take().is_some() {
                        let _ = w.add_card.save_draft();
                    }
                    self.cursor = None;
                    self.gap = None;
                    if self.select_mode {
                        self.select_mode = false;
                        self.selected.clear();
                    }
                    if self.needs_completed() && self.completed.is_none() {
                        self.reload_completed(&sender);
                    }
                    if self.nav == Nav::Day {
                        let day = self.day_day;
                        self.reload_blocks(&sender, day);
                    }
                    self.close_editor(w, &sender);
                }
                if w.outer.is_collapsed() {
                    w.outer.set_show_sidebar(false);
                }
                w.scroller.grab_focus();
            }
            Msg::ToggleSidebar => w.outer.set_show_sidebar(!w.outer.shows_sidebar()),
            // Try Again.
            Msg::Refresh => {
                client::reads_start(true);
                self.reload(&sender);
            }
            // The now-line and the tracked lane both follow the clock.
            // Rebuild only when the clock or the blocks actually moved:
            // tearing the Day column down every minute is the flash.
            Msg::Tick => {
                if self.adding.is_some() {
                    w.add_card.redate();
                }
                if self.nav == Nav::Day {
                    let day = self.day_day;
                    self.reload_blocks(&sender, day);
                    // shown is left alone here; the hash below includes
                    // now_min and blocks, so a real change still rebuilds
                    // once — and a quiet minute rebuilds nothing.
                }
            }
            Msg::Focused => {
                let stale = self
                    .last_focus_sync
                    .is_none_or(|t| t.elapsed() > Duration::from_secs(30));
                if stale && self.loaded {
                    self.last_focus_sync = Some(Instant::now());
                    sender.oneshot_command(async move {
                        let _ = client::sync().await;
                        Cmd::Changed
                    });
                }
            }
            Msg::SyncNow => {
                sender.oneshot_command(async move {
                    match client::sync().await {
                        Ok(()) => Cmd::Changed,
                        Err(e) => Cmd::Toast(Err(e)),
                    }
                });
            }
            Msg::Activate(href) => {
                if self.select_mode {
                    self.toggle_selected(&href);
                } else {
                    self.open_editor(w, &sender, href);
                }
            }
            Msg::Open(href) => self.open_editor(w, &sender, href),
            Msg::CloseEditor => self.fold_editor(w, &sender),
            Msg::Folded(href) => {
                if self.folding.as_ref() == Some(&href) && self.close_editor(w, &sender) {
                    self.refocus = Refocus::Row;
                }
            }
            Msg::Check(href, done) => {
                if done && self.editing.as_deref() == Some(href.as_str()) {
                    self.fold_editor(w, &sender);
                }
                self.check(&sender, href, done)
            }
            Msg::CompleteNow(href, serial) => {
                if matches!(self.completing.get(&href), Some(Completing::Waiting(s)) if *s == serial)
                {
                    self.send_complete(&sender, href);
                }
            }
            Msg::Complete(href) => {
                if self.open.iter().any(|t| t.href == href) && !self.completing.contains_key(&href)
                {
                    if self.editing.as_deref() == Some(href.as_str()) {
                        self.close_editor(w, &sender);
                    }
                    self.send_complete(&sender, href);
                }
            }
            Msg::Reopen(href) => {
                let reopened = client::reopen(&href);
                sender.oneshot_command(async move {
                    Cmd::Toast(
                        reopened
                            .await
                            .map(|t| format!("Reopened {}", quoted(&t.task.summary))),
                    )
                });
            }
            Msg::Pick((href, uid), kind, anchor, at) => {
                if let Some(t) = self.find(&href).or_else(|| self.find_uid(&uid)) {
                    let lists = self.view_pickable();
                    crate::row::show_picker(
                        kind,
                        t,
                        &lists,
                        self.prefs.sunday_first,
                        root.upcast_ref(),
                        anchor.upgrade(),
                        at,
                        &tx,
                    );
                }
            }
            Msg::Typed(edit) => self.send_typed(&sender, edit),
            Msg::TakeBack(edit) => {
                let task = self.find(&edit.href).or_else(|| self.find_uid(&edit.uid));
                if let Some(back) = w.editor.take(&edit, task) {
                    taken(w, edit.change.summary.as_deref(), move || {
                        tx.emit(Msg::TakeBack(Box::new(back.clone())));
                    });
                }
                self.send_typed(&sender, edit);
            }
            Msg::Restore(old) => {
                // First, so that asstd keeps it too when it puts the others
                // back.
                for edit in w.editor.pending_edits() {
                    self.send_typed(&sender, Box::new(edit));
                }
                let sent = self.times_sent(&old);
                let restored = client::restore_notes(old.row);
                sender.oneshot_command(async move {
                    Cmd::Restored(old, sent, restored.await.map(Box::new))
                });
            }
            Msg::Edit(href, change) => {
                let edited = client::edit(&href, &change);
                sender.oneshot_command(
                    async move { Cmd::Toast(edited.await.map(|_| String::new())) },
                );
            }
            Msg::Reorder(orders) => {
                // Move the rows now; the daemon's copy catches up.
                for (href, n) in &orders {
                    if let Some(t) = self.open.iter_mut().find(|t| &t.href == href) {
                        t.task.sort_order = Some(*n);
                    }
                }
                let place = |n| Change {
                    sort_order: Some(Some(n)),
                    ..Change::default()
                };
                let edits = orders.into_iter().map(|(href, n)| (href, place(n)));
                let edited = client::edit_all(edits.collect());
                sender.oneshot_command(
                    async move { Cmd::Toast(edited.await.map(|()| String::new())) },
                );
            }
            Msg::EditMany(edits) => {
                let n = edits.len();
                let edited = client::edit_all(edits);
                sender.oneshot_command(async move {
                    Cmd::Toast(edited.await.map(|()| match n {
                        1 => "Moved 1 task".to_string(),
                        n => format!("Moved {n} tasks"),
                    }))
                });
            }
            Msg::Delete(href) => {
                let Some(t) = self.find(&href).cloned() else {
                    return;
                };
                if self.editing.as_deref() == Some(href.as_str()) {
                    self.close_editor(w, &sender);
                    self.refocus = Refocus::Row;
                }
                let toast = adw::Toast::builder()
                    .title(glib::markup_escape_text(&format!(
                        "Deleted {}",
                        quoted(&t.task.summary)
                    )))
                    .button_label("Undo")
                    .timeout(4)
                    .build();
                {
                    let (tx, h) = (tx.clone(), href.clone());
                    toast.connect_button_clicked(move |_| tx.emit(Msg::Undelete(h.clone())));
                }
                {
                    let (tx, h) = (tx.clone(), href.clone());
                    toast.connect_dismissed(move |_| tx.emit(Msg::DeleteNow(h.clone())));
                }
                self.hidden.insert(href, Some(toast.clone()));
                add_toast(w, toast);
            }
            Msg::Undelete(href) => self.unhide(&sender, &href),
            Msg::DeleteNow(href) => {
                if self.hidden.contains_key(&href)
                    && self
                        .open
                        .iter()
                        .chain(self.completed.iter().flatten())
                        .any(|t| t.href == href)
                {
                    let deleted = client::delete(&href);
                    sender.oneshot_command(async move { Cmd::Deleted(href, deleted.await) });
                }
            }
            Msg::Duplicate(href) => {
                let copied = client::duplicate(&href);
                sender.oneshot_command(async move {
                    Cmd::Toast(
                        copied
                            .await
                            .map(|t| format!("Duplicated {}", quoted(&t.task.summary))),
                    )
                });
            }
            Msg::Publish(href) => {
                sender.oneshot_command(async move {
                    Cmd::Toast(
                        client::publish(&href)
                            .await
                            .map(|t| format!("Opening an issue for {}", quoted(&t.task.summary))),
                    )
                });
            }
            Msg::Copy(href) => {
                if let Some(t) = self.find(&href) {
                    let mut text = t.task.summary.clone();
                    if let Some(d) = &t.task.description {
                        text = format!("{text}\n\n{d}");
                    }
                    w.window.clipboard().set_text(&text);
                    toast(w, "Copied to the clipboard");
                }
            }
            Msg::Move(href, list) => {
                let Some(t) = self.find(&href) else { return };
                if t.list == list {
                    return;
                }
                let name = self
                    .lists
                    .iter()
                    .find(|l| l.href == list)
                    .map(|l| l.name.clone())
                    .unwrap_or_default();
                let summary = t.task.summary.clone();
                let change = Change {
                    list: Some(list),
                    ..Change::default()
                };
                let moved = client::edit(&href, &change);
                sender.oneshot_command(async move {
                    Cmd::Toast(moved.await.map(|_| moved_to(&summary, &name)))
                });
            }
            Msg::DropTask(href, nav) => {
                let Some(t) = self.find(&href).cloned() else {
                    return;
                };
                let today = self.now().date_naive();
                match nav {
                    Nav::List(list) => sender.input(Msg::Move(href, list)),
                    Nav::Inbox => {
                        if let Some(inbox) = model::inbox(&self.lists) {
                            sender.input(Msg::Move(href, inbox.href.clone()));
                        }
                    }
                    Nav::Today | Nav::Tomorrow => {
                        let date = if nav == Nav::Today {
                            today
                        } else {
                            today + Days::days(1)
                        };
                        let due = model::on_date(t.task.due.as_ref(), date, self.zone);
                        sender.input(Msg::Edit(
                            href,
                            Box::new(Change {
                                due: Some(Some(due)),
                                ..Change::default()
                            }),
                        ));
                    }
                    Nav::Completed => sender.input(Msg::Complete(href)),
                    // Dropped on Day: give it the next free half hour
                    // on the plan's day.
                    Nav::Day => {
                        let day = self.plan_day();
                        let start = self
                            .prefs
                            .plan
                            .iter()
                            .filter(|s| s.date == day)
                            .map(|s| s.start + s.duration)
                            .max()
                            .unwrap_or(9 * 60)
                            .max(7 * 60);
                        sender.input(Msg::PlanSet(
                            href,
                            start.min(22 * 60),
                            model::PLAN_DEFAULT_DURATION,
                        ));
                    }
                    _ => {}
                }
            }
            Msg::DropQuadrant(href, q) => {
                let Some(t) = self.find(&href).cloned() else {
                    return;
                };
                let change = model::retarget(&t.task, q, self.now().date_naive(), self.zone);
                if change == Change::default() {
                    return;
                }
                let said = format!("Moved to {}", q.title());
                let edited = client::edit(&href, &change);
                sender.oneshot_command(async move { Cmd::Toast(edited.await.map(|_| said)) });
            }
            Msg::PlanSet(href, start, duration) => {
                let day = self.plan_day();
                let prior = self.plan_slot(&href, day);
                let Some(t) = self.find(&href).cloned() else {
                    return;
                };
                if crate::plan::apply_slot(&mut self.prefs, &self.open, &href, day, start, duration)
                {
                    self.prefs.save();
                    self.shown = 0;
                    // The toast says which day it went on when that is not
                    // the one on view: away from Day, or for a drag held over
                    // midnight, once Day moves on (`follow_today`).
                    let today = self.now().date_naive();
                    let on_view = day_after_midnight(self.day_day, self.today, today);
                    let on_view = (self.nav == Nav::Day).then_some(on_view);
                    let on_day = on_day(day, on_view, today);
                    let said = match prior {
                        None => format!(
                            "Planned {}{on_day} at {}",
                            quoted(&t.task.summary),
                            model::clock_label(start)
                        ),
                        Some((s, d)) if s == start && d == duration => return,
                        Some(_) => format!(
                            "Moved {} to {}{on_day}",
                            quoted(&t.task.summary),
                            model::clock_label(start)
                        ),
                    };
                    let toast = adw::Toast::builder()
                        .title(glib::markup_escape_text(&said))
                        .button_label("Undo")
                        .timeout(4)
                        .build();
                    {
                        let (tx, h) = (tx.clone(), href.clone());
                        toast.connect_button_clicked(move |_| {
                            tx.emit(Msg::PlanUndo(h.clone(), day, prior));
                        });
                    }
                    self.edit_toast(w, toast);
                }
            }
            Msg::PlanNudge(href, start, duration) => {
                let day = self.day_day;
                if crate::plan::apply_slot(&mut self.prefs, &self.open, &href, day, start, duration)
                {
                    self.prefs.save();
                    self.shown = 0;
                }
            }
            Msg::PlanUnplace(href) => {
                let day = self.day_day;
                let prior = self.plan_slot(&href, day);
                let Some(t) = self.find(&href).cloned() else {
                    return;
                };
                if crate::plan::drop_slot(&mut self.prefs, &self.open, &href, day) {
                    self.prefs.save();
                    self.shown = 0;
                    let toast = adw::Toast::builder()
                        .title(glib::markup_escape_text(&format!(
                            "Removed {} from the plan",
                            quoted(&t.task.summary)
                        )))
                        .button_label("Undo")
                        .timeout(4)
                        .build();
                    {
                        let (tx, h) = (tx.clone(), href.clone());
                        toast.connect_button_clicked(move |_| {
                            tx.emit(Msg::PlanUndo(h.clone(), day, prior));
                        });
                    }
                    self.edit_toast(w, toast);
                }
            }
            Msg::PlanCarry => {
                let from = self.day_day;
                let to = model::carry_target(from, self.now().date_naive());
                let live: HashSet<&str> = self.open.iter().map(|t| t.task.uid.as_str()).collect();
                let carried = model::carry_forward(&mut self.prefs.plan, &live, from, to);
                let n = carried.moved.len();
                if n == 0 {
                    return;
                }
                self.prefs.save();
                self.shown = 0;
                let said = format!(
                    "Carried {n} to {}",
                    fmt::day_label(to, self.now().date_naive())
                );
                let toast = adw::Toast::builder()
                    .title(glib::markup_escape_text(&said))
                    .button_label("Undo")
                    .timeout(4)
                    .build();
                {
                    let tx = tx.clone();
                    toast.connect_button_clicked(move |_| {
                        tx.emit(Msg::PlanUncarry(carried.clone()));
                    });
                }
                self.edit_toast(w, toast);
            }
            Msg::PlanUncarry(carried) => {
                model::uncarry(&mut self.prefs.plan, &carried);
                self.prefs.save();
                self.shown = 0;
            }
            Msg::PlanUndo(href, day, prior) => {
                let ok = match prior {
                    Some((start, duration)) => crate::plan::apply_slot(
                        &mut self.prefs,
                        &self.open,
                        &href,
                        day,
                        start,
                        duration,
                    ),
                    None => crate::plan::drop_slot(&mut self.prefs, &self.open, &href, day),
                };
                if ok {
                    self.prefs.save();
                    self.shown = 0;
                }
            }
            Msg::Add(sent, implicit) => {
                let added = client::add(&sent.spec);
                sender.oneshot_command(async move { Cmd::Added(implicit, sent, added.await) });
            }
            Msg::ShowAdd(target) => {
                self.show_add(w, &sender, target);
                return;
            }
            Msg::AddText(text) => {
                self.show_add(w, &sender, None);
                if w.add_card.fill(&text) {
                    toast(w, "What was in the card is kept for when you leave it");
                }
                return;
            }
            Msg::Paste => {
                let clipboard = w.window.clipboard();
                glib::spawn_future_local(async move {
                    if let Ok(Some(text)) = clipboard.read_text_future().await
                        && !text.trim().is_empty()
                    {
                        tx.emit(Msg::AddText(text.to_string()));
                    }
                });
            }
            Msg::HideAdd => {
                w.scroller.grab_focus();
                let card = w
                    .add_card
                    .root
                    .parent()
                    .and_downcast::<gtk::Revealer>()
                    .filter(|r| r.is_mapped());
                let wait = motion::lasts(motion::ROW_MS);
                match card {
                    Some(card) if self.adding.is_some() && !wait.is_zero() => {
                        card.set_reveal_child(false);
                        self.add_folding = true;
                        self.hold(&sender, wait);
                        glib::timeout_add_local_once(wait, move || tx.emit(Msg::AddFolded));
                    }
                    _ => self.adding = None,
                }
            }
            Msg::AddFolded => {
                if std::mem::take(&mut self.add_folding) {
                    self.adding = None;
                }
            }
            Msg::SelectMode(on) => {
                self.select_mode = on;
                if on {
                    self.close_editor(w, &sender);
                } else {
                    self.selected.clear();
                }
            }
            Msg::SelectToggle(href) => {
                self.close_editor(w, &sender);
                self.select_mode = true;
                self.toggle_selected(&href);
            }
            Msg::Batch(b) => self.batch(w, &sender, b),
            Msg::SetViewOpts(opts) => {
                self.prefs.views.insert(self.nav.key(), opts);
                self.prefs.save();
                if self.needs_completed() && self.completed.is_none() {
                    self.reload_completed(&sender);
                }
            }
            Msg::NewList => {
                let tx = tx.clone();
                dialogs::list_dialog(
                    &w.window,
                    None,
                    None,
                    None,
                    move |name, color, icon, link| {
                        tx.emit(Msg::SaveList(None, name, color, icon, link))
                    },
                );
            }
            Msg::Unadd(href) => {
                self.hidden.insert(href.clone(), None);
                let deleted = client::delete(&href);
                sender.oneshot_command(async move { Cmd::Deleted(href, deleted.await) });
            }
            Msg::OpenUrl(url) => {
                gtk::UriLauncher::new(&url).launch(
                    Some(&w.window),
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            }
            Msg::StartWork(href) => {
                let Some(issue) = self.find(&href).and_then(|t| t.issue.clone()) else {
                    return;
                };
                let Some(repo) = model::issue_repo(&issue.url) else {
                    return;
                };
                if self.prefs.work_command.trim().is_empty() {
                    toast(w, "Set what Start work runs in Preferences → More options");
                    return;
                }
                let home = std::env::var("HOME").unwrap_or_default();
                let dir = model::checkout_dir(&self.prefs.projects_dir, &repo, &home);
                if !dir.is_dir() {
                    toast(
                        w,
                        &format!(
                            "No checkout of {repo} at {} (Preferences → More options)",
                            dir.display()
                        ),
                    );
                    return;
                }
                let command = model::work_command(
                    &self.prefs.work_command,
                    &dir.to_string_lossy(),
                    &repo,
                    issue.number,
                    &issue.url,
                );
                match std::process::Command::new("sh")
                    .args(["-c", &command])
                    .current_dir(&dir)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    // Reaped when it ends, so it doesn't linger as a zombie.
                    Ok(mut child) => {
                        std::thread::spawn(move || {
                            let _ = child.wait();
                        });
                    }
                    Err(e) => toast(w, &format!("Could not run {command}: {e}")),
                }
            }
            Msg::MakeList(name, then) => {
                let color = ui::unused_color(self.lists.iter().map(|l| l.color.as_deref()));
                let spec = ListSpec {
                    name,
                    color: Some(color.to_string()),
                };
                match then {
                    Then::AddCard => sender.oneshot_command(async move {
                        Cmd::ListMade(client::create_list(&spec).await)
                    }),
                    Then::Move(href) => {
                        let made = client::create_list_for(&spec, &href);
                        sender.oneshot_command(async move { Cmd::MovedToNew(made.await) });
                    }
                }
            }
            Msg::EditList(href) => {
                if let Some(l) = self.lists.iter().find(|l| l.href == href) {
                    let tx = tx.clone();
                    let icon = self.prefs.list_icons.get(&href).cloned();
                    let link = self.links.iter().find(|k| k.list == href);
                    dialogs::list_dialog(
                        &w.window,
                        Some(l),
                        icon.as_deref(),
                        link,
                        move |name, color, icon, link| {
                            tx.emit(Msg::SaveList(Some(href.clone()), name, color, icon, link))
                        },
                    );
                }
            }
            Msg::SaveList(href, name, color, icon, link) => {
                if let Some(h) = &href {
                    self.set_list_icon(h, icon.as_deref());
                }
                // A new list has no href until the server has made it.
                let new_icon = if href.is_none() { icon } else { None };
                sender.oneshot_command(async move {
                    let saved = match href {
                        None => {
                            client::create_list(&ListSpec {
                                name,
                                color: Some(color),
                            })
                            .await
                        }
                        Some(h) => {
                            client::update_list(
                                &h,
                                &ListChange {
                                    name: Some(name),
                                    color: Some(color),
                                },
                            )
                            .await
                        }
                    };
                    // The list is saved either way; the tie has its own
                    // answer.
                    let tied = match &saved {
                        Ok(l) => client::link_edit(&l.href, &link).await,
                        Err(_) => Ok(String::new()),
                    };
                    Cmd::ListSaved(new_icon, saved, tied)
                });
            }
            Msg::AskDeleteList(href) => {
                if let Some(l) = self.lists.iter().find(|l| l.href == href) {
                    let open = self.open.iter().filter(|t| t.list == href).count();
                    let tx = tx.clone();
                    dialogs::delete_list_dialog(&w.window, l, open, move || {
                        tx.emit(Msg::DeleteList(href.clone()))
                    });
                }
            }
            Msg::DeleteList(href) => {
                let name = self
                    .lists
                    .iter()
                    .find(|l| l.href == href)
                    .map(|l| l.name.clone())
                    .unwrap_or_default();
                if self.nav == Nav::List(href.clone()) {
                    self.nav = self.prefs.home();
                }
                let deleted = client::delete_list(&href);
                sender.oneshot_command(async move {
                    let said = deleted.await.map(|()| format!("Deleted {}", quoted(&name)));
                    Cmd::ListDeleted(href, said)
                });
            }
            Msg::AskDeleteCompleted(list) => {
                let (n, from) = match &list {
                    Some(href) => match self.lists.iter().find(|l| &l.href == href) {
                        Some(l) => (l.done, quoted(&l.name)),
                        None => return,
                    },
                    None => (
                        self.lists
                            .iter()
                            .filter(|l| l.writable)
                            .map(|l| l.done)
                            .sum(),
                        "every list".to_string(),
                    ),
                };
                if n == 0 {
                    toast(w, "Nothing completed to delete");
                } else {
                    dialogs::delete_completed_dialog(&w.window, n, &from, move || {
                        tx.emit(Msg::DeleteCompleted(list.clone()))
                    });
                }
            }
            Msg::DeleteCompleted(list) => {
                let deleted = client::delete_completed(list.as_deref());
                sender.oneshot_command(async move {
                    Cmd::Toast(deleted.await.map(|n| match n {
                        0 => String::new(),
                        1 => "Deleted 1 completed task".into(),
                        n => format!("Deleted {n} completed tasks"),
                    }))
                });
            }
            Msg::ReorderLists(order) => {
                let shown = self.shown_list_hrefs();
                self.prefs.reorder_lists(&self.lists, &shown, &order);
                self.prefs.save();
            }
            Msg::SortLists => {
                let (order, by_name) = (self.prefs.list_order.clone(), self.prefs.lists_by_name);
                let shown = self.prefs.sidebar_lists(&self.lists, &self.nav);
                self.prefs.sort_lists_by_name(&self.lists, &shown);
                self.prefs.save();
                self.undo_toast(
                    w,
                    &tx,
                    "Lists sorted A-Z.",
                    Msg::SetListOrder(order, by_name),
                    6,
                );
            }
            Msg::SetListOrder(order, by_name) => {
                self.prefs.list_order = order;
                self.prefs.lists_by_name = by_name;
                self.prefs.save();
            }
            Msg::Archive(href, on) => {
                let Some(name) = self
                    .lists
                    .iter()
                    .find(|l| l.href == href)
                    .map(|l| l.name.clone())
                else {
                    return;
                };
                if !self.prefs.set_archived(&href, on, &self.lists) {
                    toast(
                        w,
                        &format!("New tasks go to {}, so it can't be archived", quoted(&name)),
                    );
                    return;
                }
                self.prefs.save();
                // The card stops offering it, or starts again.
                w.add_card
                    .set_lists(&self.lists, &self.prefs.archived, self.prefs.sunday_first);
                // Said where it went, since the row is gone from the lists.
                let text = if on {
                    format!("Archived {}. Find it under Hidden lists.", quoted(&name))
                } else {
                    format!("Unarchived {}.", quoted(&name))
                };
                self.undo_toast(w, &tx, &text, Msg::Archive(href, !on), UNDO_SECS);
            }
            Msg::UseAsInbox(href) => {
                let Some(name) = self
                    .lists
                    .iter()
                    .find(|l| l.href == href && l.writable && !l.inbox)
                    .map(|l| l.name.clone())
                else {
                    return;
                };
                // What the Undo sends: the config's own value, so a default
                // inbox goes back to being the default.
                let before = match &self.settings {
                    Some(s) => s.inbox.clone(),
                    None => model::inbox(&self.lists).map(|l| l.name.clone()),
                };
                let change = |inbox: Option<String>| {
                    Box::new(SettingsChange {
                        inbox: Some(inbox),
                        ..SettingsChange::default()
                    })
                };
                self.undo_toast(
                    w,
                    &tx,
                    &format!("{} is now the Inbox.", quoted(&name)),
                    Msg::SetSettings(change(before)),
                    6,
                );
                tx.emit(Msg::SetSettings(change(Some(name))));
            }
            Msg::CopyList(href) => {
                if let Some(l) = self.lists.iter().find(|l| l.href == href) {
                    let nav = Nav::List(href.clone());
                    let sort = self.prefs.view_opts(&nav).sort_for(&nav);
                    let tasks = model::sorted(
                        self.visible_open()
                            .into_iter()
                            .filter(|t| t.list == href)
                            .collect(),
                        sort,
                        self.zone,
                    );
                    let text = format!(
                        "## {}\n\n{}",
                        l.name,
                        model::tasks_markdown(&tasks, self.now())
                    );
                    w.window.clipboard().set_text(&text);
                    toast(w, &format!("Copied {} as Markdown", quoted(&l.name)));
                }
            }
            Msg::SaveIcs(href) => {
                sender.oneshot_command(async move {
                    let ics = client::ics(&href).await;
                    Cmd::Ics(href, ics)
                });
            }
            Msg::PlaceSearch(query) => {
                sender.oneshot_command(async move {
                    Cmd::Places(
                        asst_core::nominatim::search(&query)
                            .await
                            .map_err(|e| e.to_string()),
                    )
                });
            }
            Msg::OpenTask(id) => {
                w.window.present();
                sender.input(Msg::Reveal(id));
            }
            Msg::AddTask => {
                w.window.present();
                if self.page() == "tasks" {
                    self.show_add_again(w, &sender);
                    return;
                }
                self.add_once_loaded = true;
            }
            Msg::OpenDay(day) => {
                w.window.present();
                sender.input(Msg::Navigate(Nav::Day));
                sender.input(Msg::DayOpen(day));
            }
            // Ask the daemon, not the window's copy: a window the bus just
            // started has not loaded yet.
            Msg::SnoozePrompt(href) => {
                sender.oneshot_command(async move {
                    let task = client::get(&href).await;
                    let buttons = client::settings().await.ok().map(|s| s.snooze);
                    Cmd::SnoozeAsk(href, task, buttons)
                });
            }
            Msg::ThemeChanged => {
                // GTK draws a text view shown for the first time after a
                // switch between light and dark in the old text color, as
                // the closed editor's notes would be: build it again instead.
                if self.editing.is_none() {
                    w.editor = Editor::new(tx.clone());
                    self.shown = 0;
                }
            }
            Msg::QuickFind => {
                find::open(
                    &w.window,
                    &self.lists,
                    &self.visible_open(),
                    &self.prefs,
                    &self.nav,
                    "",
                    tx.clone(),
                );
            }
            Msg::Reveal(href) => {
                if let Some(t) = self.find(&href).cloned() {
                    self.close_editor(w, &sender);
                    self.nav = model::canonical_nav(Nav::List(t.list.clone()), &self.lists);
                    self.prefs.view = self.nav.key();
                    if self.adding.take().is_some() {
                        let _ = w.add_card.save_draft();
                    }
                    if !t.task.is_open() {
                        let mut opts = self.prefs.view_opts(&self.nav);
                        opts.show_completed = true;
                        self.prefs.views.insert(self.nav.key(), opts);
                    }
                    self.prefs.save();
                    self.open_editor(w, &sender, href);
                } else {
                    sender.oneshot_command(async move { Cmd::Opened(client::get(&href).await) });
                }
            }
            Msg::Preferences => {
                if w.preferences.as_ref().is_some_and(settings::Open::is_up) {
                    return;
                }
                // What the daemon has now, not what this window last heard;
                // one that is slow to answer must not hold the dialog back.
                sender.oneshot_command(async {
                    let fresh = tokio::time::timeout(Duration::from_secs(2), client::settings())
                        .await
                        .unwrap_or_else(|_| Err("asstd isn't answering".into()));
                    Cmd::Preferences(fresh)
                });
            }
            Msg::Shortcuts => dialogs::shortcuts(&w.window),
            Msg::About => dialogs::about(&w.window),
            Msg::PatchPrefs(patch) => {
                patch.apply(&mut self.prefs);
                self.prefs.save();
                if patch.redraws() {
                    self.shown = 0;
                }
                w.add_card
                    .set_defaults(self.prefs.default_priority, self.prefs.read_dates);
                if self.prefs.background != w.tray.is_some() {
                    w.tray = self
                        .prefs
                        .background
                        .then(|| Tray::start(tx.clone(), tray::State::default()));
                }
            }
            Msg::HideView(nav) => {
                let Some(at) = self.prefs.hide_view(&nav) else {
                    return;
                };
                self.prefs.save();
                // With no tile left there is none to right-click.
                let way_back = if self.prefs.sidebar_views().is_empty() {
                    "Add it back from the … menu next to Lists."
                } else {
                    "Right-click a tile to add it back."
                };
                // Its Undo puts back this view alone, at the place it had.
                self.undo_toast(
                    w,
                    &tx,
                    &format!("{} hidden. {way_back}", nav.title(&[])),
                    Msg::ShowView(nav, Some(at)),
                    UNDO_SECS,
                );
            }
            Msg::ShowView(nav, at) => {
                self.prefs.show_view(nav, at);
                self.prefs.save();
            }
            Msg::MoveView(nav, by) => {
                self.prefs.move_view(&nav, by);
                self.prefs.save();
            }
            Msg::ResetSidebar => {
                // An Undo that puts back what is there would do nothing.
                if self.prefs.is_default_sidebar() {
                    toast(w, "The sidebar already shows Inbox and Day.");
                    return;
                }
                let old = self.prefs.reset_sidebar();
                self.prefs.save();
                self.undo_toast(
                    w,
                    &tx,
                    "Sidebar reset to Inbox and Day.",
                    Msg::RestoreSidebar(old),
                    UNDO_SECS,
                );
            }
            Msg::RestoreSidebar(keys) => {
                self.prefs.sidebar = keys;
                self.prefs.save();
            }
            Msg::SidebarMigrated(old) => {
                self.undo_toast(
                    w,
                    &tx,
                    "Sidebar now shows Inbox and Day.",
                    Msg::RestoreSidebar(Some(old)),
                    10,
                );
            }
            Msg::SetSettings(change) => {
                sender.oneshot_command(async move {
                    match client::set_settings(&change).await {
                        Ok(s) => Cmd::Settings(Ok(s)),
                        // What it has now, for the controls to go back to.
                        Err(e) => Cmd::Refused(e, client::settings().await.ok()),
                    }
                });
            }
            Msg::SignIn(server) => {
                self.sign_in_error = None;
                self.signing_in = Some(String::new());
                sender.oneshot_command(async move { Cmd::LoginUrl(client::login(&server).await) });
            }
            Msg::CancelSignIn => {
                self.signing_in = None;
            }
            Msg::SignOut => {
                sender.oneshot_command(async move {
                    Cmd::Toast(client::logout().await.map(|()| "Signed out".to_string()))
                });
            }
            Msg::Resume => {
                self.prefs.save();
                // The settle is over: a rebuild must not see it as still
                // running (the timer and the deadline can tie) or the
                // zoom stops one frame short and never paints.
                self.settle_until = None;
                if !self.dirty {
                    return;
                }
            }
            // What is typed for a card that is about to open is no shortcut.
            Msg::Key(key)
                if self.add_once_loaded
                    && self.page() == "loading"
                    && !matches!(key, Key::Close | Key::Quit) => {}
            // A key pressed first thing after midnight is for the new day.
            // Not every message can have this: the Today button's step is
            // from the day it was clicked on.
            Msg::Key(key) => {
                self.follow_today(w, &sender);
                self.key(w, key, &sender);
            }
            Msg::Drive(command) => {
                self.drive(w, &sender, &command);
                eprintln!("drove: {command}");
            }
            Msg::Dump(path) => self.dump(w, &path),
            Msg::CloseWindow => {
                if self.prefs.background && w.tray.as_ref().is_some_and(|t| t.online()) {
                    self.hide(w, &sender);
                } else {
                    sender.input(Msg::Quit);
                }
            }
            Msg::Quit => {
                if std::mem::replace(&mut self.leaving, true) {
                    return;
                }
                self.remember_size(w);
                let _ = w.add_card.save_draft();
                self.close_editor(w, &sender);
                sender.input(Msg::QuitSent);
                return;
            }
            Msg::QuitSent => {
                let waiting = |c: &Completing| matches!(c, Completing::Waiting(_));
                let checked: Vec<String> = (self.completing.iter())
                    .filter(|(_, c)| waiting(c))
                    .map(|(href, _)| href.clone())
                    .collect();
                for href in checked {
                    self.send_complete(&sender, href);
                }
                let deletes = join_all(self.hidden.keys().map(|href| client::delete(href)));
                let settled = client::settled();
                sender.oneshot_command(async move {
                    let mut answered = pin!(async {
                        deletes.await;
                        settled.await;
                    });
                    if timeout(QUIT_WAIT, &mut answered).await.is_err() {
                        client::leave();
                        let _ = timeout(LEAVE_WAIT, answered).await;
                    }
                    Cmd::Closed
                });
                return;
            }
            Msg::ShowWindow => w.window.present(),
            Msg::TrayClick => {
                if w.window.is_visible() && w.window.is_active() {
                    self.hide(w, &sender);
                } else {
                    w.window.present();
                }
            }
        }
        self.render(w, &sender, passive);
    }

    fn update_cmd_with_view(
        &mut self,
        w: &mut Widgets,
        cmd: Cmd,
        sender: ComponentSender<Self>,
        _root: &adw::ApplicationWindow,
    ) {
        let tx: Tx = sender.input_sender().clone();
        if let Cmd::Added(_, sent, Ok(_)) = &cmd {
            w.add_card.taken(sent);
        }
        match cmd {
            Cmd::Loaded(generation, result) => {
                client::reads_start(false);
                // Read before a typed edit landed, it would put the old words
                // back; the answer to that edit loads again.
                if generation != self.load_generation || w.editor.sending() {
                    return;
                }
                match result {
                    Ok(l) => {
                        self.error = None;
                        let first = !std::mem::replace(&mut self.loaded, true);
                        self.lists = l.lists;
                        self.open = l.open;
                        if let Some(Settings { .. }) = &self.settings {}
                        ui::set_location_note(l.status.location.as_deref());
                        self.status = Some(l.status);
                        self.links = l.links;
                        self.settle();
                        if let Some(href) = &self.editing {
                            w.editor.read(self.find(href));
                        }
                        w.add_card.set_lists(
                            &self.lists,
                            &self.prefs.archived,
                            self.prefs.sunday_first,
                        );
                        if first {
                            w.add_card.send_waiting();
                        }
                        // The view saved on quitting may be the inbox list.
                        self.nav = model::canonical_nav(self.nav.clone(), &self.lists);
                        if let Nav::List(href) = &self.nav
                            && !self.lists.iter().any(|x| &x.href == href)
                        {
                            self.nav = self.prefs.home();
                        }
                    }
                    Err(e) => self.error = Some(e),
                }
                if self.page() == "tasks" && std::mem::take(&mut self.add_once_loaded) {
                    self.show_add_again(w, &sender);
                    return;
                }
            }
            Cmd::CompletedLoaded(generation, result) => {
                if generation != self.completed_generation || w.editor.sending() {
                    return;
                }
                match result {
                    Ok(c) => {
                        self.completed = Some(c);
                        self.settle();
                    }
                    Err(e) => toast(w, &e),
                }
            }
            Cmd::BlocksLoaded(generation, result) => {
                if generation != self.blocks_generation {
                    return;
                }
                match result {
                    Ok(b) => self.blocks = b,
                    Err(e) => toast(w, &e),
                }
            }
            Cmd::EventsLoaded(generation, day, result) => {
                if generation != self.blocks_generation {
                    return;
                }
                // Not a toast: an asstd older than this window has no such
                // method until it is restarted (#23), and the day still works.
                match result {
                    Ok(events) => {
                        self.events.insert(day, events);
                    }
                    Err(e) => eprintln!("asst-gtk: events on {day}: {e}"),
                }
            }
            Cmd::Changed => {
                self.reload(&sender);
                return;
            }
            Cmd::Zone => {
                // Read again, as the CLI does for each command.
                if pickers::follow_zone(&mut self.zone, asst_core::time::local_zone()) {
                    // Every date and time on screen is read in it.
                    self.shown = 0;
                }
            }
            Cmd::Status(s) => {
                let was_signed_out = self
                    .status
                    .as_ref()
                    .is_some_and(|x| x.state == SyncState::NoAccount);
                if was_signed_out && s.state != SyncState::NoAccount {
                    self.reload(&sender);
                }
                ui::set_location_note(s.location.as_deref());
                self.status = Some(s);
            }
            Cmd::LoginDone(ok, message) => {
                self.signing_in = None;
                if ok {
                    toast(w, "Signed in");
                    self.sign_in_error = None;
                    self.reload(&sender);
                    sender.oneshot_command(async { Cmd::Settings(client::settings().await) });
                } else {
                    self.sign_in_error = Some(message);
                }
            }
            Cmd::LoginUrl(result) => match result {
                Ok(url) => {
                    self.signing_in = Some(url.clone());
                    gtk::UriLauncher::new(&url).launch(
                        Some(&w.window),
                        None::<&gio::Cancellable>,
                        |_| {},
                    );
                }
                Err(e) => {
                    self.signing_in = None;
                    self.sign_in_error = Some(e);
                }
            },
            Cmd::Settings(result) => match result {
                Ok(s) => self.take_settings(w, s, &sender),
                Err(e) => {
                    if self.settings.is_some() {
                        toast(w, &e);
                    }
                }
            },
            Cmd::Preferences(result) => {
                // Asked twice before the first answer: one dialog.
                if w.preferences.as_ref().is_some_and(settings::Open::is_up) {
                    return;
                }
                // Unanswered, the dialog opens on the last copy.
                if let Ok(s) = result {
                    self.take_settings(w, s, &sender);
                }
                w.preferences = Some(settings::open(
                    &w.window,
                    settings::Ctx {
                        settings: self.settings.clone(),
                        status: w.status.clone(),
                        prefs: self.prefs.clone(),
                        linked: !self.links.is_empty(),
                    },
                    tx.clone(),
                ));
            }
            Cmd::Refused(raw, daemon) => {
                eprintln!("asst-gtk: asstd refused a setting: {raw}");
                let why = settings::plain_refusal(&raw);
                if let Some(s) = daemon {
                    self.take_settings(w, s, &sender);
                }
                let said = w
                    .preferences
                    .as_ref()
                    .is_some_and(|p| p.refused(&why, self.settings.as_ref()));
                if !said {
                    // The change it answers may have a toast saying it
                    // happened.
                    if let Some(last) = self.edit_toast.take() {
                        last.dismiss();
                    }
                    toast(w, &why);
                }
            }
            Cmd::Toast(result) => match result {
                Ok(text) if !text.is_empty() => toast(w, &text),
                Ok(_) => {}
                Err(e) => {
                    toast(w, &e);
                    self.reload(&sender);
                }
            },
            Cmd::Deleted(href, result) => {
                if let Err(e) = result {
                    // Gone already is what he asked for.
                    if e != StoreError::NotFound(href.clone()).to_string() {
                        toast(w, &e);
                    }
                    self.unhide(&sender, &href);
                    self.reload(&sender);
                }
            }
            Cmd::Typed(edit, result) => {
                let here = w.editor.answered(&edit, result.is_ok());
                match result {
                    Ok(()) => {
                        if let Some(back) = edit.back() {
                            let lost = Lost::new(&back.uid, back.field(), &back.text());
                            let task = self.find_uid(&back.uid).map(|t| &*t.task.summary);
                            offer(w, self.delete_held(), lost, task, move || {
                                tx.emit(Msg::TakeBack(Box::new(back.clone())));
                            });
                        }
                    }
                    Err(e) if here => toast(w, &e),
                    Err(_) => {
                        let (window, text) = (w.window.downgrade(), edit.text());
                        let said = format!("Not saved: {}", quoted(&text));
                        stay(w, self.delete_held(), &said, "Copy Text", move || {
                            if let Some(window) = window.upgrade() {
                                window.clipboard().set_text(&text);
                            }
                        });
                    }
                }
                self.reload(&sender);
            }
            Cmd::Replaced(old) => {
                sender.oneshot_command(async move {
                    let task = client::known(&old.uid).await;
                    Cmd::ReplacedIn(old, task.map(|t| t.map(Box::new)))
                });
                return;
            }
            Cmd::ReplacedIn(old, task) => {
                let task = match &task {
                    Ok(None) => return,
                    Ok(Some(t)) => Some(&**t),
                    Err(_) => self.find_uid(&old.uid),
                };
                if task.is_some_and(|t| self.hidden.contains_key(&t.href)) {
                    self.under_delete.push(old);
                } else {
                    let lost = Lost::new(&old.uid, old.field, &old.text);
                    let task = task.map(|t| &*t.task.summary);
                    offer(w, self.delete_held(), lost, task, move || {
                        tx.emit(Msg::Restore(old.clone()));
                    });
                }
            }
            Cmd::Restored(old, sent, result) => {
                match result {
                    // What was typed since the press has replaced them again.
                    Ok(_) if self.times_sent(&old) != sent => {
                        sender.command_sender().emit(Cmd::Replaced(old));
                    }
                    Ok(done) => {
                        if let Some(row) = done.kept {
                            let title = &*done.task.task.summary;
                            let title = (done.field == TextField::Title).then_some(title);
                            let his = ReplacedText {
                                row,
                                text: done.was,
                                ..old
                            };
                            taken(w, title, move || tx.emit(Msg::Restore(his.clone())));
                        }
                    }
                    Err(e) => {
                        toast(w, &e);
                        sender.command_sender().emit(Cmd::Replaced(old));
                    }
                }
                self.reload(&sender);
            }
            Cmd::ListDeleted(href, result) => match result {
                // Only a delete that went through forgets the list's place,
                // icon and archive entry: a refused one leaves them be.
                Ok(text) => {
                    if self.prefs.forget_list(&href) {
                        self.prefs.save();
                    }
                    toast(w, &text);
                }
                Err(e) => {
                    toast(w, &e);
                    self.reload(&sender);
                }
            },
            Cmd::Completed(href, result) => match result {
                Ok(t) if t.task.is_open() => {
                    let next = t
                        .task
                        .due
                        .as_ref()
                        .map(|d| fmt::due_label(d, self.now()))
                        .unwrap_or_default();
                    toast(
                        w,
                        &format!("Completed {} · next {next}", quoted(&t.task.summary)),
                    );
                }
                Ok(t) => {
                    let toast_widget = adw::Toast::builder()
                        .title(glib::markup_escape_text(&format!(
                            "Completed {}",
                            quoted(&t.task.summary)
                        )))
                        .button_label("Undo")
                        .timeout(4)
                        .build();
                    let href = t.href.clone();
                    toast_widget
                        .connect_button_clicked(move |_| tx.emit(Msg::Reopen(href.clone())));
                    add_toast(w, toast_widget);
                }
                Err(e) => {
                    self.completing.remove(&href);
                    toast(w, &e);
                }
            },
            Cmd::Added(implicit, sent, result) => match result {
                Ok(a) if a.existed => toast(
                    w,
                    &format!("Already there: {}", quoted(&a.task.task.summary)),
                ),
                // Added by leaving the card: say so, and let it be taken back.
                Ok(a) if implicit => {
                    let t = &a.task;
                    let toast = adw::Toast::builder()
                        .title(glib::markup_escape_text(&format!(
                            "Added {} to {}",
                            quoted(&t.task.summary),
                            t.list_name
                        )))
                        .button_label("Undo")
                        .timeout(5)
                        .build();
                    let (tx, href) = (tx.clone(), t.href.clone());
                    toast.connect_button_clicked(move |_| tx.emit(Msg::Unadd(href.clone())));
                    add_toast(w, toast);
                }
                Ok(a) => {
                    // Show where it went when that isn't this view.
                    let t = &a.task;
                    let here = match &self.nav {
                        Nav::List(h) => &t.list == h,
                        Nav::Inbox => model::inbox(&self.lists).is_some_and(|l| l.href == t.list),
                        Nav::Today => t
                            .task
                            .due
                            .as_ref()
                            .is_some_and(|d| d.local_date(self.zone) <= self.now().date_naive()),
                        // Day's tray holds what is due by the day on view, and
                        // the undated only while their section is unfolded.
                        Nav::Day => t.task.due.as_ref().map_or(self.no_date_open, |d| {
                            d.local_date(self.zone) <= self.day_day
                        }),
                        _ => true,
                    };
                    if !here {
                        let where_ = match &t.task.due {
                            Some(d) => {
                                format!("{}, {}", t.list_name, fmt::due_label(d, self.now()))
                            }
                            None => t.list_name.clone(),
                        };
                        toast(w, &format!("Added to {where_}"));
                    }
                }
                Err(e) => {
                    let title = quoted(&sent.spec.text);
                    let shown = w.add_card.put_back(*sent);
                    let said = if self.adding.is_none() {
                        format!("Not added, but kept in the add card: {e}")
                    } else if !shown {
                        format!(
                            "{title} was not added, but goes again when you leave the card: {e}"
                        )
                    } else {
                        e
                    };
                    toast(w, &said);
                }
            },
            Cmd::Opened(result) => match result {
                Ok(t) => {
                    let href = t.href.clone();
                    if !self
                        .open
                        .iter()
                        .chain(self.completed.iter().flatten())
                        .any(|x| x.href == href)
                    {
                        if t.task.is_open() {
                            self.open.push(t.clone());
                        } else if let Some(c) = self.completed.as_mut() {
                            c.push(t.clone());
                        }
                    }
                    if !self.in_view(&href) {
                        self.close_editor(w, &sender);
                        self.nav = model::canonical_nav(Nav::List(t.list.clone()), &self.lists);
                        self.prefs.view = self.nav.key();
                        if !t.task.is_open() {
                            let mut opts = self.prefs.view_opts(&self.nav);
                            opts.show_completed = true;
                            self.prefs.views.insert(self.nav.key(), opts);
                        }
                        self.prefs.save();
                    }
                    self.open_editor(w, &sender, href);
                }
                Err(e) => toast(w, &e),
            },
            Cmd::ListSaved(icon, result, tied) => {
                match result {
                    Ok(l) => {
                        if icon.is_some() {
                            self.set_list_icon(&l.href, icon.as_deref());
                        }
                        if !self.lists.iter().any(|x| x.href == l.href) {
                            self.lists.push(l.clone());
                            self.nav = Nav::List(l.href.clone());
                        }
                        self.reload(&sender);
                    }
                    Err(e) => toast(w, &e),
                }
                match tied {
                    Ok(text) if !text.is_empty() => toast(w, &text),
                    Ok(_) => {}
                    Err(e) => toast(w, &e),
                }
            }
            Cmd::SnoozeAsk(href, result, buttons) => match result {
                Ok(t) if t.task.is_open() => {
                    let buttons = buttons
                        .or_else(|| self.settings.as_ref().map(|s| s.snooze.clone()))
                        .unwrap_or_else(|| asst_core::config::DEFAULT_SNOOZE.to_vec());
                    crate::snooze::present(
                        &t.task.summary,
                        &buttons,
                        Box::new(move |at, done| {
                            let href = href.clone();
                            client::call(async move { client::snooze(&href, at).await }, done);
                        }),
                    );
                }
                // Done in the meantime: nothing left to ring.
                Ok(_) => {}
                Err(e) => toast(w, &e),
            },
            Cmd::MovedToNew(result) => match result {
                Ok((list, moved)) => {
                    match moved {
                        Ok(t) => toast(w, &moved_to(&t.task.summary, &list.name)),
                        Err(e) => toast(w, &e),
                    }
                    self.reload(&sender);
                }
                Err(e) => toast(w, &e),
            },
            Cmd::ListMade(result) => match result {
                Ok(l) => {
                    if !self.lists.iter().any(|x| x.href == l.href) {
                        self.lists.push(l.clone());
                    }
                    w.add_card.list_made(&l);
                    self.reload(&sender);
                }
                Err(e) => {
                    w.add_card.list_failed();
                    toast(w, &e);
                }
            },
            Cmd::Places(result) => match result {
                Ok(places) => w.editor.show_places(places),
                Err(e) => toast(w, &e),
            },
            Cmd::Ics(href, result) => match result {
                Ok(ics) => {
                    let name = self
                        .find(&href)
                        .map_or_else(|| "task".to_string(), |t| file_name(&t.task.summary));
                    let filter = gtk::FileFilter::new();
                    filter.set_name(Some("iCalendar"));
                    filter.add_pattern("*.ics");
                    let filters = gio::ListStore::new::<gtk::FileFilter>();
                    filters.append(&filter);
                    let dialog = gtk::FileDialog::builder()
                        .title("Save as iCalendar")
                        .initial_name(format!("{name}.ics"))
                        .filters(&filters)
                        .build();
                    let sender = sender.clone();
                    dialog.save(Some(&w.window), None::<&gio::Cancellable>, move |file| {
                        let Some(path) = file.ok().and_then(|f| f.path()) else {
                            return;
                        };
                        let said = std::fs::write(&path, ics.as_bytes())
                            .map(|()| format!("Saved {}", path.display()))
                            .map_err(|e| format!("Couldn't save {}: {e}", path.display()));
                        sender.oneshot_command(async move { Cmd::Toast(said) });
                    });
                }
                Err(e) => toast(w, &e),
            },
            Cmd::Closed => {
                w.add_card.keep_on_disk();
                self.hidden.clear();
                w.quitting.set(true);
                w.tray = None;
                w.window.close();
                relm4::main_application().quit();
                return;
            }
        }
        self.render(w, &sender, true);
    }
}

impl Window {
    /// Show a task whose delete was undone or failed.
    fn unhide(&mut self, sender: &ComponentSender<Self>, href: &str) {
        self.hidden.remove(href);
        // asstd is asked again about each, so one whose task was deleted
        // meanwhile is dropped then.
        for old in self.under_delete.drain(..) {
            sender.command_sender().emit(Cmd::Replaced(old));
        }
    }

    /// Whether a delete waits for its toast to end.
    fn delete_held(&self) -> bool {
        self.hidden.values().any(Option::is_some)
    }

    fn now(&self) -> DateTime<Tz> {
        Utc::now().with_timezone(&self.zone)
    }

    /// The top-visible minute of the day scroller, to pin across a zoom.
    fn top_visible_hold(&self) -> Option<(f64, f64)> {
        crate::daygrid::scroll_top_minute(crate::daygrid::DayStep::Day, self.prefs.day_zoom)
    }

    /// What the views are made of: the lists, the sidebar's in its order
    /// first and archived ones after, and tasks not deleted a moment ago
    /// nor in an archived list, unless it is the list on view.
    fn view_data(&self) -> (Vec<ListView>, Vec<TaskView>, Option<Vec<TaskView>>) {
        let lists = self.ordered_lists();
        let kept = |t: &&TaskView| {
            !self.hidden.contains_key(&t.href)
                && (!self.prefs.is_archived(&t.list, &self.lists)
                    || self.nav == Nav::List(t.list.clone()))
        };
        let open = self.open.iter().filter(kept).cloned().collect();
        let completed = self
            .completed
            .as_ref()
            .map(|c| c.iter().filter(kept).cloned().collect());
        (lists, open, completed)
    }

    /// The sidebar's lists in its order, the archived ones after.
    fn ordered_lists(&self) -> Vec<ListView> {
        let mut lists = self.prefs.arrange(&self.lists);
        lists.extend(
            self.lists
                .iter()
                .filter(|l| self.prefs.is_archived(&l.href, &self.lists))
                .cloned(),
        );
        lists
    }

    /// `ordered_lists` less the archived ones, but for the list on view: a
    /// task there can stay in it, and its menu and title need it.
    fn view_pickable(&self) -> Vec<ListView> {
        let on_view = match &self.nav {
            Nav::List(href) => Some(href.as_str()),
            _ => None,
        };
        model::pickable_lists(&self.ordered_lists(), &self.prefs.archived, on_view)
    }

    /// Open tasks, but for those deleted a moment ago.
    fn visible_open(&self) -> Vec<TaskView> {
        self.open
            .iter()
            .filter(|t| !self.hidden.contains_key(&t.href))
            .cloned()
            .collect()
    }

    fn find(&self, href: &str) -> Option<&TaskView> {
        self.open
            .iter()
            .chain(self.completed.iter().flatten())
            .find(|t| t.href == href)
    }

    /// A task by its UID, which a move to another list keeps and its href
    /// does not.
    fn find_uid(&self, uid: &str) -> Option<&TaskView> {
        self.open
            .iter()
            .chain(self.completed.iter().flatten())
            .find(|t| t.task.uid == uid)
    }

    fn in_view(&self, href: &str) -> bool {
        let (lists, open, completed) = self.view_data();
        let data = Data {
            lists: &lists,
            open: &open,
            completed: completed.as_deref(),
            sunday_first: self.prefs.sunday_first,
        };
        model::plan(
            &self.nav,
            &data,
            &self.prefs.view_opts(&self.nav),
            self.now(),
        )
        .iter()
        .any(|s| s.tasks.iter().any(|t| t.href == href))
    }

    fn needs_completed(&self) -> bool {
        self.nav == Nav::Completed || self.prefs.view_opts(&self.nav).show_completed
    }

    /// The daemon's settings as it has them now.
    fn take_settings(&mut self, w: &Widgets, s: Settings, sender: &ComponentSender<Self>) {
        w.add_card.set_default_reminder(s.default_reminder());
        // Another list is the inbox: the Inbox view, its tile's list and
        // the add card's chip are all of the old one until the lists are
        // read again.
        let moved = self
            .settings
            .as_ref()
            .is_some_and(|old| old.inbox != s.inbox);
        self.settings = Some(s);
        if moved {
            self.reload(sender);
        }
    }

    fn reload(&mut self, sender: &ComponentSender<Self>) {
        self.load_generation += 1;
        let generation = self.load_generation;
        sender.oneshot_command(async move {
            let result = async {
                Ok(Loaded {
                    lists: client::lists().await?,
                    open: client::tasks(&query(View::Open)).await?,
                    status: client::status().await?,
                    // A daemon that can't say is not a failed load.
                    links: client::links().await.unwrap_or_default(),
                })
            }
            .await;
            Cmd::Loaded(generation, result)
        });
        if self.needs_completed() || self.completed.is_some() {
            self.reload_completed(sender);
        }
        if self.nav == Nav::Day {
            let day = self.day_day;
            self.reload_blocks(sender, day);
        }
    }

    fn reload_completed(&mut self, sender: &ComponentSender<Self>) {
        self.completed_generation += 1;
        let generation = self.completed_generation;
        sender.oneshot_command(async move {
            let q = Query {
                limit: Some(500),
                ..query(View::Completed)
            };
            Cmd::CompletedLoaded(generation, client::tasks(&q).await)
        });
    }

    /// The plan of the day on view, its blocks laid out around the day's
    /// timed events, which share their lane.
    fn day_on_view(&self, open: &[TaskView], now: DateTime<Tz>) -> model::DayPlan {
        let mut day = model::day_plan(open, &self.prefs.plan, now, self.day_day);
        let timed =
            crate::events::timed(self.events_on(self.day_day), self.day_day, now.timezone());
        day.beside_events(&crate::events::spans(&timed));
        day
    }

    /// The events to draw on `day`: none until that day's have arrived.
    fn events_on(&self, day: chrono::NaiveDate) -> &[asst_core::api::EventView] {
        self.events.get(&day).map_or(&[], Vec::as_slice)
    }

    /// The week around the day on view, each day's plan laid out around
    /// its timed events, as Week draws it.
    fn week_on_view(&self, open: &[TaskView], now: DateTime<Tz>) -> Vec<crate::week::WeekDay> {
        model::week_days(self.day_day, self.prefs.sunday_first)
            .into_iter()
            .map(|d| {
                let events = self.events_on(d).to_vec();
                let mut plan = model::day_plan(open, &self.prefs.plan, now, d);
                let timed = crate::events::timed(&events, d, now.timezone());
                plan.beside_events(&crate::events::spans(&timed));
                crate::week::WeekDay { plan, events }
            })
            .collect()
    }

    /// At midnight, or after a sleep across one, move what was on today to
    /// the new day: the day on view, and an add card with nothing in it. A
    /// day stepped to stays. Not under a drag or while something is typed,
    /// which belong to the day they began on; the next `render` after them
    /// moves it.
    fn follow_today(&mut self, w: &Widgets, sender: &ComponentSender<Self>) {
        let today = self.now().date_naive();
        if today == self.today {
            return;
        }
        let typing = (self.editing.is_some() && w.editor.typing())
            || (self.adding.is_some() && w.add_card.holds_draft());
        if typing || dragging() {
            // The day stays, but is no longer called today.
            w.add_card.redate();
            self.dirty = true;
            return;
        }
        let was = std::mem::replace(&mut self.today, today);
        let day = day_after_midnight(self.day_day, was, today);
        if let Some(adding) = &self.adding {
            let inbox = model::inbox(&self.lists).map(|l| l.href.as_str());
            let adds = |today, viewed| add_target(&self.nav, inbox, today, viewed);
            let old = adds(was, self.day_day);
            let target = target_after_midnight(adding, was, today, &old, adds(today, day));
            w.add_card.set_target(target.clone());
            self.adding = Some(target);
        }
        if day != self.day_day {
            self.day_day = day;
            if self.nav == Nav::Day {
                self.reload_blocks(sender, day);
            }
        }
        self.say_whether_the_card_moves(w);
    }

    /// Tell the add card if its day moves on at midnight.
    fn say_whether_the_card_moves(&self, w: &Widgets) {
        let inbox = model::inbox(&self.lists).map(|l| l.href.as_str());
        let moves = self.adding.as_ref().is_some_and(|adding| {
            moves_at_midnight(adding, &self.nav, inbox, self.today, self.day_day)
        });
        w.add_card.moves_with(moves.then_some(self.today));
    }

    /// Load the events of the day on view, or of its week, then pull the
    /// day from ActivityWatch and load its `blocks`. The week draws no
    /// tracked time, so it asks ActivityWatch for nothing.
    fn reload_blocks(&mut self, sender: &ComponentSender<Self>, day: chrono::NaiveDate) {
        use asst_core::api::BlockRange;
        use asst_core::track::day_window;

        self.day_day = day;
        self.blocks_generation += 1;
        let generation = self.blocks_generation;
        let days = if self.prefs.day_week {
            model::week_days(day, self.prefs.sunday_first).to_vec()
        } else {
            vec![day]
        };
        for d in days {
            sender.oneshot_command(async move {
                Cmd::EventsLoaded(generation, d, client::events(d).await)
            });
        }
        if self.prefs.day_week {
            return;
        }
        sender.oneshot_command(async move {
            // Best effort: the window still shows whatever is already stored.
            if let Err(e) = client::track_ingest(&day.to_string()).await {
                eprintln!("asst-gtk: track ingest {day}: {e}");
            }
            let range = day_window(&day.to_string()).map(|(_, start, end)| {
                let s = chrono::DateTime::parse_from_rfc3339(&start)
                    .map(|t| t.timestamp_millis())
                    .unwrap_or(0);
                let e = chrono::DateTime::parse_from_rfc3339(&end)
                    .map(|t| t.timestamp_millis())
                    .unwrap_or(0);
                BlockRange { start: s, end: e }
            });
            let result = match range {
                Ok(r) => client::blocks(r).await,
                Err(e) => Err(e.to_string()),
            };
            Cmd::BlocksLoaded(generation, result)
        });
    }

    /// Drop bookkeeping the new data has made moot.
    fn settle(&mut self) {
        let open: HashMap<&str, &TaskView> =
            self.open.iter().map(|t| (t.href.as_str(), t)).collect();
        let rolled = &mut self.rolled;
        self.completing.retain(|href, c| match c {
            Completing::Waiting(_) => open.contains_key(href.as_str()),
            Completing::Sent(due) => {
                let now = open.get(href.as_str());
                if now.is_some_and(|t| t.task.due != *due && t.task.is_open()) {
                    // A repeating task, on to its next date.
                    rolled.insert(href.clone());
                }
                now.is_some_and(|t| t.task.due == *due && t.task.is_open())
            }
        });
        let known: HashSet<&str> = self
            .open
            .iter()
            .chain(self.completed.iter().flatten())
            .map(|t| t.href.as_str())
            .collect();
        self.hidden.retain(|h, _| known.contains(h.as_str()));
        self.selected.retain(|h| known.contains(h.as_str()));
    }

    /// The window's size for next time, while it has one.
    fn remember_size(&mut self, w: &Widgets) {
        if !w.window.is_visible() {
            return;
        }
        self.prefs.maximized = w.window.is_maximized();
        if !self.prefs.maximized {
            let (width, height) = w.window.default_size();
            self.prefs.width = width;
            self.prefs.height = height;
        }
        self.prefs.save();
    }

    /// Into the tray. Typing is saved, and deletes held for undo go through
    /// now, since their toasts go with the window.
    fn hide(&mut self, w: &Widgets, sender: &ComponentSender<Self>) {
        self.remember_size(w);
        let _ = w.add_card.save_draft();
        self.adding = None;
        self.add_folding = false;
        self.add_once_loaded = false;
        self.close_editor(w, sender);
        for toast in self.hidden.values().flatten() {
            toast.dismiss();
        }
        w.window.set_visible(false);
    }

    /// The add card, open where `target` says (or where this view adds).
    fn show_add(
        &mut self,
        w: &mut Widgets,
        sender: &ComponentSender<Self>,
        target: Option<Target>,
    ) {
        self.close_editor(w, sender);
        self.follow_today(w, sender);
        let target = target.unwrap_or_else(|| self.default_target());
        if self.adding.as_ref() != Some(&target) {
            // A closed card holds only what asstd did not add, to be shown
            // again before it is sent again.
            if self.adding.is_some() {
                let _ = w.add_card.save_draft();
            }
            w.add_card.open(target.clone());
        }
        self.adding = Some(target);
        self.say_whether_the_card_moves(w);
        // Its chips tell of asstd's default reminder, which `asst settings`
        // can change without this window hearing of it.
        sender.oneshot_command(async {
            match client::settings().await {
                Ok(s) => Cmd::Settings(Ok(s)),
                Err(_) => Cmd::Toast(Ok(String::new())),
            }
        });
        self.add_folding = false;
        self.shown = 0;
        self.render(w, sender, false);
        if !w.add_card.has_focus() {
            w.add_card.focus();
        }
        motion::follow(&w.add_card.root);
    }

    /// `show_add` for a call from outside the window, which may find it in
    /// any state: a card already open stays where it is, and what covers the
    /// card or holds the keyboard makes way. An open dialog stays, since
    /// closing one drops what was typed in it; the card is ready behind it.
    fn show_add_again(&mut self, w: &mut Widgets, sender: &ComponentSender<Self>) {
        ui::close_popovers();
        if std::mem::take(&mut self.add_folding) {
            self.adding = None;
        }
        if w.outer.is_collapsed() {
            w.outer.set_show_sidebar(false);
        }
        let open = still_open(
            self.adding.as_ref(),
            w.add_card.holds_draft(),
            self.now().date_naive(),
        );
        self.show_add(w, sender, open);
        if let Some(dialog) = w.window.visible_dialog() {
            let card = w.add_card.clone();
            dialog.connect_closed(move |_| {
                if card.root.is_mapped() {
                    card.focus();
                }
            });
        }
    }

    /// The page of `Widgets::stack` to show: the tasks, or what stands in
    /// for them.
    fn page(&self) -> &'static str {
        let signed_out = self
            .status
            .as_ref()
            .is_some_and(|s| s.state == SyncState::NoAccount);
        if self.error.is_some() {
            "error"
        } else if signed_out {
            "signin"
        } else if !self.loaded {
            "loading"
        } else {
            "tasks"
        }
    }

    /// A list's icon, or none; kept with the window's prefs.
    fn set_list_icon(&mut self, href: &str, icon: Option<&str>) {
        let was = self.prefs.list_icons.get(href).map(String::as_str);
        if was == icon {
            return;
        }
        match icon {
            Some(i) => self
                .prefs
                .list_icons
                .insert(href.to_string(), i.to_string()),
            None => self.prefs.list_icons.remove(href),
        };
        self.prefs.save();
        self.shown = 0;
    }

    fn default_target(&self) -> Target {
        add_target(
            &self.nav,
            model::inbox(&self.lists).map(|l| l.href.as_str()),
            self.now().date_naive(),
            self.day_day,
        )
    }

    /// Open a task in place, closing the one open before.
    fn open_editor(&mut self, w: &Widgets, sender: &ComponentSender<Self>, href: String) {
        self.cursor = Some(href.clone());
        if self.editing.as_deref() == Some(href.as_str()) {
            // Opened again while folding: grow back.
            if self.folding.take().is_some() {
                w.editor.expand();
            }
            return;
        }
        let Some(t) = self.find(&href).cloned() else {
            return;
        };
        if self.close_editor(w, sender) && w.editor.typing() {
            // Still in the last task's title: let go, or the view would hold
            // off moving the editor to this one.
            gtk::prelude::GtkWindowExt::set_focus(&w.window, None::<&gtk::Widget>);
        }
        w.editor.fold();
        w.editor
            .show(&t, &self.pickable(Some(&t.list)), self.prefs.sunday_first);
        self.editing = Some(href);
        self.expand = true;
        self.refocus = Refocus::Editor;
        self.shown = 0;
    }

    /// Close the open task the way it opened: the card shrinks to a row,
    /// then the row takes its place.
    fn fold_editor(&mut self, w: &Widgets, sender: &ComponentSender<Self>) {
        let Some(href) = self.editing.clone() else {
            return;
        };
        if self.folding.is_some() {
            return;
        }
        let wait = w.editor.collapse();
        if wait.is_zero() {
            if self.close_editor(w, sender) {
                self.refocus = Refocus::Row;
            }
            return;
        }
        self.folding = Some(href.clone());
        let tx = sender.input_sender().clone();
        glib::timeout_add_local_once(wait, move || tx.emit(Msg::Folded(href)));
    }

    /// Rebuilds for the daemon's news wait `d`, while something animates.
    fn hold(&mut self, sender: &ComponentSender<Self>, d: Duration) {
        let until = Instant::now() + d;
        if d.is_zero() || self.settle_until.is_some_and(|u| u >= until) {
            return;
        }
        self.settle_until = Some(until);
        let tx = sender.input_sender().clone();
        glib::timeout_add_local_once(d, move || tx.emit(Msg::Resume));
    }

    /// Close the task open in place, keeping what was typed. Whether one was.
    fn close_editor(&mut self, w: &Widgets, sender: &ComponentSender<Self>) -> bool {
        self.folding = None;
        self.expand = false;
        let Some(href) = self.editing.take() else {
            return false;
        };
        for edit in w.editor.close() {
            // Into the row now, to the daemon next.
            self.apply_typed(&edit);
            sender.input(Msg::Typed(Box::new(edit)));
        }
        self.cursor = Some(href);
        self.shown = 0;
        true
    }

    /// Typed text into the copy rows are drawn from, ahead of the daemon's
    /// answer: a row rebuilt in between would flash the old words.
    fn apply_typed(&mut self, edit: &TypedEdit) {
        let mut tasks = (self.open.iter_mut()).chain(self.completed.iter_mut().flatten());
        if let Some(t) = tasks.find(|t| t.href == edit.href) {
            put_typed(&mut t.task, &edit.change);
        }
    }

    /// How often a typed text was sent for the field that `old` was in.
    fn times_sent(&self, old: &ReplacedText) -> u32 {
        let field = (old.uid.clone(), old.field);
        self.sent.get(&field).copied().unwrap_or_default()
    }

    fn send_typed(&mut self, sender: &ComponentSender<Self>, edit: Box<TypedEdit>) {
        self.apply_typed(&edit);
        let field = (edit.uid.clone(), edit.field());
        *self.sent.entry(field).or_default() += 1;
        let edited = client::edit_moved(&edit.href, &edit.uid, &edit.change);
        sender.oneshot_command(async move {
            let r = edited.await.map(|_| ());
            Cmd::Typed(edit, r)
        });
    }

    fn toggle_selected(&mut self, href: &str) {
        if !self.selected.remove(href) {
            self.selected.insert(href.to_string());
        }
    }

    fn check(&mut self, sender: &ComponentSender<Self>, href: String, done: bool) {
        if done {
            if self.completing.contains_key(&href) || !self.open.iter().any(|t| t.href == href) {
                return;
            }
            if self.prefs.complete_later {
                self.serial += 1;
                let serial = self.serial;
                self.completing
                    .insert(href.clone(), Completing::Waiting(serial));
                let tx: Tx = sender.input_sender().clone();
                glib::timeout_add_local_once(Duration::from_millis(1200), move || {
                    tx.emit(Msg::CompleteNow(href, serial))
                });
            } else {
                self.send_complete(sender, href);
            }
        } else if matches!(self.completing.get(&href), Some(Completing::Waiting(_))) {
            self.completing.remove(&href);
        } else if !self.open.iter().any(|t| t.href == href) {
            sender.input(Msg::Reopen(href));
        }
    }

    fn mark_sent(&mut self, href: &str) {
        let due = self
            .open
            .iter()
            .find(|t| t.href == href)
            .and_then(|t| t.task.due.clone());
        self.completing
            .insert(href.to_string(), Completing::Sent(due));
    }

    fn send_complete(&mut self, sender: &ComponentSender<Self>, href: String) {
        self.mark_sent(&href);
        let completed = client::complete(&href);
        sender.oneshot_command(async move { Cmd::Completed(href, completed.await) });
    }

    fn batch(&mut self, w: &Widgets, sender: &ComponentSender<Self>, b: Batch) {
        let hrefs: Vec<String> = self.selected.iter().cloned().collect();
        if hrefs.is_empty() {
            return;
        }
        let n = hrefs.len();
        let tasks: Vec<TaskView> = hrefs.iter().filter_map(|h| self.find(h).cloned()).collect();
        match b {
            Batch::Delete => {
                let toast_widget = adw::Toast::builder()
                    .title(if n == 1 {
                        "Deleted 1 task".to_string()
                    } else {
                        format!("Deleted {n} tasks")
                    })
                    .button_label("Undo")
                    .timeout(5)
                    .build();
                let tx: Tx = sender.input_sender().clone();
                {
                    let (tx, hrefs) = (tx.clone(), hrefs.clone());
                    toast_widget.connect_button_clicked(move |_| {
                        for h in &hrefs {
                            tx.emit(Msg::Undelete(h.clone()));
                        }
                    });
                }
                {
                    let hrefs = hrefs.clone();
                    toast_widget.connect_dismissed(move |_| {
                        for h in &hrefs {
                            tx.emit(Msg::DeleteNow(h.clone()));
                        }
                    });
                }
                for h in hrefs {
                    self.hidden.insert(h, Some(toast_widget.clone()));
                }
                add_toast(w, toast_widget);
            }
            Batch::Complete => {
                let completed = client::complete_all(hrefs);
                sender.oneshot_command(async move {
                    Cmd::Toast(completed.await.map(|()| {
                        if n == 1 {
                            "Completed 1 task".into()
                        } else {
                            format!("Completed {n} tasks")
                        }
                    }))
                });
            }
            Batch::Priority(level) => {
                let edits: Vec<(String, Change)> = tasks
                    .iter()
                    .map(|t| {
                        (
                            t.href.clone(),
                            Change {
                                priority: Some(level),
                                ..Change::default()
                            },
                        )
                    })
                    .collect();
                let edited = client::edit_all(edits);
                sender.oneshot_command(
                    async move { Cmd::Toast(edited.await.map(|()| String::new())) },
                );
            }
            Batch::Date(date) => {
                let zone = self.zone;
                let edits = tasks
                    .iter()
                    .map(|t| {
                        (
                            t.href.clone(),
                            Change {
                                due: Some(Some(model::on_date(t.task.due.as_ref(), date, zone))),
                                ..Change::default()
                            },
                        )
                    })
                    .collect();
                sender.input(Msg::EditMany(edits));
            }
            Batch::Move(list) => {
                let change = Change {
                    list: Some(list),
                    ..Change::default()
                };
                let edits = hrefs.into_iter().map(|h| (h, change.clone()));
                let edited = client::edit_all(edits.collect());
                sender.oneshot_command(async move {
                    Cmd::Toast(edited.await.map(|()| {
                        if n == 1 {
                            "Moved 1 task".into()
                        } else {
                            format!("Moved {n} tasks")
                        }
                    }))
                });
            }
            Batch::Copy => {
                let mut tasks = tasks;
                // As they are on screen, not as they were picked.
                let place = |t: &TaskView| w.rows.iter().position(|(h, _)| *h == t.href);
                tasks.sort_by_key(|t| place(t));
                w.window
                    .clipboard()
                    .set_text(&model::tasks_markdown(&tasks, self.now()));
                toast(
                    w,
                    &if n == 1 {
                        "Copied 1 task".to_string()
                    } else {
                        format!("Copied {n} tasks")
                    },
                );
            }
        }
        self.select_mode = false;
        self.selected.clear();
    }

    /// The view is a list that was archived.
    fn nav_archived(&self) -> bool {
        matches!(&self.nav, Nav::List(h) if self.prefs.is_archived(h, &self.lists))
    }

    /// The list a view shows, for a list or the inbox.
    fn shown_list(&self) -> Option<&ListView> {
        match &self.nav {
            Nav::List(href) => self.lists.iter().find(|l| &l.href == href),
            Nav::Inbox => model::inbox(&self.lists),
            _ => None,
        }
    }

    fn cursor_task(&self) -> Option<TaskView> {
        let href = self.cursor.as_ref()?;
        self.find(href).cloned()
    }

    /// The day a task is put on the plan for: the day the Day view is
    /// stepped to while it is on screen, else today. `day_day` is kept when
    /// Day is left, so elsewhere it is a day nobody is looking at.
    fn plan_day(&self) -> NaiveDate {
        if self.nav == Nav::Day {
            self.day_day
        } else {
            self.now().date_naive()
        }
    }

    /// Today's planned slot for `href`, for an undo toast to hold.
    fn plan_slot(&self, href: &str, date: NaiveDate) -> Option<(u32, u32)> {
        let t = self.find(href)?;
        self.prefs
            .plan
            .iter()
            .find(|s| s.uid == t.task.uid && s.date == date)
            .map(|s| (s.start, s.duration))
    }

    /// Shows the toast for a change to the window's own state (the day plan,
    /// the sidebar, an archive) in place of the last such toast, so a run of
    /// drags or hides leaves one Undo on screen, not a queue of them to wait
    /// out. Only these: dismissing the others would send a held delete early.
    fn edit_toast(&mut self, w: &Widgets, toast: adw::Toast) {
        if let Some(last) = self.edit_toast.replace(toast.clone()) {
            last.dismiss();
        }
        add_toast(w, toast);
    }

    /// An `edit_toast` whose Undo sends `undo`, which puts back that change
    /// and no other.
    fn undo_toast(&mut self, w: &Widgets, tx: &Tx, text: &str, undo: Msg, secs: u32) {
        let toast = adw::Toast::builder()
            .title(glib::markup_escape_text(text))
            .button_label("Undo")
            .timeout(secs)
            .build();
        let (tx, undo) = (tx.clone(), Cell::new(Some(undo)));
        toast.connect_button_clicked(move |_| {
            if let Some(undo) = undo.take() {
                tx.emit(undo);
            }
        });
        self.edit_toast(w, toast);
    }

    /// The lists a task can go to: not the archived ones, but for the list
    /// that holds the task (see `model::pickable_lists`).
    fn pickable(&self, holding: Option<&str>) -> Vec<ListView> {
        model::pickable_lists(&self.lists, &self.prefs.archived, holding)
    }

    /// The lists with a row in the sidebar, top to bottom.
    fn shown_list_hrefs(&self) -> Vec<String> {
        self.prefs
            .sidebar_lists(&self.lists, &self.nav)
            .into_iter()
            .map(|l| l.href)
            .collect()
    }

    fn nav_order(&self) -> Vec<Nav> {
        model::cycle_order(
            &self.prefs.sidebar_views(),
            &self.prefs.sidebar_lists(&self.lists, &self.nav),
            &self.lists,
        )
    }

    fn key(&mut self, w: &mut Widgets, key: Key, sender: &ComponentSender<Self>) {
        if !matches!(key, Key::Delete) {
            self.pending_d = None;
        }
        let index = self
            .cursor
            .as_ref()
            .and_then(|c| w.rows.iter().position(|(h, _)| h == c));
        let count = w.rows.len();
        // Moving on closes the task open in place; the rebuild then puts
        // the keyboard on the row moved to. The cursor is painted here too:
        // a walk does not rebuild, and `grab_focus` alone never sets
        // `:focus-visible`, so the ring would otherwise stay invisible.
        let move_to = |i: usize, this: &mut Window| {
            if let Some((href, row)) = w.rows.get(i).map(|(h, r)| (h.clone(), r.clone())) {
                if this.close_editor(w, sender) {
                    this.refocus = Refocus::Row;
                } else {
                    for (_, other) in w.rows.iter() {
                        other.remove_css_class("cursor");
                    }
                    row.add_css_class("cursor");
                    row.grab_focus();
                }
                this.cursor = Some(href);
            }
        };
        match key {
            Key::Down if count > 0 => {
                let next = index.map_or(self.gap.unwrap_or(0), |i| i + 1);
                move_to(next.min(count - 1), self);
            }
            Key::Up if count > 0 => {
                let from = index.or(self.gap).unwrap_or(0).min(count);
                move_to(from.saturating_sub(1), self);
            }
            Key::First if count > 0 => move_to(0, self),
            Key::Last if count > 0 => move_to(count - 1, self),
            Key::Down | Key::Up | Key::First | Key::Last => {}
            Key::Add => sender.input(Msg::ShowAdd(None)),
            Key::Find => sender.input(Msg::QuickFind),
            Key::Sync => sender.input(Msg::SyncNow),
            Key::NewList => sender.input(Msg::NewList),
            Key::Shortcuts => sender.input(Msg::Shortcuts),
            Key::Preferences => sender.input(Msg::Preferences),
            Key::Sidebar => sender.input(Msg::ToggleSidebar),
            Key::Close => sender.input(Msg::CloseWindow),
            Key::Quit => sender.input(Msg::Quit),
            Key::Paste => sender.input(Msg::Paste),
            Key::Select => sender.input(Msg::SelectMode(!self.select_mode)),
            Key::Escape => {
                if self.select_mode {
                    sender.input(Msg::SelectMode(false));
                } else if self.editing.is_some() {
                    sender.input(Msg::CloseEditor);
                } else if self.adding.is_some() {
                    w.add_card.leave();
                }
            }
            Key::Reach(to) => w.sidebar.reach(to),
            Key::ToColumn => {
                // An overlaid sidebar would otherwise stay over the column.
                if w.outer.is_collapsed() {
                    w.outer.set_show_sidebar(false);
                }
                w.scroller.grab_focus();
            }
            Key::Step(walk, step) => {
                let next = match walk {
                    Walk::Tiles => model::tile_cycle(&self.prefs.sidebar_views(), &self.nav, step),
                    Walk::Lists => model::list_cycle(
                        &self.prefs.sidebar_lists(&self.lists, &self.nav),
                        &self.lists,
                        &self.nav,
                        step,
                    ),
                    Walk::Both => model::cycle_from(&self.nav_order(), &self.nav, step),
                };
                if let Some(nav) = next {
                    sender.input(Msg::Navigate(nav));
                }
            }
            Key::Go(target) => {
                let nav = match target {
                    Nav0::Inbox => Some(Nav::Inbox),
                    Nav0::Today => Some(Nav::Today),
                    Nav0::Scheduled => Some(Nav::Scheduled),
                    Nav0::Tile(i) => self.prefs.sidebar_views().get(i).cloned(),
                    Nav0::List(i) => self
                        .prefs
                        .sidebar_lists(&self.lists, &self.nav)
                        .get(i)
                        .map(|l| Nav::List(l.href.clone())),
                };
                if let Some(nav) = nav {
                    sender.input(Msg::Navigate(nav));
                }
            }
            Key::Open
            | Key::Toggle
            | Key::Delete
            | Key::Remove
            | Key::Priority(_)
            | Key::Today
            | Key::Tomorrow
            | Key::NextWeek => {
                let Some(t) = self.cursor_task() else { return };
                let today = self.now().date_naive();
                let on = |d: NaiveDate| Change {
                    due: Some(Some(model::on_date(t.task.due.as_ref(), d, self.zone))),
                    ..Change::default()
                };
                match key {
                    Key::Open => sender.input(Msg::Open(t.href)),
                    // Selecting, Space and `x` pick the task rather than
                    // finish it.
                    Key::Toggle if self.select_mode => sender.input(Msg::SelectToggle(t.href)),
                    Key::Toggle => sender.input(Msg::Check(
                        t.href.clone(),
                        t.task.is_open() && !self.completing.contains_key(&t.href),
                    )),
                    Key::Delete | Key::Remove => {
                        if matches!(key, Key::Remove)
                            || self
                                .pending_d
                                .is_some_and(|p| p.elapsed() < Duration::from_millis(800))
                        {
                            self.pending_d = None;
                            if let Some(i) = index {
                                let next = w
                                    .rows
                                    .get(i + 1)
                                    .or_else(|| i.checked_sub(1).and_then(|j| w.rows.get(j)));
                                self.cursor = next.map(|(h, _)| h.clone());
                            }
                            sender.input(Msg::Delete(t.href));
                        } else {
                            self.pending_d = Some(Instant::now());
                        }
                    }
                    Key::Priority(level) => sender.input(Msg::Edit(
                        t.href,
                        Box::new(Change {
                            priority: Some(level),
                            ..Change::default()
                        }),
                    )),
                    Key::Today => sender.input(Msg::Edit(t.href, Box::new(on(today)))),
                    Key::Tomorrow => {
                        sender.input(Msg::Edit(t.href, Box::new(on(today + Days::days(1)))))
                    }
                    Key::NextWeek => {
                        sender.input(Msg::Edit(t.href, Box::new(on(today + Days::days(7)))))
                    }
                    _ => unreachable!(),
                }
            }
            Key::PlanPlace => {
                // The task under the cursor goes on the plan of the day on
                // view (today, away from Day): at its own time, else the
                // first free slot. Any view will do, so a task can be
                // planned from the Inbox without a trip to Day.
                let Some(t) = self.cursor_task().filter(|t| t.task.is_open()) else {
                    return;
                };
                let day = self.plan_day();
                if let Some((start, _)) = self.plan_slot(&t.href, day) {
                    let said = format!(
                        "{} is already planned at {}",
                        quoted(&t.task.summary),
                        model::clock_label(start)
                    );
                    let toast = adw::Toast::builder()
                        .title(glib::markup_escape_text(&said))
                        .timeout(3)
                        .build();
                    self.edit_toast(w, toast);
                    return;
                }
                let start = model::place_start(&t.task, &self.prefs.plan, day, self.now());
                sender.input(Msg::PlanSet(t.href, start, model::PLAN_DEFAULT_DURATION));
            }
            Key::ZoomIn | Key::ZoomOut => {
                // Keyboard zoom keeps the top-visible minute put.
                let factor = if matches!(key, Key::ZoomIn) {
                    1.2
                } else {
                    1.0 / 1.2
                };
                let hold = self.top_visible_hold();
                sender.input(Msg::ZoomBy(factor, hold));
            }
            Key::Arrow(step) => {
                // A block with a slot is moved in time; any other task is
                // stepped to, as `j` and `k` do.
                let slotted = self.nav == Nav::Day
                    && !self.prefs.day_week
                    && self
                        .cursor_task()
                        .is_some_and(|t| self.plan_slot(&t.href, self.day_day).is_some());
                let next = if slotted {
                    Key::PlanNudge(step * model::PLAN_SNAP as i32)
                } else if step < 0 {
                    Key::Up
                } else {
                    Key::Down
                };
                self.key(w, next, sender);
            }
            Key::PlanNudge(delta) => {
                let Some(t) = self.cursor_task() else { return };
                if self.nav != Nav::Day || self.prefs.day_week {
                    return;
                }
                let day = self.day_day;
                let Some((start, duration)) = self.plan_slot(&t.href, day) else {
                    return;
                };
                sender.input(Msg::PlanNudge(
                    t.href,
                    model::nudge_start(start, delta),
                    duration,
                ));
            }
        }
    }

    /// `passive`: not for something done in the window, so a rebuild can
    /// wait for rows still opening or folding.
    fn render(&mut self, w: &mut Widgets, sender: &ComponentSender<Self>, passive: bool) {
        *w.status.borrow_mut() = self.status.clone();
        if ui::popovers_open() {
            self.dirty = true;
            return;
        }
        self.dirty = false;
        self.follow_today(w, sender);
        let tx: Tx = sender.input_sender().clone();
        let now = self.now();
        // A slot is window-local and follows its task: when the task goes,
        // the slot goes. Only once the open set is real, or a start-up
        // with nothing loaded would clear every slot.
        if self.loaded {
            let live: std::collections::HashSet<&str> =
                self.open.iter().map(|t| t.task.uid.as_str()).collect();
            if self.prefs.prune_plan(&live) {
                self.prefs.save();
            }
        }
        ui::set_list_icons(&self.prefs.list_icons);
        let (lists, open, completed) = self.view_data();
        let data = Data {
            lists: &lists,
            open: &open,
            completed: completed.as_deref(),
            sunday_first: self.prefs.sunday_first,
        };
        let counts = Counts::new(&data, &self.prefs.plan, now);
        let day = self.day_on_view(&open, now);
        let week =
            (self.nav == Nav::Day && self.prefs.day_week).then(|| self.week_on_view(&open, now));
        if let Some(tray) = &w.tray {
            tray.set(tray::State {
                overdue: counts.overdue,
                today: counts.today - counts.overdue,
                error: self.error.clone(),
            });
        }
        let split = self.prefs.split_lists(&self.lists, &self.nav);
        w.sidebar.update(&sidebar::State {
            nav: &self.nav,
            lists: &split.shown,
            hidden: &split.hidden,
            finished: self.prefs.finished_count(&self.lists),
            inbox: model::inbox(&self.lists).map(|l| l.href.as_str()),
            counts: &counts,
            status: self.status.as_ref(),
            prefs: &self.prefs,
            links: &self.links,
        });
        w.header_title.set_text(&self.nav.title(&self.lists));
        // The view button is marked while a filter hides tasks.
        if self.prefs.view_opts(&self.nav).filtered() {
            w.view_button.add_css_class("filtered");
        } else {
            w.view_button.remove_css_class("filtered");
        }

        let page = self.page();
        if let Some(e) = &self.error {
            w.error_page
                .set_description(Some(&glib::markup_escape_text(e)));
        }
        if page == "signin" {
            self.render_sign_in(w);
        }
        let turned = w.stack.visible_child_name().as_deref() != Some(page);
        let was = w.stack.visible_child();
        let focus = gtk::prelude::GtkWindowExt::focus(&w.window);
        let on_page = focus.is_some() && focus == was;
        let in_page = focus.is_some_and(|f| f.is_ancestor(&w.stack));
        w.stack.set_visible_child_name(page);
        // The stack takes the focus along from what is in a page, but not from
        // the page itself, the list's empty area. It would go on to a toast's
        // button, and a toast with the focus stays, with all later ones
        // waiting behind it.
        if turned && page == "tasks" {
            if std::mem::take(&mut self.left_column) && in_page {
                w.scroller.grab_focus();
            }
        } else if turned
            && on_page
            && let Some(shown) = w.stack.visible_child()
        {
            self.left_column = true;
            shown.child_focus(gtk::DirectionType::TabForward);
        }
        w.view_button.set_visible(page == "tasks");
        // The ⋮ menu is a list's: select, edit, delete.
        w.more_button
            .set_visible(page == "tasks" && self.shown_list().is_some());

        let opts = self.prefs.view_opts(&self.nav);
        CURRENT_VIEW.with(|c| *c.borrow_mut() = Some((self.nav.clone(), opts.clone())));
        let pickable = self.view_pickable();
        CURRENT_LISTS.with(|c| *c.borrow_mut() = pickable.clone());
        CURRENT_ARCHIVED.with(|c| {
            *c.borrow_mut() = self
                .lists
                .iter()
                .filter(|l| self.prefs.is_archived(&l.href, &self.lists))
                .map(|l| l.href.clone())
                .collect();
        });
        let sections = model::plan(&self.nav, &data, &opts, now);
        let typing = self.editing.is_some() && w.editor.typing();

        // The open task follows its edits, and closes once it leaves the
        // view (done elsewhere, moved, filtered out, deleted).
        if let Some(href) = self.editing.clone() {
            if let Some(t) = self.find(&href).cloned() {
                w.editor
                    .show(&t, &self.pickable(Some(&t.list)), self.prefs.sunday_first);
            }
            let here = sections
                .iter()
                .any(|s| s.tasks.iter().any(|t| t.href == href))
                || day.blocks.iter().any(|b| b.task.href == href)
                || day.tray.iter().chain(&day.no_date).any(|t| t.href == href);
            if !here && !typing {
                let chosen = self.cursor.take().filter(|c| *c != href);
                self.close_editor(w, sender);
                if chosen.is_some() {
                    self.cursor = chosen;
                } else {
                    self.refocus = Refocus::Column;
                }
            }
        }

        // The view's key, in named parts so a rebuild can say which one moved.
        let parts: Vec<(&'static str, u64)> = {
            fn part(f: impl FnOnce(&mut std::collections::hash_map::DefaultHasher)) -> u64 {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                f(&mut h);
                h.finish()
            }
            let editing = self.editing.as_deref();
            // The editor shows its own changes; only where it sits matters.
            let task_key = |t: &TaskView, h: &mut std::collections::hash_map::DefaultHasher| {
                if editing == Some(t.href.as_str()) {
                    t.href.hash(h);
                } else {
                    serde_json::to_string(t).unwrap_or_default().hash(h);
                }
            };
            let mut parts = vec![
                (
                    "nav",
                    part(|h| {
                        self.nav.key().hash(h);
                        // Day steps change `day_day`, not the wall-clock date;
                        // Carry and the week's highlight name today.
                        match self.nav {
                            Nav::Day => (self.day_day, self.today, self.prefs.day_week).hash(h),
                            _ => now.date_naive().hash(h),
                        }
                    }),
                ),
                (
                    "opts",
                    part(|h| {
                        format!(
                            "{:?}{:?}{:?}{:?}{:?}{:?}{}{}",
                            self.adding,
                            self.select_mode,
                            opts,
                            self.editing,
                            self.prefs.archived,
                            self.prefs.list_order,
                            self.prefs.lists_by_name,
                            self.prefs.sunday_first,
                        )
                        .hash(h);
                    }),
                ),
                (
                    "selection",
                    part(|h| {
                        let mut sel: Vec<&String> = self.selected.iter().collect();
                        sel.sort();
                        sel.hash(h);
                        let mut comp: Vec<&String> = self.completing.keys().collect();
                        comp.sort();
                        comp.hash(h);
                    }),
                ),
                (
                    "lists",
                    part(|h| {
                        for l in &self.lists {
                            (&l.href, &l.name, &l.color, l.inbox).hash(h);
                        }
                        // An empty list says whether anything was ever done in it.
                        if let Nav::List(href) = &self.nav {
                            self.lists
                                .iter()
                                .find(|l| &l.href == href)
                                .map(|l| (l.open == 0, l.done > 0))
                                .hash(h);
                        }
                    }),
                ),
            ];
            // Day's chips come from `blocks` and the window's slots, not
            // from task sections.
            if self.nav == Nav::Day {
                parts.push((
                    "tracked",
                    part(|h| {
                        for b in &self.blocks {
                            (b.start, b.end, &b.label, b.planned).hash(h);
                        }
                    }),
                ));
                parts.push((
                    "events",
                    part(|h| {
                        for e in self.events_on(day.day) {
                            e.hash(h);
                        }
                    }),
                ));
                if let Some(week) = &week {
                    parts.push((
                        "week",
                        part(|h| {
                            for d in week {
                                d.plan.day.hash(h);
                                for e in &d.events {
                                    e.hash(h);
                                }
                                for b in &d.plan.blocks {
                                    let running = d
                                        .plan
                                        .now_min
                                        .is_some_and(|n| b.start <= n && n < b.start + b.duration);
                                    (&b.task.href, b.start, b.duration, b.col, b.cols, running)
                                        .hash(h);
                                }
                            }
                        }),
                    ));
                }
                parts.push((
                    "slots",
                    part(|h| {
                        for s in &self.prefs.plan {
                            (&s.uid, s.date, s.start, s.duration).hash(h);
                        }
                        for b in &day.blocks {
                            // Which block is running is drawn into it, so a
                            // block starting or ending is a rebuild.
                            let running = day
                                .now_min
                                .is_some_and(|n| b.start <= n && n < b.start + b.duration);
                            (&b.task.href, b.start, b.duration, b.col, b.cols, running).hash(h);
                        }
                    }),
                ));
                parts.push((
                    "tray",
                    part(|h| {
                        self.no_date_open.hash(h);
                        for t in day.tray.iter().chain(&day.no_date) {
                            task_key(t, h);
                        }
                    }),
                ));
                parts.push(("now", part(|h| day.now_min.hash(h))));
            }
            parts.push(("counts", part(|h| counts.of(&self.nav).hash(h))));
            parts.push((
                "sections",
                part(|h| {
                    for s in &sections {
                        format!("{:?}{:?}{:?}", s.kind, s.title, s.note).hash(h);
                        for t in &s.tasks {
                            task_key(t, h);
                        }
                    }
                }),
            ));
            parts
        };
        // Tracked time and the clock change all day with nothing else
        // moving. The Day grid takes them in place (`daygrid::refresh_live`)
        // so they are not part of what rebuilds the column.
        let live_part = |name: &str| {
            parts
                .iter()
                .find(|(n, _)| *n == name)
                .map_or(0, |(_, v)| *v)
        };
        let (tracked, clock) = (live_part("tracked"), live_part("now"));
        let key = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            parts
                .iter()
                .filter(|(n, _)| !matches!(*n, "tracked" | "now"))
                .collect::<Vec<_>>()
                .hash(&mut h);
            h.finish()
        };
        if key == self.shown
            && self.nav == Nav::Day
            && (tracked != self.shown_tracked || clock != self.shown_clock)
        {
            if daygrid::refresh_live(&self.blocks, tracked != self.shown_tracked, now) {
                self.shown_tracked = tracked;
                self.shown_clock = clock;
                crate::devel::REFRESHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            } else {
                // No live grid to hand it to: rebuild.
                self.shown = 0;
            }
        }
        let settling = passive && self.settle_until.is_some_and(|u| Instant::now() < u);
        let dragged = passive && dragging();
        if key != self.shown && (typing || settling || dragged || self.folding.is_some()) {
            // A rebuild takes the field from under the keyboard, and an input
            // method's composition with it: wait until typing moves on. It
            // would also cut short a drag, a card folding or rows coming and
            // going.
            self.dirty = true;
        } else if key != self.shown {
            self.shown = key;
            let moved: Vec<&str> = parts
                .iter()
                .filter(|(n, v)| {
                    self.key_parts
                        .iter()
                        .find(|(m, _)| m == n)
                        .is_none_or(|(_, o)| o != v)
                })
                .map(|(n, _)| *n)
                .collect();
            self.rebuilt_for = if moved.is_empty() {
                "forced".to_string()
            } else {
                moved.join(",")
            };
            self.key_parts = parts;
            self.shown_tracked = tracked;
            self.shown_clock = clock;
            let focus = gtk::prelude::GtkWindowExt::focus(&w.window).map(ui::outside_popovers);
            let had_focus = focus.as_ref().is_some_and(|f| f.is_ancestor(&w.clamp));
            // The editor and the add card outlive rebuilds; so does the
            // keyboard in them.
            let on_no_date = focus
                .as_ref()
                .is_some_and(|f| f.widget_name() == plan::NO_DATE_TOGGLE);
            let kept = focus.filter(|f| {
                (f.is_ancestor(&w.editor.root) && self.refocus != Refocus::Column)
                    || f.is_ancestor(&w.add_card.root)
            });

            // What changed since this view was last built moves; another
            // view, or the first with data, just fades in.
            let view = self.nav.key();
            let same = self.built.nav.as_ref() == Some(&view) && motion::enabled();
            let before: HashSet<&str> = w.rows.iter().map(|(h, _)| h.as_str()).collect();
            let hrefs: HashSet<&str> = sections
                .iter()
                .flat_map(|s| s.tasks.iter().map(|t| t.href.as_str()))
                .collect();
            let arriving: HashSet<String> = hrefs
                .iter()
                .filter(|h| !before.contains(*h))
                .map(|h| h.to_string())
                .collect();
            let leaving = before.iter().filter(|h| !hrefs.contains(*h)).count();
            let rows_move = same && motion::few(arriving.len(), leaving);
            let checked: HashSet<String> = self
                .completing
                .keys()
                .filter(|h| !self.built.completing.contains(*h))
                .cloned()
                .collect();
            let fresh = content::Fresh {
                rows: rows_move.then_some(&arriving),
                checked: same.then_some(&checked),
                rolled: same.then_some(&self.rolled),
                adding: same && self.adding.is_some() && !self.built.adding,
                selecting: same && self.select_mode && !self.built.selecting,
                view: !same && self.built.nav.is_some() && motion::enabled(),
                focus: same && self.editing.is_some() != self.built.editing,
            };
            // The date of a repeating task that moved on lights up for a while;
            // the sync that follows shouldn't rebuild it away before then.
            let flashing = same && !self.rolled.is_empty();
            let moves = (rows_move && (leaving > 0 || !arriving.is_empty()))
                || fresh.adding
                || fresh.selecting
                || fresh.view;
            let built = content::build(
                &sections,
                &Opts {
                    nav: &self.nav,
                    lists: &pickable,
                    blocks: &self.blocks,
                    events: self.events_on(day.day),
                    plan: &day,
                    week: week.as_deref(),
                    no_date_open: self.no_date_open,
                    px_per_hour: self.prefs.day_zoom,
                    archived: self.nav_archived(),
                    now,
                    completing: &self.completing.keys().cloned().collect(),
                    select_mode: self.select_mode,
                    selected: &self.selected,
                    sunday_first: self.prefs.sunday_first,
                    adding: self.adding.clone(),
                    custom_order: self.nav.is_list() && opts.sort_for(&self.nav) == Sort::Custom,
                    editing: self.editing.as_deref(),
                    editor: &w.editor.root,
                    fresh,
                },
                &w.add_card.root,
                &tx,
            );
            // The cursor follows the keyboard: the row that takes the focus
            // (Tab, a click) is the task Space and the task letters act on.
            for (href, row) in &built.rows {
                let follow = gtk::EventControllerFocus::new();
                let (tx, href) = (tx.clone(), href.clone());
                follow.connect_enter(move |_| tx.emit(Msg::CursorTo(href.clone())));
                row.add_controller(follow);
            }
            crate::row::forget_drag();
            crate::devel::BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            w.clamp.set_child(Some(&built.root));
            // On screen now, so what opens can slide.
            motion::open_new();
            if rows_move {
                motion::leave(&w.rows, &built.rows);
            }
            if moves {
                self.hold(sender, motion::lasts(motion::ROW_MS));
            }
            if flashing {
                self.hold(sender, motion::lasts(ROLLED_MS));
            }
            // A row that leaves under the cursor (checked off, moved to
            // another day) hands it to the one after, so a run of `x` or
            // `m` goes down the list instead of stopping for a `j`. After an
            // open card that went away by itself, only `j` or `k` goes on.
            if let Some(c) = &self.cursor {
                self.gap = None;
                let old: Vec<&str> = w.rows.iter().map(|(h, _)| h.as_str()).collect();
                let new: Vec<&str> = built.rows.iter().map(|(h, _)| h.as_str()).collect();
                if !new.contains(&c.as_str()) {
                    if self.refocus == Refocus::Column {
                        self.gap = model::gap_after_leaving(&old, c, &new)
                            .filter(|_| self.built.nav.as_ref() == Some(&view));
                        self.cursor = None;
                    } else {
                        self.cursor =
                            model::cursor_after_leaving(&old, c, &new).map(str::to_string);
                    }
                }
            }
            w.rows = built.rows;
            self.built = Built {
                nav: self.loaded.then_some(view),
                completing: self.completing.keys().cloned().collect(),
                adding: self.adding.is_some(),
                selecting: self.select_mode,
                editing: self.editing.is_some(),
            };
            self.rolled.clear();
            if std::mem::take(&mut self.expand) && self.editing.is_some() {
                w.editor.expand();
            }
            let refocus = std::mem::replace(&mut self.refocus, Refocus::Keep);
            if let Some(c) = &self.cursor {
                match w.rows.iter().find(|(h, _)| h == c) {
                    Some((_, row)) => {
                        row.add_css_class("cursor");
                        if self.editing.is_none()
                            && self.adding.is_none()
                            && (had_focus || refocus == Refocus::Row)
                        {
                            row.grab_focus();
                        }
                    }
                    None => self.cursor = None,
                }
            }
            if on_no_date && let Some(toggle) = named(w.clamp.upcast_ref(), plan::NO_DATE_TOGGLE) {
                toggle.grab_focus();
            }
            if refocus == Refocus::Editor && self.editing.is_some() {
                w.editor.focus();
            } else if let Some(f) = kept.filter(|f| f.root().is_some()) {
                match f.downcast_ref::<gtk::Text>() {
                    // Plain grab_focus would select what was typed.
                    Some(text) => {
                        text.grab_focus_without_selecting();
                    }
                    None => {
                        f.grab_focus();
                    }
                }
                ui::lead_focus_to(&f, w.clamp.upcast_ref());
            } else if refocus == Refocus::Column && had_focus && self.cursor.is_none() {
                w.scroller.grab_focus();
            }
        }

        // From the bar's buttons too the focus would go on to a toast's.
        if !self.select_mode
            && gtk::prelude::GtkWindowExt::focus(&w.window)
                .is_some_and(|f| f.is_ancestor(&w.select_revealer))
        {
            w.scroller.grab_focus();
        }
        w.select_revealer.set_reveal_child(self.select_mode);
        w.select_label.set_text(&match self.selected.len() {
            0 => "Select tasks".to_string(),
            1 => "1 selected".to_string(),
            n => format!("{n} selected"),
        });
    }

    /// Development builds: the machine-readable state dump for agents.
    /// Serialization is `devel::build_dump` / `devel::dump_json`; this only
    /// gathers and writes.
    fn dump(&self, w: &Widgets, path: &str) {
        let (lists, open, completed) = self.view_data();
        let data = Data {
            lists: &lists,
            open: &open,
            completed: completed.as_deref(),
            sunday_first: self.prefs.sunday_first,
        };
        let now = self.now();
        let sections = model::plan(&self.nav, &data, &self.prefs.view_opts(&self.nav), now);
        let day = self.day_on_view(&open, now);
        let top =
            crate::daygrid::scroll_top_minute(crate::daygrid::DayStep::Day, self.prefs.day_zoom)
                .map(|(min, _)| min.clamp(0.0, 24.0 * 60.0) as u32);
        let state = crate::devel::build_dump(
            &self.nav,
            self.day_day,
            self.prefs.day_zoom,
            top,
            &sections,
            &day,
            self.editing.as_deref(),
            crate::devel::visible_toast(w.toasts.upcast_ref()).as_deref(),
            self.cursor.as_deref(),
            self.no_date_open,
            crate::devel::DumpCounts::new(
                &Counts::new(&data, &self.prefs.plan, now),
                &self.prefs.sidebar_views(),
            ),
        );
        let mut state = state;
        state.rebuilt_for = self.rebuilt_for.clone();
        if let Some((h, page, upper)) = crate::daygrid::viewport() {
            state.scroller_h = Some(h);
            state.page_size = Some(page);
            state.scroll_upper = Some(upper);
            state.grid_px = Some(crate::daygrid::live_px(-1.0));
        }
        let json = crate::devel::dump_json(&state);
        if path.is_empty() {
            eprintln!("{json}");
        } else if let Err(e) = std::fs::write(path, format!("{json}\n")) {
            eprintln!("dump {path}: {e}");
        }
    }

    /// A line starting `drive: ` says what it could not do; `scripts/dev drive`
    /// then sends the command again, since the tasks may not be read yet.
    ///
    /// Development builds: `nav today`, `key j`, `open <words>`, `reveal <words>`, `close`,
    /// `menu <words>`, `popup date|list|link|priority|reminders|menu|view|more`,
    /// `popdown`, `search <text>` and `searchfocus` (the open popover's search field),
    /// `title <text>`, `notes <text>`, `add`, `type <text>`,
    /// `submit`, `select <words>`, `complete-selected`, `replaced <title> in <words>`, `prefs`, `hide <view>`, `show <view>`,
    /// `tile-menu <view>`, `lists-menu` (the sidebar's `...`), `sort-lists`,
    /// `hidden-lists` (the Hidden lists row),
    /// `undo` (the toast's button), `find [text]`,
    /// `shortcuts`, `about`, `newlist`, `scheme dark|light`, `size W H`,
    /// `click X Y`, `focus`, `unfocus`, `switch N`, `scroll PX`, `close-dialog`, `close-window`, `state`,
    /// `clear [list]` (asks), `clear! [list]`, `archive <list>`, `unarchive <list>`,
    /// `inbox <list>` (Use as Inbox), `list-menu <list>` (its sidebar row's),
    /// `delete-list <list>` (asks), `delete-list! <list>`,
    /// `order <list>,<list>`, `opts sort=name|desc=true|due=week|hide=<list>|reset`,
    /// `addtext <text, \n for a new line>`, `newline` (typed in the notes), `open-task <words>`,
    /// `plan <words> at HH:MM [minutes]`, `planoff <words>`,
    /// `planghost <words> at HH:MM [minutes]`, `planghostoff`,
    /// `dropview <words> on <view>` (a task dropped on a sidebar tile),
    /// `daystep ±N` (the view's day cursor), `daytoday`, `nodate` (the tray's
    /// No date section, open or shut).
    fn drive(&mut self, w: &mut Widgets, sender: &ComponentSender<Self>, command: &str) {
        let (verb, arg) = command.split_once(' ').unwrap_or((command, ""));
        // The one with this title before one that only has the words in it.
        let task = |text: &str| {
            let text = text.to_lowercase();
            let tasks = || self.open.iter().chain(self.completed.iter().flatten());
            let title = |t: &TaskView| t.task.summary.to_lowercase();
            let found = tasks()
                .find(|t| title(t) == text)
                .or_else(|| tasks().find(|t| title(t).contains(&text)));
            if found.is_none() {
                eprintln!("drive: no task says {text:?}");
            }
            found.map(|t| t.href.clone())
        };
        let list = |name: &str| {
            let found = (self.lists.iter()).find(|l| l.name.eq_ignore_ascii_case(name.trim()));
            if found.is_none() {
                eprintln!("drive: no list {name:?}");
            }
            found.map(|l| l.href.clone())
        };
        match verb {
            "clear" | "clear!" => {
                let target = (!arg.is_empty()).then(|| list(arg)).flatten();
                if verb == "clear" {
                    sender.input(Msg::AskDeleteCompleted(target));
                } else {
                    sender.input(Msg::DeleteCompleted(target));
                }
            }
            "archive" | "unarchive" => {
                if let Some(h) = list(arg) {
                    sender.input(Msg::Archive(h, verb == "archive"));
                }
            }
            "inbox" => {
                if let Some(h) = list(arg) {
                    sender.input(Msg::UseAsInbox(h));
                }
            }
            // A list row's menu, as its right-click opens it.
            "list-menu" => {
                if let Some(h) = list(arg) {
                    w.sidebar.open_list_menu(&h);
                }
            }
            "delete-list" | "delete-list!" => {
                if let Some(h) = list(arg) {
                    if verb == "delete-list" {
                        sender.input(Msg::AskDeleteList(h));
                    } else {
                        sender.input(Msg::DeleteList(h));
                    }
                }
            }
            // The named lists first, the rest of those on show after them.
            "order" => {
                let mut order: Vec<String> = arg.split(',').filter_map(list).collect();
                let rest: Vec<String> = self
                    .shown_list_hrefs()
                    .into_iter()
                    .filter(|h| !order.contains(h))
                    .collect();
                order.extend(rest);
                sender.input(Msg::ReorderLists(order));
            }
            "sort-lists" => sender.input(Msg::SortLists),
            "opts" => {
                let mut opts = self.prefs.view_opts(&self.nav);
                match arg.split_once('=') {
                    Some(("sort", v)) => {
                        opts.sort = Sort::ALL
                            .into_iter()
                            .find(|s| s.label().to_lowercase().starts_with(v))
                    }
                    Some(("desc", v)) => opts.descending = v == "true",
                    Some(("due", v)) => {
                        opts.due = model::DueFilter::ALL
                            .into_iter()
                            .find(|d| d.label().to_lowercase().contains(v))
                            .unwrap_or_default()
                    }
                    Some(("hide", v)) => opts.hide_lists.extend(list(v)),
                    _ => opts = ViewOpts::default(),
                }
                sender.input(Msg::SetViewOpts(opts));
            }
            "addtext" => sender.input(Msg::AddText(arg.replace("\\n", "\n"))),
            "newline" => w.editor.type_newline(),
            "open-task" => {
                if let Some(h) = task(arg) {
                    sender.input(Msg::OpenTask(h));
                }
            }
            "nav" => {
                let nav = Nav::from_key(arg).or_else(|| {
                    self.lists
                        .iter()
                        .find(|l| l.name.eq_ignore_ascii_case(arg))
                        .map(|l| Nav::List(l.href.clone()))
                });
                if let Some(n) = nav {
                    sender.input(Msg::Navigate(n));
                }
            }
            "key" => {
                let key = match arg {
                    "j" => Some(Key::Down),
                    "k" => Some(Key::Up),
                    "g" => Some(Key::First),
                    "G" => Some(Key::Last),
                    "x" => Some(Key::Toggle),
                    "e" => Some(Key::Open),
                    "a" => Some(Key::Add),
                    "d" => Some(Key::Delete),
                    "t" => Some(Key::Today),
                    "m" => Some(Key::Tomorrow),
                    "v" => Some(Key::Select),
                    "n" => Some(Key::PlanPlace),
                    "left" => Some(Key::PlanNudge(-(model::PLAN_SNAP as i32))),
                    "right" => Some(Key::PlanNudge(model::PLAN_SNAP as i32)),
                    "Escape" => Some(Key::Escape),
                    "ctrl+w" => Some(Key::Close),
                    "ctrl+q" => Some(Key::Quit),
                    "1" | "2" | "3" | "4" => arg.parse().ok().map(Key::Priority),
                    _ => None,
                };
                if let Some(k) = key {
                    sender.input(Msg::Key(k));
                }
            }
            "open" => {
                if let Some(h) = task(arg) {
                    sender.input(Msg::Open(h));
                }
            }
            // `plan <words> at HH:MM [minutes]` places it; `planoff <words>`
            // takes it off the day plan.
            "plan" => {
                let Some((words, rest)) = arg.split_once(" at ") else {
                    return;
                };
                let Some(h) = task(words) else { return };
                let mut parts = rest.split_whitespace();
                let Some(at) = parts.next().and_then(model::parse_time) else {
                    return;
                };
                let start = at.hour() * 60 + at.minute();
                let duration = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(model::PLAN_DEFAULT_DURATION);
                sender.input(Msg::PlanSet(h, start, duration));
            }
            // A task dropped on a view's tile in the sidebar.
            "dropview" => {
                if let Some((words, view)) = arg.split_once(" on ")
                    && let Some(h) = task(words)
                    && let Some(nav) = Nav::from_key(view.trim())
                {
                    sender.input(Msg::DropTask(h, nav));
                }
            }
            // The Day view's Carry button.
            "carry" => sender.input(Msg::PlanCarry),
            "planoff" => {
                if let Some(h) = task(arg) {
                    sender.input(Msg::PlanUnplace(h));
                }
            }
            // Open the slot popover on a placed block (devel, for snaps).
            "slotpop" => {
                if let Some(h) = task(arg) {
                    let day = self.day_day;
                    if let Some((start, duration)) = self.plan_slot(&h, day) {
                        let tx: Tx = sender.input_sender().clone();
                        crate::plan::open_slot_popover(
                            w.clamp.upcast_ref(),
                            &h,
                            start,
                            duration,
                            &tx,
                        );
                    }
                }
            }
            // `planghost <words> at HH:MM [minutes]` poses the drop preview
            // a drag would show; `planghostoff` clears it. Devel only.
            "planghost" => {
                let Some((words, rest)) = arg.split_once(" at ") else {
                    return;
                };
                let Some(h) = task(words) else { return };
                let mut parts = rest.split_whitespace();
                let Some(at) = parts.next().and_then(model::parse_time) else {
                    return;
                };
                let start = at.hour() * 60 + at.minute();
                let duration = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(model::PLAN_DEFAULT_DURATION);
                crate::plan::ghost_at(&h, start, duration);
            }
            "planghostoff" => crate::plan::ghost_off(),
            // The tray's No date section, folded open or shut.
            "nodate" => sender.input(Msg::ToggleNoDate),
            // Step the Day view's cursor.
            "daystep" => {
                if let Ok(delta) = arg.trim().parse::<i32>() {
                    sender.input(Msg::DayStep(delta));
                }
            }
            // `dayweek week` or `dayweek day`: the header's switch.
            "dayweek" => sender.input(Msg::DayWeek(arg.trim() == "week")),
            // `dayopen 2026-11-03`: a date in the week, clicked.
            "dayopen" => {
                if let Ok(d) = arg.trim().parse::<chrono::NaiveDate>() {
                    sender.input(Msg::DayOpen(d));
                }
            }
            // `zoom <px>` sets the scale; `zoomby <factor>` multiplies it.
            // Both keep the top-visible minute put.
            "zoom" => {
                if let Ok(px) = arg.trim().parse::<f64>() {
                    let hold = self.top_visible_hold();
                    let now = self.prefs.day_zoom.max(1.0);
                    sender.input(Msg::ZoomBy(px / now, hold));
                }
            }
            "zoomby" => {
                if let Ok(factor) = arg.trim().parse::<f64>() {
                    let hold = self.top_visible_hold();
                    sender.input(Msg::ZoomBy(factor, hold));
                }
            }
            "zoomin" => {
                let hold = self.top_visible_hold();
                sender.input(Msg::ZoomBy(1.2, hold));
            }
            "zoomout" => {
                let hold = self.top_visible_hold();
                sender.input(Msg::ZoomBy(1.0 / 1.2, hold));
            }
            "daytoday" => {
                let today = self.now().date_naive();
                let delta = self.day_day.signed_duration_since(today).num_days() as i32;
                if delta != 0 {
                    sender.input(Msg::DayStep(-delta));
                }
            }
            // As Quick Find does: go to the task's list and open it.
            "reveal" => {
                if let Some(h) = task(arg) {
                    sender.input(Msg::Reveal(h));
                }
            }
            "cursor" => {
                if let Some(h) = task(arg) {
                    self.cursor = Some(h);
                    self.shown = 0;
                }
            }
            "check" => {
                if let Some(h) = task(arg) {
                    sender.input(Msg::Check(h, true));
                }
            }
            "select" => {
                if let Some(h) = task(arg) {
                    sender.input(Msg::SelectToggle(h));
                }
            }
            // `replaced <title> in <words>`: as asstd tells that a sync
            // replaced this title of the task.
            "replaced" => {
                if let Some((text, words)) = arg.split_once(" in ")
                    && let Some(t) = task(words).and_then(|h| self.find(&h))
                {
                    sender.command_sender().emit(Cmd::Replaced(ReplacedText {
                        row: 0,
                        uid: t.task.uid.clone(),
                        field: TextField::Title,
                        text: text.into(),
                    }));
                }
            }
            // The selection bar's Complete button.
            "complete-selected" => sender.input(Msg::Batch(Batch::Complete)),
            "menu" => {
                let Some(h) = task(arg) else { return };
                let Some((_, row)) = w.rows.iter().find(|(x, _)| *x == h) else {
                    return;
                };
                let Some(t) = self.find(&h).cloned() else {
                    return;
                };
                let at = gdk::Rectangle::new(120, 16, 1, 1);
                let tx: Tx = sender.input_sender().clone();
                let menu = crate::row::task_menu(&t, self.now(), row.upcast_ref(), at, &tx);
                crate::row::show_at(&menu, row, at);
            }
            "popup" => match arg {
                "view" => w.view_button.popup(),
                "more" => w.more_button.popup(),
                _ if self.editing.is_none() => eprintln!("drive: no task is open"),
                button => {
                    if !w.editor.popup(button) {
                        eprintln!("drive: no {button:?} button in the editor");
                    }
                }
            },
            // `drop <moved words> before|after <target words>`
            "drop" => {
                let words: Vec<&str> = arg.split_whitespace().collect();
                let Some(i) = words.iter().position(|w| *w == "before" || *w == "after") else {
                    return;
                };
                let (Some(moved), Some(target)) =
                    (task(&words[..i].join(" ")), task(&words[i + 1..].join(" ")))
                else {
                    return;
                };
                let list = self
                    .find(&moved)
                    .map(|t| t.list.clone())
                    .unwrap_or_default();
                let tasks = model::sorted(
                    self.open
                        .iter()
                        .filter(|t| t.list == list)
                        .cloned()
                        .collect(),
                    Sort::Custom,
                    self.zone,
                );
                let orders = model::reorder(&tasks, &moved, &target, words[i] == "after");
                sender.input(Msg::Reorder(orders));
            }
            "popdown" => {
                if let Some(p) = ui::last_popover() {
                    p.popdown();
                }
            }
            "add" => sender.input(Msg::ShowAdd(None)),
            // Choose a row or a button in the open popover by its words.
            // `search <text>`: into the open popover's search field.
            "search" => match crate::devel::popover_search() {
                Ok(entry) => entry.set_text(arg),
                Err(e) => eprintln!("drive: {e}"),
            },
            // `searchfocus`: the keyboard to the popover's search field, so
            // `scripts/dev keys` reach it. A popover that took the keyboard
            // on its own would close in this unfocused window.
            "searchfocus" => match crate::devel::popover_search() {
                Ok(entry) => {
                    entry.grab_focus();
                }
                Err(e) => eprintln!("drive: {e}"),
            },
            "pick" => {
                let Some(p) = ui::last_popover().filter(|p| p.is_visible()) else {
                    eprintln!("drive: no popover open");
                    return;
                };
                let want = arg.to_lowercase();
                let words = |w: &gtk::Widget| {
                    let mut text = String::new();
                    let mut stack = vec![w.clone()];
                    while let Some(w) = stack.pop() {
                        if let Some(l) = w.downcast_ref::<gtk::Label>() {
                            text.push_str(&l.text().to_lowercase());
                            text.push(' ');
                        }
                        let mut child = w.first_child();
                        while let Some(c) = child {
                            child = c.next_sibling();
                            stack.push(c);
                        }
                    }
                    text
                };
                // `pick remove <words>`: the ⊗ on the line that says them.
                let removes = |w: &gtk::Widget| {
                    w.downcast_ref::<gtk::Button>()
                        .and_then(|b| b.icon_name())
                        .is_some_and(|i| i == "cross-large-circle-filled-symbolic")
                        && want.strip_prefix("remove ").is_some_and(|line| {
                            w.parent().is_some_and(|p| words(&p).contains(line))
                        })
                };
                let mut queue: std::collections::VecDeque<gtk::Widget> =
                    p.child().into_iter().collect();
                while let Some(widget) = queue.pop_front() {
                    // A row around a button is only its frame.
                    let row = widget
                        .downcast_ref::<gtk::ListBoxRow>()
                        .is_some_and(|r| !r.child().is_some_and(|c| c.is::<gtk::Button>()));
                    let hit = (row || widget.is::<gtk::Button>())
                        && widget.is_visible()
                        && (words(&widget).contains(&want) || removes(&widget));
                    if hit {
                        if let Some(row) = widget.downcast_ref::<gtk::ListBoxRow>() {
                            row.activate();
                        } else if let Some(button) = widget.downcast_ref::<gtk::Button>() {
                            button.emit_clicked();
                        }
                        return;
                    }
                    let mut child = widget.first_child();
                    while let Some(c) = child {
                        child = c.next_sibling();
                        queue.push_back(c);
                    }
                }
                eprintln!("drive: nothing in the popover says {arg:?}");
            }
            // `places <name>, <name>…`: what a place search found, with no
            // search sent.
            "places" => w.editor.show_places(
                arg.split(", ")
                    .zip(1u8..)
                    .map(|(name, n)| asst_core::nominatim::Place {
                        display_name: format!("{name}, {n} Main St"),
                        name: name.to_string(),
                        lat: 40.0 + f64::from(n),
                        lon: -74.0,
                    })
                    .collect(),
            ),
            "type" => w.add_card.set_text(arg),
            "submit" => {
                w.add_card.submit();
            }
            "title" => w.editor.type_title(arg),
            "notes" => w.editor.type_notes(arg),
            "close" => sender.input(Msg::CloseEditor),
            "prefs" => sender.input(Msg::Preferences),
            "hide" => {
                if let Some(n) = Nav::from_key(arg) {
                    sender.input(Msg::HideView(n));
                }
            }
            "show" => {
                if let Some(n) = Nav::from_key(arg) {
                    sender.input(Msg::ShowView(n, None));
                }
            }
            // The `...` menu by the Lists heading; `pick` then chooses a row.
            "lists-menu" => w.sidebar.open_lists_menu(),
            // A click on the Hidden lists row.
            "hidden-lists" => w.sidebar.toggle_hidden(),
            // A tile's menu, as its right-click opens it; `pick` then
            // chooses a row.
            "tile-menu" => match Nav::from_key(arg) {
                Some(n) => w.sidebar.open_tile_menu(&n),
                None => eprintln!("drive: no view {arg:?}"),
            },
            // The Undo of the toast on screen.
            "undo" => {
                if !crate::devel::press_toast_button(w.toasts.upcast_ref()) {
                    eprintln!("drive: no toast with a button");
                }
            }
            "unfocus" => gtk::prelude::GtkWindowExt::set_focus(&w.window, None::<&gtk::Widget>),
            // Flip the Nth switch on the dialog page showing.
            "switch" => {
                let page = w
                    .window
                    .visible_dialog()
                    .and_downcast::<adw::PreferencesDialog>()
                    .and_then(|d| d.visible_page());
                let mut switches = Vec::new();
                let mut stack: Vec<gtk::Widget> = page.into_iter().map(|p| p.upcast()).collect();
                while let Some(widget) = stack.pop() {
                    if let Ok(s) = widget.clone().downcast::<gtk::Switch>() {
                        switches.push(s);
                    }
                    let mut child = widget.last_child();
                    while let Some(c) = child {
                        child = c.prev_sibling();
                        stack.push(c);
                    }
                }
                if let Some(s) = arg.parse::<usize>().ok().and_then(|n| switches.get(n)) {
                    s.set_active(!s.is_active());
                }
            }
            // Unfold the dialog's More options (its rows are not mapped
            // until then, so `texts` does not list them).
            "expand" => {
                match dialog_widget(w, |x| x.is::<adw::ExpanderRow>())
                    .and_downcast::<adw::ExpanderRow>()
                {
                    Some(row) => row.set_expanded(true),
                    None => eprintln!("drive: no expander in the dialog"),
                }
            }
            // What the compositor's close does.
            "close-window" => {
                w.window.close();
            }
            // Whether the window shows, the tray, and the keyboard cursor.
            "state" => {
                let now = self.now();
                eprintln!(
                    "state: visible {} tray {} cursor {:?} rows {} now {} day {} zoom {}",
                    w.window.is_visible(),
                    w.tray.as_ref().map_or("off", |t| if t.online() {
                        "online"
                    } else {
                        "offline"
                    }),
                    self.cursor,
                    w.rows.len(),
                    now.to_rfc3339(),
                    self.day_day,
                    self.prefs.day_zoom,
                );
                // Every mapped scroller, for scroll-to-now checks.
                let mut stack = vec![w.clamp.clone().upcast::<gtk::Widget>()];
                let mut n = 0;
                while let Some(widget) = stack.pop() {
                    if let Ok(s) = widget.clone().downcast::<gtk::ScrolledWindow>() {
                        let a = s.vadjustment();
                        eprintln!(
                            "scroll[{n}]: mapped {} value {:.1} upper {:.1} page {:.1} css {}",
                            s.is_mapped(),
                            a.value(),
                            a.upper(),
                            a.page_size(),
                            s.css_classes().join(","),
                        );
                        n += 1;
                    }
                    let mut child = widget.first_child();
                    while let Some(c) = child {
                        child = c.next_sibling();
                        stack.push(c);
                    }
                }
            }
            // What has the keyboard, to window.log.
            "focus" => {
                let focus = gtk::prelude::GtkWindowExt::focus(&w.window);
                let inside =
                    |root: &gtk::Widget| focus.as_ref().is_some_and(|f| f.is_ancestor(root));
                // The row the focus is on or in, by its task's href.
                let row = focus.as_ref().and_then(|f| {
                    w.rows
                        .iter()
                        .find(|(_, r)| f == r || f.is_ancestor(r))
                        .map(|(h, _)| h.rsplit('/').next().unwrap_or(h).to_string())
                });
                eprintln!(
                    "focus: {:?} in editor: {} in add card: {} in column: {} row: {row:?} sidebar: {:?}",
                    focus.as_ref().map(|f| f.type_().name()),
                    inside(w.editor.root.upcast_ref()),
                    inside(w.add_card.root.upcast_ref()),
                    inside(w.scroller.upcast_ref()),
                    w.sidebar.focused(),
                );
            }
            // A click on the column's background at a point in the window.
            "click" => {
                let mut it = arg.split_whitespace().filter_map(|n| n.parse::<f64>().ok());
                if let (Some(x), Some(y)) = (it.next(), it.next())
                    && let Some(target) = w.window.pick(x, y, gtk::PickFlags::DEFAULT)
                {
                    // What the pointer lands on and the three widgets
                    // above it, by type and style classes: which overlay
                    // child takes a press.
                    let mut path = Vec::new();
                    let mut at = Some(target.clone());
                    while let Some(w) = at.take().filter(|_| path.len() < 4) {
                        let tip = w
                            .tooltip_text()
                            .map(|t| format!(" {t:?}"))
                            .unwrap_or_default();
                        path.push(format!("{}{:?}{tip}", w.type_().name(), w.css_classes()));
                        at = w.parent();
                    }
                    eprintln!("click: {}", path.join(" < "));
                    if target.is_ancestor(&w.clamp) && on_background(&target) {
                        sender.input(Msg::CloseEditor);
                    }
                }
            }
            "find" => find::open(
                &w.window,
                &self.lists,
                &self.visible_open(),
                &self.prefs,
                &self.nav,
                arg,
                sender.input_sender().clone(),
            ),
            "shortcuts" => sender.input(Msg::Shortcuts),
            "about" => sender.input(Msg::About),
            "newlist" => sender.input(Msg::NewList),
            // The snooze chooser, as a notification's Snooze… asks for it.
            "snooze" => {
                if let Some(h) = task(arg) {
                    sender.input(Msg::SnoozePrompt(h));
                }
            }
            "editlist" => {
                if let Some(h) = list(arg) {
                    sender.input(Msg::EditList(h));
                }
            }
            // `field <title words>=<text>` types into the open dialog's
            // entry row with that title; `press <label>` clicks its button
            // (or the entry row's Enter, `press <title words>`).
            "field" => {
                let Some((title, text)) = arg.split_once('=') else {
                    return;
                };
                let title = title.trim().to_lowercase();
                match dialog_widget(w, |x| entry_titled(x, &title)) {
                    Some(x) => {
                        if let Some(r) = x.downcast_ref::<adw::EntryRow>() {
                            r.set_text(text);
                        } else if let Some(e) = x.downcast_ref::<gtk::Entry>() {
                            e.set_text(text);
                        }
                    }
                    None => eprintln!("drive: no entry {title:?} in the dialog"),
                }
            }
            // `combo <title words>=<n>` picks the open dialog's combo row
            // with that title, entry n counted from 0.
            "combo" => {
                let Some((title, n)) = arg.split_once('=') else {
                    return;
                };
                let title = title.trim().to_lowercase();
                let found = dialog_widget(w, |x| {
                    x.downcast_ref::<adw::ComboRow>()
                        .is_some_and(|r| r.title().to_lowercase().contains(&title))
                });
                match (found.and_downcast::<adw::ComboRow>(), n.trim().parse()) {
                    (Some(r), Ok(n)) => r.set_selected(n),
                    _ => eprintln!("drive: no combo {title:?} in the dialog"),
                }
            }
            "press" => {
                let want = arg.trim().to_lowercase();
                let found = dialog_widget(w, |x| {
                    x.downcast_ref::<gtk::Button>()
                        .is_some_and(|b| button_words(b).contains(&want))
                        || entry_titled(x, &want)
                });
                match found {
                    Some(x) => {
                        if let Some(b) = x.downcast_ref::<gtk::Button>() {
                            b.emit_clicked();
                        } else if let Some(r) = x.downcast_ref::<adw::EntryRow>() {
                            // Enter on a row with an apply button applies it
                            // and is not an `entry-activated`.
                            let signal = if r.shows_apply_button() {
                                "apply"
                            } else {
                                "entry-activated"
                            };
                            r.emit_by_name::<()>(signal, &[]);
                        } else if let Some(e) = x.downcast_ref::<gtk::Entry>() {
                            e.emit_activate();
                        }
                    }
                    None => eprintln!("drive: nothing in the dialog says {want:?}"),
                }
            }
            "scheme" => adw::StyleManager::default().set_color_scheme(match arg {
                "dark" => adw::ColorScheme::ForceDark,
                "light" => adw::ColorScheme::ForceLight,
                _ => adw::ColorScheme::Default,
            }),
            "size" => {
                let mut it = arg.split_whitespace().filter_map(|n| n.parse::<i32>().ok());
                if let (Some(width), Some(height)) = (it.next(), it.next()) {
                    w.window.set_default_size(width, height);
                }
            }
            // Scroll what the open dialog (or else the view) shows to a place.
            // The Day scroller: `dayscroll Y` scrolls it to Y; either way it
            // prints the adjustment next to where the grid is drawn, which
            // differ when a value never reached the layout.
            "dayscroll" => {
                if let Ok(y) = arg.trim().parse::<f64>() {
                    crate::daygrid::scroll_day_to(y);
                }
                match crate::daygrid::scroll_probe() {
                    Some(p) => eprintln!("dayscroll: {p}"),
                    None => eprintln!("dayscroll: no day grid"),
                }
            }
            "scroll" => {
                let root: gtk::Widget = w
                    .window
                    .visible_dialog()
                    .map_or_else(|| w.clamp.clone().upcast(), |d| d.upcast());
                let mut stack = vec![root];
                while let Some(widget) = stack.pop() {
                    if let Ok(s) = widget.clone().downcast::<gtk::ScrolledWindow>()
                        && s.is_mapped()
                    {
                        s.vadjustment().set_value(arg.parse().unwrap_or(0.0));
                        break;
                    }
                    let mut child = widget.first_child();
                    while let Some(c) = child {
                        child = c.next_sibling();
                        stack.push(c);
                    }
                }
            }
            "close-dialog" => {
                if let Some(d) = w.window.visible_dialog() {
                    d.close();
                }
            }
            _ => eprintln!("drive: unknown command {command:?}"),
        }
    }

    fn render_sign_in(&self, w: &Widgets) {
        let s = &w.signin;
        let waiting = self.signing_in.is_some();
        s.waiting.set_visible(waiting);
        s.button.set_sensitive(!waiting);
        s.entry.set_sensitive(!waiting);
        if let Some(url) = self.signing_in.as_ref().filter(|u| !u.is_empty()) {
            s.again.set_uri(url);
            s.again.set_visible(true);
        } else {
            s.again.set_visible(false);
        }
        s.error.set_visible(self.sign_in_error.is_some());
        s.error
            .set_text(self.sign_in_error.as_deref().unwrap_or(""));
    }
}

fn sign_in_page(tx: &Tx) -> (adw::StatusPage, SignIn) {
    let page = adw::StatusPage::builder()
        .icon_name("cloud-outline-thick-symbolic")
        .title("Sign in to Nextcloud")
        .description("asst keeps your tasks on Nextcloud, where Apple Reminders on your iPhone finds them too.")
        .build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 12);
    b.set_halign(gtk::Align::Center);
    b.set_width_request(320);
    let entry = gtk::Entry::builder()
        .placeholder_text("cloud.example.com")
        .input_purpose(gtk::InputPurpose::Url)
        .build();
    b.append(&entry);
    let button = gtk::Button::with_label("Sign In");
    button.add_css_class("pill");
    button.add_css_class("suggested-action");
    b.append(&button);
    let submit = {
        let tx = tx.clone();
        let entry = entry.clone();
        move || {
            let server = entry.text().trim().to_string();
            if !server.is_empty() {
                tx.emit(Msg::SignIn(server));
            }
        }
    };
    {
        let submit = submit.clone();
        entry.connect_activate(move |_| submit());
    }
    button.connect_clicked(move |_| submit());

    let waiting = gtk::Box::new(gtk::Orientation::Vertical, 6);
    waiting.append(&adw::Spinner::new());
    let note = gtk::Label::new(Some("Approve asst in the browser, then come back."));
    note.set_wrap(true);
    note.add_css_class("dim-label");
    waiting.append(&note);
    let again = gtk::LinkButton::with_label("https://nextcloud.com", "Open the page again");
    waiting.append(&again);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("flat");
    {
        let tx = tx.clone();
        cancel.connect_clicked(move |_| tx.emit(Msg::CancelSignIn));
    }
    waiting.append(&cancel);
    waiting.set_visible(false);
    b.append(&waiting);
    let error = gtk::Label::new(None);
    error.add_css_class("error");
    error.set_wrap(true);
    error.set_visible(false);
    b.append(&error);
    page.set_child(Some(&b));
    (
        page,
        SignIn {
            entry,
            button,
            waiting,
            again,
            error,
        },
    )
}

/// Sort, dates, completed tasks, priorities, lists: remembered per view.
fn view_menu(tx: Tx) -> gtk::Popover {
    let current = CURRENT_VIEW.with(|c| c.borrow().clone());
    let Some((nav, opts)) = current else {
        return ui::menu(&[]);
    };
    let heading = |text: &str| -> gtk::Widget {
        ui::label(text, &["caption-heading", "menu-heading"]).upcast()
    };
    let set = |next: ViewOpts| {
        let tx = tx.clone();
        move || tx.emit(Msg::SetViewOpts(next.clone()))
    };
    let mut items: Vec<gtk::Widget> = Vec::new();
    if nav != Nav::Completed {
        items.push(heading("Sort by"));
        let sort_now = opts.sort_for(&nav);
        for sort in Sort::ALL {
            if sort == Sort::Custom && !nav.is_list() {
                continue;
            }
            let mut next = opts.clone();
            next.sort = Some(sort);
            items.push(
                Item::new(None, sort.label())
                    .checked(sort_now == sort)
                    .build(set(next))
                    .upcast(),
            );
        }
        if sort_now != Sort::Custom {
            let mut next = opts.clone();
            next.descending = !opts.descending;
            items.push(ui::separator());
            items.push(
                Item::new(Some("view-sort-descending-rtl-symbolic"), "Descending")
                    .checked(opts.descending)
                    .build(set(next))
                    .upcast(),
            );
        }
    }
    if nav.filters_by_date() {
        items.push(ui::separator());
        items.push(heading("Due date"));
        for due in model::DueFilter::ALL {
            let mut next = opts.clone();
            next.due = due;
            items.push(
                Item::new(None, due.label())
                    .checked(opts.due == due)
                    .build(set(next))
                    .upcast(),
            );
        }
    }
    if nav == Nav::Completed {
        let lists = CURRENT_LISTS.with(|l| l.borrow().clone());
        items.push(heading("Lists"));
        for l in &lists {
            let hidden = opts.hide_lists.contains(&l.href);
            let mut next = opts.clone();
            next.hide_lists.retain(|h| *h != l.href);
            if !hidden {
                if next.hide_lists.len() + 1 >= lists.len() {
                    // Not the last one left.
                    continue;
                }
                next.hide_lists.push(l.href.clone());
            }
            let ring = ui::list_mark(l, 12);
            let item = Item::new(None, &l.name).checked(!hidden).build(set(next));
            if let Some(content) = item.child().and_downcast::<gtk::Box>() {
                content.prepend(&ring);
            }
            items.push(item.upcast());
        }
        items.push(ui::separator());
        let tx = tx.clone();
        items.push(
            Item::new(Some("user-trash-symbolic"), "Delete all completed tasks…")
                .danger()
                .build(move || tx.emit(Msg::AskDeleteCompleted(None)))
                .upcast(),
        );
    }
    if matches!(nav, Nav::Inbox | Nav::List(_) | Nav::Today) {
        items.push(ui::separator());
        let tx = tx.clone();
        let mut next = opts.clone();
        next.show_completed = !opts.show_completed;
        items.push(
            Item::new(Some("check-round-outline-symbolic"), "Show completed")
                .checked(opts.show_completed)
                .build(move || tx.emit(Msg::SetViewOpts(next.clone())))
                .upcast(),
        );
    }
    if nav != Nav::Completed {
        items.push(ui::separator());
        items.push(ui::label("Priority", &["caption-heading", "menu-heading"]).upcast());
        for level in 1..=4u8 {
            let tx = tx.clone();
            let mut next = opts.clone();
            let i = usize::from(level - 1);
            next.priorities[i] = !opts.priorities[i];
            if !next.priorities.contains(&true) {
                continue;
            }
            let tint = [
                "priority-1-icon",
                "priority-2-icon",
                "priority-3-icon",
                "priority-4-icon",
            ][i];
            items.push(
                Item::new(
                    Some("flag-outline-thick-symbolic"),
                    model::priority_name(level),
                )
                .tint(tint)
                .checked(opts.priorities[i])
                .build(move || tx.emit(Msg::SetViewOpts(next.clone())))
                .upcast(),
            );
        }
    }
    ui::menu(&items)
}

thread_local! {
    /// The view shown and its options, for menus built on demand.
    static CURRENT_VIEW: std::cell::RefCell<Option<(Nav, ViewOpts)>> = const { std::cell::RefCell::new(None) };
    static CURRENT_LISTS: std::cell::RefCell<Vec<ListView>> = const { std::cell::RefCell::new(Vec::new()) };
    static CURRENT_ARCHIVED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A list's menu: select, edit, copy, archive, delete.
fn more_menu(tx: Tx) -> gtk::Popover {
    let Some((nav, _)) = CURRENT_VIEW.with(|c| c.borrow().clone()) else {
        return ui::menu(&[]);
    };
    let lists = CURRENT_LISTS.with(|l| l.borrow().clone());
    let list = match &nav {
        Nav::List(href) => lists.iter().find(|l| &l.href == href),
        Nav::Inbox => model::inbox(&lists),
        _ => None,
    };
    let Some(list) = list else {
        return ui::menu(&[]);
    };
    let archived = CURRENT_ARCHIVED.with(|a| a.borrow().contains(&list.href));
    sidebar::list_menu(list, archived, &tx, true)
}

/// Where the add card puts a task in `nav` when the text says nothing else.
/// Day adds to the day on view, to the inbox like any dated task.
fn add_target(nav: &Nav, inbox: Option<&str>, today: NaiveDate, viewed: NaiveDate) -> Target {
    match nav {
        Nav::List(h) => Target::List(h.clone()),
        Nav::Inbox => inbox.map_or(Target::Anywhere, |h| Target::List(h.to_string())),
        Nav::Today | Nav::Scheduled => Target::Day(today),
        Nav::Tomorrow => Target::Day(today + Days::days(1)),
        Nav::Day => Target::Day(viewed),
        _ => Target::Anywhere,
    }
}

/// Whether a task is being dragged, on the Day grid or from its row.
fn dragging() -> bool {
    crate::row::dragging().is_some() || plan::ghost_on_view()
}

/// The day Day shows once today is no longer `was`: today again if it showed
/// today, else the day it was stepped to.
fn day_after_midnight(viewed: NaiveDate, was: NaiveDate, today: NaiveDate) -> NaiveDate {
    if viewed == was { today } else { viewed }
}

/// Where an add card with nothing in it adds once today is no longer `was`:
/// to today if it did, and where its view adds now if it stood at `old`,
/// where the view added then. A day it was opened for stays.
fn target_after_midnight(
    adding: &Target,
    was: NaiveDate,
    today: NaiveDate,
    old: &Target,
    new: Target,
) -> Target {
    if *adding == Target::Day(was) {
        Target::Day(today)
    } else if adding == old {
        new
    } else {
        adding.clone()
    }
}

/// Whether an empty add card at `adding` adds to another day once `today` is
/// over, in a view that shows the day `viewed`.
fn moves_at_midnight(
    adding: &Target,
    nav: &Nav,
    inbox: Option<&str>,
    today: NaiveDate,
    viewed: NaiveDate,
) -> bool {
    let next = today + Days::days(1);
    let old = add_target(nav, inbox, today, viewed);
    let new = add_target(nav, inbox, next, day_after_midnight(viewed, today, next));
    target_after_midnight(adding, today, next, &old, new) != *adding
}

/// The day a toast says a task was planned on: none for the one on view.
fn on_day(day: NaiveDate, on_view: Option<NaiveDate>, today: NaiveDate) -> String {
    if on_view == Some(day) {
        String::new()
    } else {
        format!(" {}", fmt::day_label(day, today))
    }
}

/// Where the add card still is for `add-task` to leave it, or none to open it
/// where the view adds. An empty one whose day has passed starts over: left
/// open overnight, it would date the next task yesterday.
fn still_open(adding: Option<&Target>, holds_draft: bool, today: NaiveDate) -> Option<Target> {
    let passed = |t: &Target| matches!(t, Target::Day(day) if *day < today);
    adding.filter(|t| holds_draft || !passed(t)).cloned()
}

/// A task's title as a file name: no slashes or control characters, not too long.
fn file_name(title: &str) -> String {
    let name: String = title
        .chars()
        .map(|c| if c == '/' || c.is_control() { '-' } else { c })
        .take(60)
        .collect();
    let name = name.trim().trim_start_matches('.');
    if name.is_empty() {
        "task".into()
    } else {
        name.into()
    }
}

/// Where the keyboard is, which decides who gets a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// A field, or anything in the task open in place or the add card: their
    /// buttons take Space and Enter, and letters only act on tasks once the
    /// card is closed.
    Typing,
    /// The sidebar's tiles, list rows and buttons.
    Sidebar,
    /// Any other button, which has Space for itself.
    Native,
    /// The task column, where the vim keys act on the cursor task.
    Content,
}

fn scope(focus: Option<&gtk::Widget>) -> Scope {
    let Some(f) = focus else {
        return Scope::Content;
    };
    let within = |class: &str| {
        std::iter::successors(Some(f.clone()), |w| w.parent()).any(|w| w.has_css_class(class))
    };
    let in_card = within("task-editor") || within("add-card");
    if f.is::<gtk::Text>() || f.is::<gtk::TextView>() || in_card {
        Scope::Typing
    } else if within("app-sidebar") {
        Scope::Sidebar
    } else if f.is::<gtk::Button>() || f.ancestor(gtk::MenuButton::static_type()).is_some() {
        Scope::Native
    } else {
        Scope::Content
    }
}

/// What a key does in the task column, outside a field.
fn vim_key(key: gdk::Key) -> Option<Key> {
    Some(match key {
        gdk::Key::j => Key::Down,
        gdk::Key::k => Key::Up,
        gdk::Key::g | gdk::Key::Home => Key::First,
        gdk::Key::G | gdk::Key::End => Key::Last,
        gdk::Key::e | gdk::Key::l => Key::Open,
        gdk::Key::x | gdk::Key::space => Key::Toggle,
        gdk::Key::a | gdk::Key::o => Key::Add,
        gdk::Key::slash => Key::Find,
        gdk::Key::d => Key::Delete,
        gdk::Key::Delete => Key::Remove,
        gdk::Key::n => Key::PlanPlace,
        gdk::Key::Left => Key::PlanNudge(-(model::PLAN_SNAP as i32)),
        gdk::Key::Right => Key::PlanNudge(model::PLAN_SNAP as i32),
        gdk::Key::Up => Key::Arrow(-1),
        gdk::Key::Down => Key::Arrow(1),
        gdk::Key::_1 => Key::Priority(1),
        gdk::Key::_2 => Key::Priority(2),
        gdk::Key::_3 => Key::Priority(3),
        gdk::Key::_4 => Key::Priority(4),
        gdk::Key::t => Key::Today,
        gdk::Key::m => Key::Tomorrow,
        gdk::Key::w => Key::NextWeek,
        gdk::Key::bracketleft | gdk::Key::H => Key::Step(Walk::Tiles, -1),
        gdk::Key::bracketright | gdk::Key::L => Key::Step(Walk::Tiles, 1),
        gdk::Key::braceleft => Key::Step(Walk::Lists, -1),
        gdk::Key::braceright => Key::Step(Walk::Lists, 1),
        gdk::Key::s => Key::Sync,
        gdk::Key::v => Key::Select,
        gdk::Key::p => Key::NewList,
        gdk::Key::question | gdk::Key::F1 => Key::Shortcuts,
        gdk::Key::Escape => Key::Escape,
        _ => return None,
    })
}

/// What a key does with the keyboard in the sidebar, instead of what it
/// does in the task column. Left and Right stay the tiles' own.
fn sidebar_key(key: gdk::Key) -> Option<Key> {
    Some(match key {
        gdk::Key::j | gdk::Key::Down => Key::Reach(Reach::Next),
        gdk::Key::k | gdk::Key::Up => Key::Reach(Reach::Prev),
        gdk::Key::g | gdk::Key::Home => Key::Reach(Reach::First),
        gdk::Key::G | gdk::Key::End => Key::Reach(Reach::Last),
        gdk::Key::Escape => Key::ToColumn,
        _ => return None,
    })
}

/// Whether `key` changes the cursor task. No wildcard: a new key has to
/// say which side it is on.
fn acts_on_task(key: Key) -> bool {
    match key {
        Key::Open
        | Key::Toggle
        | Key::Delete
        | Key::Remove
        | Key::PlanPlace
        | Key::PlanNudge(_)
        // The arrows are the focused widget's in the sidebar and on a
        // button, unlike `j` and `k`.
        | Key::Arrow(_)
        | Key::Priority(_)
        | Key::Today
        | Key::Tomorrow
        | Key::NextWeek => true,
        Key::Down
        | Key::Up
        | Key::First
        | Key::Last
        | Key::Add
        | Key::Find
        | Key::ZoomIn
        | Key::ZoomOut
        | Key::Step(..)
        | Key::Sync
        | Key::Select
        | Key::Escape
        | Key::Reach(_)
        | Key::ToColumn
        | Key::NewList
        | Key::Shortcuts
        | Key::Preferences
        | Key::Sidebar
        | Key::Close
        | Key::Quit
        | Key::Paste
        | Key::Go(_) => false,
    }
}

/// Whether `key` may act on the cursor task with the keyboard in `scope`.
/// In the sidebar and on a button it may not: Space, the arrows and the
/// task letters belong to the focused widget, so a tile opens its view
/// instead of completing a task the cursor was left on.
fn routes_to_tasks(scope: Scope, key: gdk::Key) -> bool {
    match scope {
        Scope::Typing => false,
        Scope::Content => true,
        Scope::Sidebar | Scope::Native => !vim_key(key).is_some_and(acts_on_task),
    }
}

/// The place a digit key stands for, counting from 0: `1` is the first,
/// `9` the ninth.
fn digit_index(key: gdk::Key) -> Option<usize> {
    key.to_unicode()
        .and_then(|c| c.to_digit(10))
        .filter(|d| (1..=9).contains(d))
        .map(|d| d as usize - 1)
}

/// The chords that act wherever the keyboard is, in a field too: Ctrl keys,
/// and Alt+N for the Nth tile. Hyprland only binds Super+Alt+digit, so the
/// window gets the Alt ones.
fn chord(key: gdk::Key, state: gdk::ModifierType) -> Option<Key> {
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        return match key {
            // GDK reports the shifted keyval, `question`, with Shift held
            // where the layout needs it; `?` alone is typed in a field.
            gdk::Key::question => Some(Key::Shortcuts),
            gdk::Key::f => Some(Key::Find),
            gdk::Key::i => Some(Key::Go(Nav0::Inbox)),
            gdk::Key::t => Some(Key::Go(Nav0::Today)),
            gdk::Key::u => Some(Key::Go(Nav0::Scheduled)),
            gdk::Key::comma => Some(Key::Preferences),
            gdk::Key::b => Some(Key::Sidebar),
            gdk::Key::w => Some(Key::Close),
            gdk::Key::q => Some(Key::Quit),
            gdk::Key::Page_Up => Some(Key::Step(Walk::Both, -1)),
            gdk::Key::Page_Down => Some(Key::Step(Walk::Both, 1)),
            gdk::Key::plus | gdk::Key::equal | gdk::Key::KP_Add => Some(Key::ZoomIn),
            gdk::Key::minus | gdk::Key::KP_Subtract => Some(Key::ZoomOut),
            k => digit_index(k).map(|i| Key::Go(Nav0::List(i))),
        };
    }
    if state.contains(gdk::ModifierType::ALT_MASK) {
        return digit_index(key).map(|i| Key::Go(Nav0::Tile(i)));
    }
    None
}

/// Vim keys and shortcuts; typing in a field is left alone.
fn key_action(
    window: &adw::ApplicationWindow,
    key: gdk::Key,
    state: gdk::ModifierType,
    tx: &Tx,
) -> glib::Propagation {
    let focus = gtk::prelude::GtkWindowExt::focus(window);
    let inside = |t: glib::Type| focus.as_ref().is_some_and(|f| f.ancestor(t).is_some());
    if inside(adw::Dialog::static_type()) || inside(gtk::Popover::static_type()) {
        return glib::Propagation::Proceed;
    }
    if let Some(a) = chord(key, state) {
        tx.emit(Msg::Key(a));
        return glib::Propagation::Stop;
    }
    let scope = scope(focus.as_ref());
    if scope == Scope::Typing {
        // With a popover over the field (the add card's list suggestions),
        // Esc closes that first.
        if key == gdk::Key::Escape && !ui::popovers_open() {
            tx.emit(Msg::Key(Key::Escape));
            gtk::prelude::GtkWindowExt::set_focus(window, None::<&gtk::Widget>);
            return glib::Propagation::Stop;
        }
        return glib::Propagation::Proceed;
    }
    // Outside a field, what is pasted becomes a task.
    let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
    if ctrl && matches!(key, gdk::Key::v | gdk::Key::V) {
        tx.emit(Msg::Key(Key::Paste));
        return glib::Propagation::Stop;
    }
    if ctrl || state.contains(gdk::ModifierType::ALT_MASK) {
        return glib::Propagation::Proceed;
    }
    if scope == Scope::Sidebar
        && let Some(action) = sidebar_key(key)
    {
        tx.emit(Msg::Key(action));
        return glib::Propagation::Stop;
    }
    if !routes_to_tasks(scope, key) {
        return glib::Propagation::Proceed;
    }
    let Some(action) = vim_key(key) else {
        return glib::Propagation::Proceed;
    };
    tx.emit(Msg::Key(action));
    glib::Propagation::Stop
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #83: a clash that the open card has shown is told by asstd with the
    /// text as the server has it.
    #[test]
    fn the_card_and_asstd_name_the_same_lost_words() {
        let card = Lost::new("a", TextField::Notes, "one\ntwo");
        assert_eq!(card, Lost::new("a", TextField::Notes, "one\r\ntwo\n"));
        assert_ne!(card, Lost::new("a", TextField::Notes, "one\nthree"));
        assert_ne!(card, Lost::new("a", TextField::Title, "one\ntwo"));
        assert_ne!(card, Lost::new("b", TextField::Notes, "one\ntwo"));
    }

    /// #63: which cards a first letter just after midnight finds a day behind.
    #[test]
    fn only_a_day_said_from_today_moves_at_midnight() {
        let today = NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        let later = today + Days::days(3);
        let moves = |adding: Target, nav: Nav, viewed| {
            moves_at_midnight(&adding, &nav, Some("/inbox/"), today, viewed)
        };
        let tomorrow = today + Days::days(1);
        assert!(moves(Target::Day(today), Nav::Today, today));
        assert!(moves(Target::Day(tomorrow), Nav::Tomorrow, today));
        assert!(moves(Target::Day(today), Nav::Day, today));
        assert!(
            !moves(Target::Day(tomorrow), Nav::Day, tomorrow),
            "stepped to"
        );
        assert!(
            !moves(Target::Day(later), Nav::Scheduled, today),
            "opened for it"
        );
        assert!(!moves(Target::List("/inbox/".into()), Nav::Inbox, today));
    }

    #[test]
    fn the_sidebar_and_buttons_keep_the_task_keys_to_themselves() {
        use gdk::Key as K;
        let on_task = [
            K::x,
            K::d,
            K::t,
            K::m,
            K::w,
            K::e,
            K::l,
            K::n,
            K::_1,
            K::_2,
            K::_3,
            K::_4,
            K::space,
            K::Left,
            K::Right,
            K::Up,
            K::Down,
            K::Delete,
        ];
        // Moving the cursor and the global keys still work from anywhere.
        let elsewhere = [
            K::j,
            K::k,
            K::g,
            K::G,
            K::a,
            K::o,
            K::s,
            K::p,
            K::v,
            K::slash,
            K::question,
            K::bracketleft,
            K::bracketright,
            K::braceleft,
            K::braceright,
            K::Escape,
        ];
        for scope in [Scope::Sidebar, Scope::Native] {
            for key in on_task {
                assert!(!routes_to_tasks(scope, key), "{scope:?} {key:?}");
            }
            for key in elsewhere {
                assert!(routes_to_tasks(scope, key), "{scope:?} {key:?}");
            }
        }
        for key in on_task.into_iter().chain(elsewhere) {
            assert!(routes_to_tasks(Scope::Content, key), "{key:?}");
            assert!(!routes_to_tasks(Scope::Typing, key), "{key:?}");
        }
    }

    #[test]
    fn the_sidebar_walks_with_j_k_the_arrows_and_escape_leaves_it() {
        use gdk::Key as K;
        let reach = |key| match sidebar_key(key) {
            Some(Key::Reach(to)) => Some(to),
            _ => None,
        };
        // Up and Down are `j` and `k` here: the lists' own arrows stop at
        // the ends of the list, and the tiles are a grid.
        assert_eq!(reach(K::j), Some(Reach::Next));
        assert_eq!(reach(K::Down), Some(Reach::Next));
        assert_eq!(reach(K::k), Some(Reach::Prev));
        assert_eq!(reach(K::Up), Some(Reach::Prev));
        assert_eq!(reach(K::g), Some(Reach::First));
        assert_eq!(reach(K::Home), Some(Reach::First));
        assert_eq!(reach(K::G), Some(Reach::Last));
        assert_eq!(reach(K::End), Some(Reach::Last));
        assert!(matches!(sidebar_key(K::Escape), Some(Key::ToColumn)));
        // The rest is the focused widget's (Space, Return, Left, Right,
        // Delete) or the same as anywhere (the global letters).
        for key in [
            K::space,
            K::Return,
            K::Left,
            K::Right,
            K::Delete,
            K::x,
            K::s,
            K::p,
        ] {
            assert!(sidebar_key(key).is_none(), "{key:?}");
        }
    }

    #[test]
    fn alt_digits_map_to_tile_index() {
        use gdk::Key as K;
        let (alt, ctrl) = (gdk::ModifierType::ALT_MASK, gdk::ModifierType::CONTROL_MASK);
        let digits = [
            K::_1,
            K::_2,
            K::_3,
            K::_4,
            K::_5,
            K::_6,
            K::_7,
            K::_8,
            K::_9,
        ];
        // Alt+N is the Nth tile and Ctrl+N the Nth list, counting from 0.
        for (i, key) in digits.into_iter().enumerate() {
            assert!(matches!(chord(key, alt), Some(Key::Go(Nav0::Tile(n))) if n == i));
            assert!(matches!(chord(key, ctrl), Some(Key::Go(Nav0::List(n))) if n == i));
            assert!(chord(key, gdk::ModifierType::empty()).is_none());
        }
        // Zero is no place; and a lock key held makes no difference.
        assert!(chord(K::_0, alt).is_none());
        assert!(matches!(
            chord(K::_2, alt | gdk::ModifierType::LOCK_MASK),
            Some(Key::Go(Nav0::Tile(1)))
        ));
        // Alt with a letter, or an arrow (it moves a focused tile), is the
        // focused widget's.
        for key in [K::i, K::Left, K::Right, K::bracketright] {
            assert!(chord(key, alt).is_none(), "{key:?}");
        }
        // Ctrl+PgUp/PgDn walk the tiles then the lists; `[ ]` only the tiles
        // and `{ }` only the lists.
        assert!(matches!(
            chord(K::Page_Down, ctrl),
            Some(Key::Step(Walk::Both, 1))
        ));
        assert!(matches!(
            chord(K::Page_Up, ctrl),
            Some(Key::Step(Walk::Both, -1))
        ));
        assert!(matches!(
            vim_key(K::bracketright),
            Some(Key::Step(Walk::Tiles, 1))
        ));
        assert!(matches!(vim_key(K::H), Some(Key::Step(Walk::Tiles, -1))));
        assert!(matches!(
            vim_key(K::braceleft),
            Some(Key::Step(Walk::Lists, -1))
        ));
        assert!(matches!(
            vim_key(K::braceright),
            Some(Key::Step(Walk::Lists, 1))
        ));
    }

    #[test]
    fn ctrl_question_shows_the_shortcuts_from_a_field_too() {
        use gdk::Key as K;
        let (ctrl, shift) = (
            gdk::ModifierType::CONTROL_MASK,
            gdk::ModifierType::SHIFT_MASK,
        );
        // `?` is Shift+/ on most layouts, and GDK reports `question` with
        // Shift still in the state; the chord takes it either way.
        for state in [ctrl, ctrl | shift] {
            assert!(matches!(chord(K::question, state), Some(Key::Shortcuts)));
        }
        // `?` and F1 alone stay the task column's: in a field `?` is typed.
        assert!(chord(K::question, shift).is_none());
        assert!(chord(K::F1, gdk::ModifierType::empty()).is_none());
        assert!(matches!(vim_key(K::question), Some(Key::Shortcuts)));
        assert!(matches!(vim_key(K::F1), Some(Key::Shortcuts)));
    }

    #[test]
    fn arrows_step_the_cursor_and_the_delete_key_needs_no_second_press() {
        use gdk::Key as K;
        assert!(matches!(vim_key(K::Up), Some(Key::Arrow(-1))));
        assert!(matches!(vim_key(K::Down), Some(Key::Arrow(1))));
        // Left and Right only ever nudge a block.
        assert!(matches!(vim_key(K::Left), Some(Key::PlanNudge(n)) if n < 0));
        assert!(matches!(vim_key(K::Right), Some(Key::PlanNudge(n)) if n > 0));
        // `d` waits for a second `d`, as vim's does; the Delete key acts.
        assert!(matches!(vim_key(K::d), Some(Key::Delete)));
        assert!(matches!(vim_key(K::Delete), Some(Key::Remove)));
    }

    #[test]
    fn day_adds_to_the_day_on_view_and_does_not_fall_through_to_anywhere() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 18).unwrap();
        let viewed = today + Days::days(3);
        let inbox = Some("/u/inbox/");
        assert_eq!(
            add_target(&Nav::Day, inbox, today, viewed),
            Target::Day(viewed)
        );
        assert_eq!(
            add_target(&Nav::Today, inbox, today, viewed),
            Target::Day(today)
        );
        assert_eq!(
            add_target(&Nav::Inbox, inbox, today, viewed),
            Target::List("/u/inbox/".into())
        );
    }

    #[test]
    fn a_new_day_moves_the_view_of_today_and_not_a_day_stepped_to() {
        let dec = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        assert_eq!(day_after_midnight(dec(24), dec(24), dec(25)), dec(25));
        assert_eq!(day_after_midnight(dec(23), dec(24), dec(25)), dec(23));
        assert_eq!(day_after_midnight(dec(26), dec(24), dec(25)), dec(26));
        // West across midnight, today is the day before.
        assert_eq!(day_after_midnight(dec(25), dec(25), dec(24)), dec(24));
    }

    #[test]
    fn a_new_day_moves_an_empty_card_with_its_view() {
        let dec = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let day = |d| Target::Day(dec(d));
        // (view, day on view before and after, card at, card then), from the
        // 24th to the 25th
        for (nav, viewed, at, then) in [
            (Nav::Tomorrow, (24, 25), day(25), day(26)),
            (Nav::Today, (24, 25), day(24), day(25)),
            (Nav::Day, (24, 25), day(24), day(25)),
            (Nav::Day, (27, 27), day(27), day(27)),
            // The + of tomorrow's section, and a list's card.
            (Nav::Scheduled, (24, 25), day(25), day(25)),
            (
                Nav::List("/l/".into()),
                (24, 25),
                Target::List("/l/".into()),
                Target::List("/l/".into()),
            ),
        ] {
            let old = add_target(&nav, None, dec(24), dec(viewed.0));
            let new = add_target(&nav, None, dec(25), dec(viewed.1));
            let moved = target_after_midnight(&at, dec(24), dec(25), &old, new);
            assert_eq!(moved, then, "{nav:?} {at:?}");
        }
    }

    #[test]
    fn a_toast_names_the_day_planned_on_unless_it_is_on_view() {
        let dec = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        assert_eq!(on_day(dec(25), Some(dec(25)), dec(25)), "");
        assert_eq!(on_day(dec(24), Some(dec(25)), dec(25)), " yesterday");
        assert_eq!(on_day(dec(25), None, dec(25)), " today", "away from Day");
    }

    #[test]
    fn add_task_leaves_an_open_card_where_it_is_unless_its_day_passed_unused() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 18).unwrap();
        let friday = Target::Day(today + Days::days(5));
        let yesterday = Target::Day(today - Days::days(1));
        let list = Target::List("/u/work/".into());
        // (open at, something typed) -> left there
        for (adding, typed, left) in [
            (None, false, false),
            (Some(&Target::Day(today)), false, true),
            (Some(&friday), false, true),
            (Some(&friday), true, true),
            (Some(&list), false, true),
            (Some(&yesterday), true, true),
            (Some(&yesterday), false, false),
        ] {
            let expected = adding.filter(|_| left).cloned();
            assert_eq!(
                still_open(adding, typed, today),
                expected,
                "{adding:?} typed: {typed}"
            );
        }
    }
}
