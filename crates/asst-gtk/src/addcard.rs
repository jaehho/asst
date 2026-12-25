//! The card for adding tasks in place: type with quick-add syntax and see
//! what was understood, or set the date, priority, reminders and list with
//! buttons; notes go under the title, and notes to link under those (quick
//! add started from a note). Typing `#` suggests lists. Enter adds and keeps
//! the card open for the next one; in the notes, Enter adds too and
//! Shift+Enter starts a new line. In the window, what is typed is added when
//! the card is left (Esc, another view, the window closing); the cancel
//! button is what throws it away. Text with nothing left once the date, list
//! and priority are read out is no task: Add stays off and says so, and
//! nothing is sent, so what was typed stays in the card, to finish the next
//! time it opens.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use asst_core::api::{AddSpec, ListView, local_source};
use asst_core::config::{Config, DefaultReminder, state_dir};
use asst_core::fmt;
use asst_core::quickadd::{self, Kind};
use asst_core::task::{Status, Task};
use asst_core::time::{Trigger, When};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk, glib, pango};
use serde::{Deserialize, Serialize};

use crate::model::{self, capitalize};
use crate::pickers::{self, DateOpts, Schedule};
use crate::window::{Msg, Tx};
use crate::{notes, ui};

/// The Add button's words: ready, and what is missing.
const ADD: &str = "Add Task";
const ADD_NEEDS_TITLE: &str = "Add a title";

/// Starts making a list of the name given.
pub type MakeList = Rc<dyn Fn(String)>;

/// Where a task added from the card goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    List(String),
    Day(NaiveDate),
    /// The inbox, or whatever the text says.
    Anywhere,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Chosen {
    schedule: Option<Schedule>,
    priority: Option<u8>,
    list: Option<String>,
    alarms: Option<Vec<Trigger>>,
}

/// A task on its way to asstd, and what `put_back` needs should it not get
/// there: which parts of it were chosen, and where the card added to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sent {
    pub spec: AddSpec,
    chosen: Chosen,
    target: Target,
    /// When its text was read, and in which zone (its IANA name), for the day
    /// its "tomorrow" is.
    read_at: DateTime<Utc>,
    zone: String,
}

impl Sent {
    fn read_at(&self) -> DateTime<Tz> {
        let zone = self.zone.parse().unwrap_or_else(|_| pickers::zone());
        self.read_at.with_timezone(&zone)
    }
}

/// What the window's card sent and asstd has not taken, and, once the window
/// has quit, what was typed in it.
fn kept_path() -> PathBuf {
    state_dir().join("add-card.json")
}

/// The file holds his words, so it is for him alone to read.
fn write_kept(path: &Path, tasks: &[Sent]) -> std::io::Result<()> {
    std::fs::create_dir_all(state_dir())?;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(tasks)?)?;
    std::fs::rename(&tmp, path)
}

pub struct AddCard {
    pub root: gtk::Box,
    entry: gtk::Entry,
    notes: gtk::TextView,
    /// Notes the next tasks link to.
    chips: adw::WrapBox,
    date_button: gtk::MenuButton,
    date_label: gtk::Label,
    priority_icon: gtk::Image,
    list_label: gtk::Label,
    list_ring: gtk::Box,
    reminders: gtk::MenuButton,
    reminder_dot: gtk::Widget,
    keep: gtk::ToggleButton,
    add: gtk::Button,
    /// Lists matching the `#word` being typed.
    suggest: gtk::Popover,
    suggest_rows: gtk::ListBox,
    /// The names in `suggest_rows`, in order.
    suggested: RefCell<Vec<String>>,
    /// The `#word` they were offered for.
    suggested_for: RefCell<Option<String>>,
    /// The `#word` the last suggestion row would make a list of.
    suggest_new: RefCell<Option<String>>,
    /// Makes a list nothing is named for. Without it, no row offers one.
    on_create: RefCell<Option<MakeList>>,
    /// The list being made, and an add waiting on it.
    making: RefCell<Option<String>>,
    add_when_made: Cell<bool>,
    chosen: RefCell<Chosen>,
    /// The task `put_back` brought. `chosen` is all from it and goes with it.
    returned: RefCell<Option<Sent>>,
    /// Tasks that came back, or were pasted over, while the card held
    /// something else. They go when the card is left; one without a title is
    /// put back when it next opens.
    waiting: RefCell<VecDeque<Sent>>,
    /// Sent, and asstd has not answered yet.
    unanswered: RefCell<Vec<Sent>>,
    target: RefCell<Target>,
    /// Today, as it was when the target was set, for one that moves with it:
    /// Tomorrow's, or the day on view while that is today.
    today: Cell<Option<NaiveDate>>,
    /// Something was typed when the text last changed.
    begun: Cell<bool>,
    lists: RefCell<Vec<ListView>>,
    /// Hrefs of the archived lists: known by name, but not offered.
    archived: RefCell<Vec<String>>,
    sunday_first: Cell<bool>,
    /// 1 to 4: what a task gets when neither the text nor a button says.
    default_priority: Cell<u8>,
    read_dates: Cell<bool>,
    /// What asstd falls back to for a task with a due time.
    default_reminder: Cell<DefaultReminder>,
    /// The task, and whether it was added by leaving the card.
    on_add: Box<dyn Fn(Sent, bool)>,
    leaving: Cell<bool>,
    on_cancel: Rc<dyn Fn()>,
    /// Leaving the card with a title typed adds the task (the window's
    /// card; quick add's popup throws it away).
    save_on_leave: bool,
}

impl AddCard {
    /// The window's card sends its tasks as messages.
    pub fn for_window(tx: Tx) -> Rc<AddCard> {
        let cancel = tx.clone();
        AddCard::build(
            move |sent, implicit| tx.emit(Msg::Add(Box::new(sent), implicit)),
            move || cancel.emit(Msg::HideAdd),
            true,
        )
    }

    pub fn new(on_add: impl Fn(Sent) + 'static, on_cancel: impl Fn() + 'static) -> Rc<AddCard> {
        AddCard::build(move |sent, _| on_add(sent), on_cancel, false)
    }

    fn build(
        on_add: impl Fn(Sent, bool) + 'static,
        on_cancel: impl Fn() + 'static,
        save_on_leave: bool,
    ) -> Rc<AddCard> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.add_css_class("card");
        root.add_css_class("add-card");

        let entry = gtk::Entry::builder()
            .placeholder_text("Task name   tomorrow 5pm  #list  p1  !30m  every mon")
            .hexpand(true)
            .build();
        entry.add_css_class("flat");
        entry.add_css_class("add-entry");
        ui::keep_selection(&entry);
        root.append(&entry);

        let chips = adw::WrapBox::builder()
            .child_spacing(6)
            .line_spacing(6)
            .visible(false)
            .build();
        root.append(&chips);
        let notes = ui::text_view("Notes");
        notes.add_css_class("add-notes");
        root.append(&notes);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        let date_label = gtk::Label::builder()
            .label("Date")
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let date_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        date_content.append(&gtk::Image::from_icon_name("month-symbolic"));
        date_content.append(&date_label);
        let date_button = gtk::MenuButton::builder().child(&date_content).build();
        date_button.add_css_class("flat");
        ui::tip(&date_button, "Date", "Ctrl+D");
        actions.append(&date_button);

        let priority_icon = gtk::Image::from_icon_name("flag-outline-thick-symbolic");
        let priority_button = gtk::MenuButton::builder().child(&priority_icon).build();
        priority_button.add_css_class("flat");
        priority_button.set_tooltip_text(Some("Priority"));
        actions.append(&priority_button);

        let reminders = gtk::MenuButton::builder()
            .icon_name("alarm-symbolic")
            .build();
        reminders.add_css_class("flat");
        ui::tip(&reminders, "Reminders", "Ctrl+R");
        let reminder_dot = gtk::Box::builder()
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .can_target(false)
            .visible(false)
            .build();
        reminder_dot.add_css_class("indicator");
        let reminder_box = gtk::Overlay::builder().child(&reminders).build();
        reminder_box.add_overlay(&reminder_dot);
        actions.append(&reminder_box);

        let list_ring = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let list_label = gtk::Label::builder()
            .label("Inbox")
            .max_width_chars(18)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let list_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        list_content.append(&list_ring);
        list_content.append(&list_label);
        let list_button = gtk::MenuButton::builder().child(&list_content).build();
        list_button.add_css_class("flat");
        list_button.set_tooltip_text(Some("List"));
        actions.append(&list_button);

        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        actions.append(&spacer);
        let keep = gtk::ToggleButton::builder()
            .icon_name("playlist-repeat-symbolic")
            .visible(false)
            .build();
        keep.add_css_class("flat");
        ui::tip(&keep, "Keep adding", "Ctrl+K");
        actions.append(&keep);
        // An icon, so the buttons still fit a phone-wide window.
        let cancel = gtk::Button::from_icon_name("window-close-symbolic");
        cancel.add_css_class("flat");
        if save_on_leave {
            ui::tip(&cancel, "Discard", "Esc keeps what you typed");
        } else {
            ui::tip(&cancel, "Cancel", "Esc");
        }
        actions.append(&cancel);
        let add = gtk::Button::with_label(ADD_NEEDS_TITLE);
        add.add_css_class("suggested-action");
        add.set_sensitive(false);
        actions.append(&add);
        root.append(&actions);

        let suggest_rows = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Browse)
            .can_focus(false)
            .build();
        suggest_rows.add_css_class("picker-list");
        let suggest = gtk::Popover::builder()
            .child(&suggest_rows)
            .autohide(false)
            .can_focus(false)
            .has_arrow(false)
            .position(gtk::PositionType::Bottom)
            .build();
        suggest.add_css_class("menu-popover");
        suggest.set_parent(&entry);
        // Open, it keeps Esc for itself (see `window::key_action`).
        ui::track(&suggest);

        let card = Rc::new(AddCard {
            root,
            entry: entry.clone(),
            notes,
            chips,
            date_button: date_button.clone(),
            date_label,
            priority_icon,
            list_label,
            list_ring,
            reminders: reminders.clone(),
            reminder_dot: reminder_dot.upcast(),
            keep,
            add: add.clone(),
            suggest,
            suggest_rows,
            suggested: RefCell::default(),
            suggested_for: RefCell::default(),
            suggest_new: RefCell::default(),
            on_create: RefCell::default(),
            making: RefCell::default(),
            add_when_made: Cell::new(false),
            chosen: RefCell::default(),
            returned: RefCell::default(),
            waiting: RefCell::default(),
            unanswered: RefCell::default(),
            target: RefCell::new(Target::Anywhere),
            today: Cell::default(),
            begun: Cell::default(),
            lists: RefCell::default(),
            archived: RefCell::default(),
            sunday_first: Cell::new(false),
            default_priority: Cell::new(4),
            read_dates: Cell::new(true),
            default_reminder: Cell::new(Config::default().default_reminder()),
            on_add: Box::new(on_add),
            leaving: Cell::new(false),
            on_cancel: Rc::new(on_cancel),
            save_on_leave,
        });
        {
            // Before `enhance`, whose handler carries a list on from a
            // newline: a stopped newline must not reach it.
            let weak = Rc::downgrade(&card);
            notes_enter(&card.notes, move || {
                if let Some(c) = weak.upgrade() {
                    if c.has_title() {
                        c.submit();
                    } else {
                        c.entry.grab_focus();
                    }
                }
            });
            notes::enhance(&card.notes);
        }
        {
            let weak = Rc::downgrade(&card);
            entry.connect_changed(move |_| {
                if let Some(c) = weak.upgrade() {
                    c.typed();
                    c.refresh();
                    // Once the cursor has moved past what was typed.
                    let weak = weak.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(c) = weak.upgrade() {
                            c.suggest_lists();
                        }
                    });
                }
            });
        }
        {
            // Typing over a selection says `changed` only once the new text
            // is in, but the buffer is empty in between.
            let weak = Rc::downgrade(&card);
            entry.buffer().connect_length_notify(move |buffer| {
                if let Some(c) = weak.upgrade()
                    && buffer.length() == 0
                {
                    c.forget_returned();
                }
            });
        }
        {
            let weak = Rc::downgrade(&card);
            card.notes.buffer().connect_changed(move |_| {
                if let Some(c) = weak.upgrade() {
                    c.forget_returned();
                    c.typed();
                }
            });
        }
        {
            let weak = Rc::downgrade(&card);
            entry.connect_activate(move |_| {
                if let Some(c) = weak.upgrade() {
                    c.submit();
                }
            });
        }
        {
            let weak = Rc::downgrade(&card);
            add.connect_clicked(move |_| {
                if let Some(c) = weak.upgrade() {
                    c.submit();
                }
            });
        }
        {
            let weak = Rc::downgrade(&card);
            cancel.connect_clicked(move |_| {
                if let Some(c) = weak.upgrade() {
                    c.discard();
                    (c.on_cancel)();
                }
            });
        }
        {
            // The list suggestions take arrows, Enter, Tab and Esc while up.
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(&card);
            keys.connect_key_pressed(move |_, key, _, _| {
                let Some(c) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if !c.suggesting() {
                    return glib::Propagation::Proceed;
                }
                // Offered for the word before the last keys, when they came
                // too fast.
                if *c.suggested_for.borrow() != c.hash_word().map(|(_, _, w)| w) {
                    c.suggest_lists();
                    if !c.suggesting() {
                        return glib::Propagation::Proceed;
                    }
                }
                let chosen = c.suggest_rows.selected_row().is_some();
                match key {
                    gdk::Key::Down | gdk::Key::Up => {
                        c.move_suggestion(if key == gdk::Key::Down { 1 } else { -1 });
                    }
                    // Nothing is chosen while the only offer is a new list:
                    // `#123` is text, and Enter adds the task.
                    gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::Tab if !chosen => {
                        return glib::Propagation::Proceed;
                    }
                    gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::Tab => c.take_suggestion(),
                    gdk::Key::Escape => c.suggest.popdown(),
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            });
            card.entry.add_controller(keys);
        }
        {
            let keys = gtk::EventControllerKey::new();
            let weak = Rc::downgrade(&card);
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::Escape
                    && let Some(c) = weak.upgrade()
                {
                    c.leave();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            card.entry.add_controller(keys);
        }
        {
            // Ctrl+Enter adds from the notes too.
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(&card);
            keys.connect_key_pressed(move |_, key, _, state| {
                if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
                    && state.contains(gdk::ModifierType::CONTROL_MASK)
                    && let Some(c) = weak.upgrade()
                {
                    c.submit();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            card.notes.add_controller(keys);
        }
        {
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(&card);
            keys.connect_key_pressed(move |_, key, _, state| {
                let Some(c) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if !state.contains(gdk::ModifierType::CONTROL_MASK) {
                    return glib::Propagation::Proceed;
                }
                match key {
                    gdk::Key::d => c.date_button.popup(),
                    gdk::Key::r => c.reminders.popup(),
                    gdk::Key::k if c.keep.is_visible() => c.keep.set_active(!c.keep.is_active()),
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            });
            card.root.add_controller(keys);
        }
        {
            let weak = Rc::downgrade(&card);
            card.suggest_rows.connect_row_activated(move |_, row| {
                if let Some(c) = weak.upgrade() {
                    c.suggest_rows.select_row(Some(row));
                    c.take_suggestion();
                }
            });
        }
        {
            let weak = Rc::downgrade(&card);
            date_button.set_create_popup_func(move |mb| {
                let Some(c) = weak.upgrade() else { return };
                let start = c.chosen.borrow().schedule.clone().unwrap_or_default();
                let weak = Rc::downgrade(&c);
                mb.set_popover(Some(&pickers::date_popover(
                    start,
                    DateOpts {
                        sunday_first: c.sunday_first.get(),
                        full: true,
                        clear: false,
                    },
                    move |s| {
                        if let Some(c) = weak.upgrade() {
                            c.chosen.borrow_mut().schedule = Some(s);
                            c.refresh();
                        }
                    },
                )));
            });
        }
        {
            let weak = Rc::downgrade(&card);
            priority_button.set_create_popup_func(move |mb| {
                let Some(c) = weak.upgrade() else { return };
                let current = c.priority();
                let weak = Rc::downgrade(&c);
                mb.set_popover(Some(&pickers::priority_popover(current, move |level| {
                    if let Some(c) = weak.upgrade() {
                        c.chosen.borrow_mut().priority = Some(level);
                        c.refresh();
                    }
                })));
            });
        }
        {
            let weak = Rc::downgrade(&card);
            reminders.set_create_popup_func(move |mb| {
                let Some(c) = weak.upgrade() else { return };
                let weak = Rc::downgrade(&c);
                mb.set_popover(Some(&pickers::reminder_popover(
                    &c.draft(),
                    move |triggers, _| {
                        if let Some(c) = weak.upgrade() {
                            c.chosen.borrow_mut().alarms = triggers;
                            c.refresh();
                        }
                    },
                    None,
                )));
            });
        }
        {
            let weak = Rc::downgrade(&card);
            list_button.set_create_popup_func(move |mb| {
                let Some(c) = weak.upgrade() else { return };
                let current = c.list_href();
                let lists = c.pickable();
                let weak = Rc::downgrade(&c);
                let create = c.on_create.borrow().is_some().then(|| {
                    let weak = Rc::downgrade(&c);
                    Rc::new(move |name: String| {
                        if let Some(c) = weak.upgrade() {
                            c.make_list(name);
                        }
                    }) as MakeList
                });
                mb.set_popover(Some(&pickers::list_popover_with(
                    &lists,
                    current.as_deref(),
                    move |href| {
                        if let Some(c) = weak.upgrade() {
                            c.chosen.borrow_mut().list = Some(href);
                            c.refresh();
                        }
                    },
                    create,
                )));
            });
        }
        card
    }

    pub fn set_text(&self, text: &str) {
        self.entry.set_text(text);
        self.entry.set_position(-1);
    }

    /// Text from elsewhere (the clipboard): its first line is the title, the
    /// rest goes in the notes. Whether the card held something else, which
    /// waits now.
    pub fn fill(&self, text: &str) -> bool {
        let held = self.holds_draft();
        if held {
            let task = self.typed_task();
            self.waiting.borrow_mut().push_back(task);
            self.clear();
        }
        let text = text.trim();
        let (title, rest) = text.split_once('\n').unwrap_or((text, ""));
        self.set_text(title.trim());
        self.notes.buffer().set_text(rest.trim());
        held
    }

    /// Put back a task that asstd did not add, with all it was sent with, and
    /// so with the date and list it had, wherever the card adds to now.
    /// `false` when the card holds something else, which stays.
    pub fn put_back(&self, sent: Sent) -> bool {
        self.no_longer_out(&sent);
        let empty = !self.holds_draft();
        if empty {
            self.show(sent);
        } else {
            self.waiting.borrow_mut().push_back(sent);
        }
        self.keep_sent();
        empty
    }

    fn show(&self, sent: Sent) {
        self.notes
            .buffer()
            .set_text(sent.spec.description.as_deref().unwrap_or_default());
        self.set_text(&sent.spec.text);
        *self.chosen.borrow_mut() = sent.chosen.clone();
        *self.returned.borrow_mut() = Some(sent);
        self.refresh();
    }

    fn send(&self, sent: Sent, leaving: bool) {
        self.unanswered.borrow_mut().push(sent.clone());
        (self.on_add)(sent, leaving);
    }

    /// asstd has `sent`.
    pub fn taken(&self, sent: &Sent) {
        self.no_longer_out(sent);
        self.keep_sent();
    }

    fn no_longer_out(&self, sent: &Sent) {
        let mut unanswered = self.unanswered.borrow_mut();
        unanswered.retain(|s| s.spec.source != sent.spec.source);
    }

    pub fn awaits_answer(&self) -> bool {
        !self.unanswered.borrow().is_empty()
    }

    /// Whether nothing is left to add: typed, waiting or on its way. What
    /// waited is put in the card, if that is empty.
    pub fn finished(&self) -> bool {
        if !self.holds_draft() {
            self.show_waiting();
        }
        !self.holds_draft() && !self.awaits_answer()
    }

    /// Keep for the window's next start what asstd has not taken, and what is
    /// typed.
    pub fn keep_on_disk(&self) {
        self.keep(self.holds_draft().then(|| self.typed_task()));
    }

    /// Bring the file up to date once asstd has answered or a task that came
    /// back is dropped, so that a window that ends without quitting loses and
    /// repeats nothing. One asstd took without the answer getting here is in
    /// it too, and is found by its source when it is sent again.
    fn keep_sent(&self) {
        self.keep(self.returned.borrow().clone());
    }

    fn keep(&self, in_card: Option<Sent>) {
        if !self.save_on_leave {
            return;
        }
        let mut left = self.unanswered.borrow().clone();
        left.extend(self.waiting.borrow().iter().cloned());
        left.extend(in_card);
        let path = kept_path();
        let done = if left.is_empty() {
            std::fs::remove_file(&path).or_else(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(e),
            })
        } else {
            write_kept(&path, &left)
        };
        if let Err(e) = done {
            eprintln!("asst-gtk: {}: {e}", path.display());
        }
    }

    /// Take up what the last window left. What to tell him when that cannot
    /// be read: it is set aside, since the next task kept would replace it.
    pub fn take_from_disk(&self) -> Option<String> {
        let path = kept_path();
        let read = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            read => read.map_err(|e| e.to_string()),
        };
        let kept = read
            .and_then(|json| serde_json::from_str::<Vec<Sent>>(&json).map_err(|e| e.to_string()));
        match kept {
            Ok(kept) => {
                self.waiting.borrow_mut().extend(kept);
                None
            }
            Err(why) => {
                let bad = path.with_extension("json.bad");
                eprintln!("asst-gtk: {}: {why}", path.display());
                let moved = std::fs::rename(&path, &bad);
                Some(match moved {
                    Ok(()) => format!(
                        "Tasks kept from last time could not be read. They are in {}",
                        bad.display()
                    ),
                    Err(e) => format!("Tasks kept from last time could not be read: {why}; {e}"),
                })
            }
        }
    }

    /// Put the next task that waited in the empty card.
    fn show_waiting(&self) {
        let next = self.waiting.borrow_mut().pop_front();
        if let Some(sent) = next {
            self.show(sent);
        }
    }

    /// `archived` lists stay known, so a `#name` typed out in full still
    /// finds one, but are not suggested or offered in the picker, nor found
    /// by the start of their name (`parsed`).
    pub fn set_lists(&self, lists: &[ListView], archived: &[String], sunday_first: bool) {
        *self.lists.borrow_mut() = lists.to_vec();
        *self.archived.borrow_mut() = archived.to_vec();
        self.sunday_first.set(sunday_first);
        // A `#word` may name a list now, and then it is not the title.
        self.refresh();
    }

    /// The preferences for new tasks: a priority (1 to 4) and whether dates
    /// in the title count.
    pub fn set_defaults(&self, priority: u8, read_dates: bool) {
        self.default_priority.set(priority.clamp(1, 4));
        self.read_dates.set(read_dates);
        self.refresh();
    }

    /// asstd's setting, for the chip of a typed reminder that has gone by.
    pub fn set_default_reminder(&self, default: DefaultReminder) {
        self.default_reminder.set(default);
        self.refresh();
    }

    /// Quick add's "Keep adding" button.
    pub fn show_keep(&self) {
        self.keep.set_visible(true);
    }

    pub fn keeps_adding(&self) -> bool {
        self.keep.is_active()
    }

    /// Show it for a new place: what was chosen for the last one goes.
    /// Unfinished typing (no title, so leaving the card sent nothing) stays,
    /// with the choices made for it.
    pub fn open(&self, target: Target) {
        *self.target.borrow_mut() = target;
        self.today.set(None);
        if !self.holds_draft() {
            self.discard();
        }
        self.refresh();
    }

    /// Throw away what is typed and chosen.
    fn discard(&self) {
        self.clear();
        self.show_waiting();
        self.keep_sent();
    }

    /// With the title and the notes empty, what came back is gone: the next
    /// task is for this view, on the day as it is then.
    fn forget_returned(&self) {
        if !self.holds_draft() && self.returned.take().is_some() {
            *self.chosen.borrow_mut() = Chosen::default();
            self.begun.set(false);
            self.refresh();
            self.keep_sent();
        }
    }

    fn clear(&self) {
        *self.chosen.borrow_mut() = Chosen::default();
        self.returned.take();
        self.entry.set_text("");
        self.notes.buffer().set_text("");
    }

    /// Something is typed that is no task yet.
    pub fn holds_draft(&self) -> bool {
        !self.entry.text().trim().is_empty() || !self.notes_text().trim().is_empty()
    }

    fn notes_text(&self) -> String {
        let buffer = self.notes.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    }

    /// Today, when the day the card adds to is said from it and moves on at
    /// midnight. The window sees to that within a minute; a first letter that
    /// comes sooner has the card do it.
    pub fn moves_with(&self, today: Option<NaiveDate>) {
        self.today.set(today);
    }

    /// The text or the notes changed: a task begun now is for the day as it
    /// is now, and keeps it from here on.
    fn typed(&self) {
        let begun = self.holds_draft();
        if self.begun.replace(begun) || !begun {
            return;
        }
        let now = pickers::now().date_naive();
        let Some(was) = self.today.get().filter(|was| *was != now) else {
            return;
        };
        if let Target::Day(day) = &mut *self.target.borrow_mut() {
            *day += now - was;
        }
        self.today.set(Some(now));
        self.refresh();
    }

    /// Say the card's day and the typed reminder as of now.
    pub fn redate(&self) {
        self.refresh();
    }

    /// Where tasks go when nothing else says, keeping what was typed.
    pub fn set_target(&self, target: Target) {
        *self.target.borrow_mut() = target;
        self.today.set(None);
        self.refresh();
    }

    /// Where the task in the card goes when nothing else says: one that came
    /// back, to where it was first sent.
    fn target(&self) -> Target {
        match &*self.returned.borrow() {
            Some(sent) => sent.target.clone(),
            None => self.target.borrow().clone(),
        }
    }

    /// The keyboard is in the title.
    pub fn has_focus(&self) -> bool {
        self.entry.delegate().is_some_and(|text| text.is_focus())
    }

    pub fn focus(&self) {
        self.entry.grab_focus();
        // Plain grab_focus selects the text, and a draft kept from the
        // last time would be typed over.
        self.entry.set_position(-1);
    }

    /// Lets pickers offer to make a list nothing is named for; `make`
    /// starts it, and `list_made` or `list_failed` answers.
    pub fn on_create_list(&self, make: impl Fn(String) + 'static) {
        *self.on_create.borrow_mut() = Some(Rc::new(make));
    }

    fn make_list(&self, name: String) {
        let Some(make) = self.on_create.borrow().clone() else {
            return;
        };
        *self.making.borrow_mut() = Some(name.clone());
        self.refresh();
        make(name);
    }

    /// The list asked for exists now: the task goes there.
    pub fn list_made(&self, list: &ListView) {
        self.making.borrow_mut().take();
        {
            let mut lists = self.lists.borrow_mut();
            if !lists.iter().any(|l| l.href == list.href) {
                lists.push(list.clone());
            }
        }
        self.chosen.borrow_mut().list = Some(list.href.clone());
        self.refresh();
        if self.add_when_made.take() {
            self.submit();
        }
    }

    pub fn list_failed(&self) {
        self.making.borrow_mut().take();
        self.add_when_made.set(false);
        self.refresh();
    }

    /// Esc: the card closes, and what was typed is added first (in the
    /// window).
    pub fn leave(&self) {
        self.save_draft();
        (self.on_cancel)();
    }

    /// Add the task being typed, if there is one and this card keeps what
    /// is left in it, and those that waited. For leaving the card by any way
    /// but its cancel button.
    pub fn save_draft(&self) -> bool {
        if !self.save_on_leave {
            return false;
        }
        self.leaving.set(true);
        let save = self.submit();
        self.leaving.set(false);
        self.send_waiting();
        save
    }

    /// Send the tasks that waited. Text without a title is none, and waits on.
    pub fn send_waiting(&self) {
        for sent in self.waiting.take() {
            let title = self.read(&sent.spec.text, sent.read_at()).summary;
            if title.is_empty() {
                self.waiting.borrow_mut().push_back(sent);
            } else {
                self.send(sent, true);
            }
        }
    }

    /// The list suggestions are up, and take Enter and Esc.
    pub fn suggesting(&self) -> bool {
        self.suggest.is_visible()
    }

    /// The lists to offer: not the archived ones, but for the one the task is
    /// going to.
    fn pickable(&self) -> Vec<ListView> {
        model::pickable_lists(
            &self.lists.borrow(),
            &self.archived.borrow(),
            self.list_href().as_deref(),
        )
    }

    fn list_href(&self) -> Option<String> {
        let lists = self.lists.borrow();
        self.chosen
            .borrow()
            .list
            .clone()
            .or_else(|| match self.target() {
                Target::List(h) => Some(h),
                _ => None,
            })
            .or_else(|| model::inbox(&lists).map(|l| l.href.clone()))
    }

    fn priority(&self) -> u8 {
        self.chosen
            .borrow()
            .priority
            .or(self.parsed().priority)
            .unwrap_or(self.default_priority.get())
    }

    fn parsed(&self) -> quickadd::Parsed {
        self.read(&self.entry.text(), self.read_at())
    }

    /// The moment the text's dates are from: for one that came back, until its
    /// text is changed, when it was first read.
    fn read_at(&self) -> DateTime<Tz> {
        match &*self.returned.borrow() {
            Some(sent) if sent.spec.text == self.entry.text().trim() => sent.read_at(),
            _ => pickers::now(),
        }
    }

    /// What `text` says. A `#word` finds the lists the suggestions offer
    /// by the start of their name, and the others (`pickable`) only by the
    /// whole of it, so what resolves is what the popover shows.
    fn read(&self, text: &str, at: DateTime<Tz>) -> quickadd::Parsed {
        let offered = self.pickable();
        let lists = self.lists.borrow();
        let names: Vec<String> = lists.iter().map(|l| l.name.clone()).collect();
        let whole_only: Vec<String> = lists
            .iter()
            .filter(|l| !offered.iter().any(|o| o.href == l.href))
            .map(|l| l.name.clone())
            .collect();
        quickadd::parse_scoped(text, at, &names, &whole_only, self.read_dates.get())
    }

    /// The date the task would get, as asstd settles it: a button's, else the
    /// text's, else the day the card adds to.
    fn due(&self, parsed: &quickadd::Parsed) -> Option<When> {
        match (&self.chosen.borrow().schedule, self.target()) {
            (Some(s), _) => s.due.clone().or_else(|| parsed.due.clone()),
            (None, Target::Day(d)) => parsed.due.clone().or(Some(When::Date { date: d })),
            (None, _) => parsed.due.clone(),
        }
    }

    /// The task `parsed` would be stored as: what the buttons say goes before
    /// what the text does.
    fn settled(&self, parsed: &quickadd::Parsed) -> Settled {
        let due = self.due(parsed);
        let chosen = self.chosen.borrow();
        let rrule = chosen
            .schedule
            .as_ref()
            .and_then(|s| s.rrule.clone())
            .or_else(|| parsed.rrule.clone());
        let list = match &chosen.list {
            Some(href) => {
                let lists = self.lists.borrow();
                let list = lists.iter().find(|l| l.href == *href);
                list.map(|l| l.name.clone())
            }
            None => parsed.list.clone(),
        };
        let now = pickers::now();
        let reminder = match &chosen.alarms {
            Some(picked) if picked.is_empty() => "none".to_string(),
            Some(picked) => picked
                .iter()
                .map(|t| model::reminder_words(t, due.as_ref(), now))
                .collect::<Vec<_>>()
                .join(", "),
            None => model::typed_reminder_words(
                &parsed.reminder(
                    due.as_ref(),
                    rrule.is_some(),
                    self.default_reminder.get(),
                    now,
                ),
                due.as_ref(),
                now,
            ),
        };
        Settled {
            priority: chosen.priority.or(parsed.priority),
            due,
            rrule,
            list,
            reminder,
        }
    }

    /// The task as it would be added, for the reminder picker to work from.
    fn draft(&self) -> Task {
        let due = self.due(&self.parsed());
        let chosen = self.chosen.borrow();
        Task {
            uid: String::new(),
            summary: self.entry.text().to_string(),
            description: None,
            status: Status::NeedsAction,
            completed: None,
            priority: 0,
            due,
            rrule: None,
            location_alarms: Vec::new(),
            alarms: chosen
                .alarms
                .iter()
                .flatten()
                .map(|t| asst_core::task::Alarm {
                    trigger: t.clone(),
                    acknowledged: None,
                })
                .collect(),
            parent: None,
            source: None,
            sort_order: None,
            created: None,
            modified: None,
        }
    }

    /// Whether anything is left of the text for a title, once the date, the
    /// list and the priority in it are read out.
    fn has_title(&self) -> bool {
        !self.parsed().summary.is_empty()
    }

    fn parse(&self) {
        let p = self.parsed();
        let titled = !p.summary.is_empty();
        self.add.set_sensitive(titled);
        self.add
            .set_label(if titled { ADD } else { ADD_NEEDS_TITLE });
        self.chips.remove_all();
        let text = self.entry.text();
        for (label, class) in chips(&p, &self.settled(&p), pickers::now()) {
            let chip = gtk::Label::new(Some(&label));
            chip.add_css_class("chip");
            chip.add_css_class(class);
            self.chips.append(&chip);
        }
        self.chips.set_visible(self.chips.first_child().is_some());
        let attrs = pango::AttrList::new();
        for (range, _) in &p.spans {
            if range.end <= text.len() {
                let mut a = pango::AttrColor::new_foreground(0x35 * 257, 0x84 * 257, 0xe4 * 257);
                a.set_start_index(range.start as u32);
                a.set_end_index(range.end as u32);
                attrs.insert(a);
            }
        }
        self.entry.set_attributes(&attrs);
    }

    /// The `#word` at the cursor: where it starts and ends (characters),
    /// and what follows the `#`.
    fn hash_word(&self) -> Option<(i32, i32, String)> {
        let text = self.entry.text();
        let chars: Vec<char> = text.chars().collect();
        let end = usize::try_from(self.entry.position())
            .ok()?
            .min(chars.len());
        let start = chars[..end]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |i| i + 1);
        let word: String = chars[start..end].iter().collect();
        let rest = word.strip_prefix('#')?;
        Some((start as i32, end as i32, rest.to_string()))
    }

    fn suggest_lists(&self) {
        let squash = |s: &str| -> String {
            s.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_lowercase()
        };
        let word = self.hash_word().map(|(_, _, w)| w);
        *self.suggested_for.borrow_mut() = word.clone();
        let lower = word.as_deref().map(str::to_lowercase);
        let offered = self.pickable();
        let lists = self.lists.borrow();
        let matches: Vec<ListView> = match &lower {
            Some(word) => offered
                .iter()
                .filter(|l| l.writable && squash(&l.name).contains(word))
                .filter(|l| squash(&l.name) != *word)
                .take(8)
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        // A word nobody is named for can become a list. Not a number:
        // `#123` is an issue, and `#` alone is nothing yet.
        let new = word.filter(|w| {
            self.on_create.borrow().is_some()
                && !w.is_empty()
                && !w.chars().all(|c| c.is_ascii_digit())
                && !lists.iter().any(|l| squash(&l.name) == w.to_lowercase())
        });
        drop(lists);
        if matches.is_empty() && new.is_none() {
            self.suggest.popdown();
            return;
        }
        self.suggest_rows.remove_all();
        for l in &matches {
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            line.set_margin_top(4);
            line.set_margin_bottom(4);
            line.set_margin_start(6);
            line.set_margin_end(6);
            line.append(&ui::list_mark(l, 14));
            line.append(&ui::label(&l.name, &[]));
            self.suggest_rows.append(&line);
        }
        if let Some(word) = &new {
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            line.set_margin_top(4);
            line.set_margin_bottom(4);
            line.set_margin_start(6);
            line.set_margin_end(6);
            line.append(&gtk::Image::from_icon_name("plus-large-symbolic"));
            line.append(&ui::label(&format!("Create list “{word}”"), &[]));
            self.suggest_rows.append(&line);
        }
        let first = !matches.is_empty();
        *self.suggested.borrow_mut() = matches.into_iter().map(|l| l.name).collect();
        *self.suggest_new.borrow_mut() = new;
        // Existing lists first, the first chosen; "create" waits to be
        // reached for.
        self.suggest_rows.select_row(
            first
                .then(|| self.suggest_rows.row_at_index(0))
                .flatten()
                .as_ref(),
        );
        if !self.suggest.is_visible() && self.entry.is_mapped() {
            self.suggest.popup();
        }
    }

    fn move_suggestion(&self, step: i32) {
        let count =
            (self.suggested.borrow().len() + self.suggest_new.borrow().iter().count()) as i32;
        let next = match self.suggest_rows.selected_row() {
            Some(r) => (r.index() + step).rem_euclid(count.max(1)),
            None if step > 0 => 0,
            None => count - 1,
        };
        self.suggest_rows
            .select_row(self.suggest_rows.row_at_index(next).as_ref());
    }

    /// Put the chosen list's name in place of the `#word`.
    fn take_suggestion(&self) {
        let index = self.suggest_rows.selected_row().map_or(0, |r| r.index());
        let existing = self.suggested.borrow().get(index as usize).cloned();
        let new = match existing {
            Some(_) => None,
            None => self.suggest_new.borrow().clone(),
        };
        self.suggest.popdown();
        let name = match (existing, new) {
            (Some(name), _) => name,
            (None, Some(word)) => {
                self.make_list(word.clone());
                word
            }
            (None, None) => return,
        };
        let Some((start, end, _)) = self.hash_word() else {
            return;
        };
        let word: String = name.chars().filter(|c| !c.is_whitespace()).collect();
        self.entry.delete_text(start, end);
        let mut at = start;
        self.entry.insert_text(&format!("#{word} "), &mut at);
        self.entry.set_position(at);
    }

    fn refresh(&self) {
        let now = pickers::now();
        let chosen = self.chosen.borrow();
        let date = match (&chosen.schedule, self.target()) {
            (
                Some(Schedule {
                    due: Some(d),
                    rrule,
                }),
                _,
            ) => {
                let mut s = capitalize(&fmt::due_label(d, now));
                if rrule.is_some() {
                    s.push_str(" ↻");
                }
                s
            }
            (Some(_), _) => "No date".into(),
            (None, Target::Day(d)) => capitalize(&fmt::due_label(&When::Date { date: d }, now)),
            (None, _) => "Date".into(),
        };
        self.date_label.set_text(&date);
        let alarms = chosen.alarms.as_ref().map_or(0, Vec::len);
        self.reminder_dot.set_visible(alarms > 0);
        drop(chosen);
        for level in 1..=4 {
            self.priority_icon
                .remove_css_class(&format!("priority-{level}-icon"));
        }
        let level = self.priority();
        if level < 4 {
            self.priority_icon
                .add_css_class(&format!("priority-{level}-icon"));
        }
        let href = self.list_href();
        let lists = self.lists.borrow();
        let list = href
            .as_deref()
            .and_then(|h| lists.iter().find(|l| l.href == h));
        let making = self.making.borrow();
        self.list_label.set_text(
            making
                .as_deref()
                .or(list.map(|l| l.name.as_str()))
                .unwrap_or("Inbox"),
        );
        ui::clear(&self.list_ring);
        self.list_ring.append(&ui::list_mark_of(list, 14));
        // The chips say what a typed reminder means for the date chosen.
        self.parse();
    }

    /// Add what is typed. `false` when there was nothing to add: no title,
    /// and then the text stays where it is.
    pub fn submit(&self) -> bool {
        if !self.has_title() {
            return false;
        }
        if self.making.borrow().is_some() {
            // The list this task is going to doesn't exist yet.
            self.add_when_made.set(true);
            return true;
        }
        self.suggest.popdown();
        self.send(self.typed_task(), self.leaving.get());
        self.entry.set_text("");
        self.notes.buffer().set_text("");
        {
            let mut chosen = self.chosen.borrow_mut();
            chosen.schedule = None;
            chosen.alarms = None;
        }
        self.refresh();
        self.focus();
        true
    }

    /// What is typed and chosen, as it would be sent.
    fn typed_task(&self) -> Sent {
        let parsed = self.parsed();
        let text = self.entry.text().trim().to_string();
        let chosen = self.chosen.borrow().clone();
        let target = self.target();
        let notes = self.notes_text().trim_end().to_string();
        let mut spec = AddSpec {
            text,
            parse: true,
            keep_dates: !self.read_dates.get(),
            description: Some(notes).filter(|n| !n.trim().is_empty()),
            alarms: chosen.alarms.clone(),
            ..AddSpec::default()
        };
        // The text's own date too: asstd reads the text when it gets it, which
        // may be another day.
        spec.due = self.due(&parsed);
        spec.rrule = chosen.schedule.as_ref().and_then(|s| s.rrule.clone());
        spec.priority = chosen.priority.or_else(|| {
            let default = self.default_priority.get();
            (parsed.priority.is_none() && default < 4).then_some(default)
        });
        // Without a list in the text the task goes where this card says: the
        // daemon reads `#word` too and knows no archived lists, so it would
        // file a word that was declined here into one.
        spec.list = chosen
            .list
            .clone()
            .or_else(|| parsed.list.is_none().then(|| self.list_href()).flatten());
        spec.source = Some(source_for(
            &spec,
            self.returned.borrow().as_ref().map(|sent| &sent.spec),
        ));
        let read_at = self.read_at();
        Sent {
            spec,
            chosen,
            target,
            read_at: read_at.to_utc(),
            zone: read_at.timezone().name().to_string(),
        }
    }
}

/// The source to send `spec` with. asstd may have stored a task that came back
/// and ended before it said so: sent again as it was, it keeps its source, and
/// asstd adds no second one. A changed one gets its own, since asstd would
/// find the first by the source and drop the change.
fn source_for(spec: &AddSpec, returned: Option<&AddSpec>) -> String {
    returned
        .filter(|r| {
            let as_sent = AddSpec {
                source: r.source.clone(),
                ..spec.clone()
            };
            as_sent == **r
        })
        .and_then(|r| r.source.clone())
        .unwrap_or_else(local_source)
}

/// What a task would be stored with, for the chips.
struct Settled {
    due: Option<When>,
    rrule: Option<String>,
    list: Option<String>,
    priority: Option<u8>,
    /// In words; only shown for a reminder typed.
    reminder: String,
}

/// A small label for each thing the parser understood, saying what the task
/// gets for it.
fn chips(p: &quickadd::Parsed, task: &Settled, now: DateTime<Tz>) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    for (_, kind) in &p.spans {
        match kind {
            Kind::List => {
                if let Some(l) = &task.list {
                    out.push((format!("#{l}"), "list"));
                }
            }
            Kind::Priority => {
                if let Some(level) = task.priority {
                    out.push((
                        format!("p{level}"),
                        if level == 1 { "p1" } else { "priority" },
                    ));
                }
            }
            Kind::Date => {
                if let Some(d) = &task.due {
                    out.push((fmt::due_label(d, now), "due"));
                }
            }
            Kind::Repeat => {
                if let (Some(r), Some(d)) = (&task.rrule, &task.due) {
                    out.push((
                        format!("↻ {}", fmt::repeat_label(r, Some(d), now.timezone())),
                        "repeat",
                    ));
                    out.push((format!("from {}", fmt::due_label(d, now)), "due"));
                }
            }
            Kind::Alarm => out.push((format!("⏰ {}", task.reminder), "alarm")),
        }
    }
    out
}

/// Enter in the notes calls `add` instead of starting a line; Shift+Enter
/// still does. The newline is stopped where it is inserted, after the input
/// method has had the key, so Enter that only confirms a composition adds
/// nothing.
fn notes_enter(view: &gtk::TextView, add: impl Fn() + 'static) {
    let plain = Rc::new(Cell::new(false));
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let plain = plain.clone();
        keys.connect_key_pressed(move |_, key, _, state| {
            let held = state.intersects(
                gdk::ModifierType::SHIFT_MASK
                    | gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK,
            );
            if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter) && !held {
                plain.set(true);
                // The insert, if the key makes one, is within this event.
                let plain = plain.clone();
                glib::idle_add_local_once(move || plain.set(false));
            }
            glib::Propagation::Proceed
        });
    }
    view.add_controller(keys);
    let add = Rc::new(add);
    view.buffer().connect_insert_text(move |b, _, text| {
        if text == "\n" && plain.replace(false) {
            b.stop_signal_emission_by_name("insert-text");
            let add = add.clone();
            glib::idle_add_local_once(move || add());
        }
    });
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    /// #76: a button's date, repeat, list, priority or reminder is what is
    /// stored, over the text's.
    #[test]
    fn the_chips_say_what_the_task_gets_and_not_what_the_text_says() {
        let ny: Tz = "America/New_York".parse().unwrap();
        let now = ny.with_ymd_and_hms(2026, 9, 14, 10, 0, 0).unwrap();
        let text = "x every day !9am #errands p1";
        let p = quickadd::parse(text, now, &["Errands".to_string()]);
        let friday = NaiveDate::from_ymd_opt(2026, 9, 18).unwrap();
        let task = Settled {
            due: Some(When::Date { date: friday }),
            rrule: Some("FREQ=WEEKLY".into()),
            list: Some("Work".into()),
            priority: Some(3),
            reminder: "1 day before".into(),
        };
        let said: Vec<String> = chips(&p, &task, now).into_iter().map(|c| c.0).collect();
        let want = ["↻ weekly", "from Fri", "⏰ 1 day before", "#Work", "p3"];
        assert_eq!(said, want);
        let p = quickadd::parse("x tomorrow", now, &[]);
        assert_eq!(chips(&p, &task, now), [("Fri".to_string(), "due")]);
    }

    /// #86: asstd keeps one task for a source.
    #[test]
    fn a_task_sent_again_keeps_its_source_unless_it_was_changed() {
        let milk = AddSpec {
            text: "Milk".into(),
            ..AddSpec::default()
        };
        let sent = AddSpec {
            source: Some(source_for(&milk, None)),
            ..milk.clone()
        };
        assert_eq!(Some(source_for(&milk, Some(&sent))), sent.source);
        let oat = AddSpec {
            text: "Oat milk".into(),
            ..milk.clone()
        };
        let noted = AddSpec {
            description: Some("two".into()),
            ..milk.clone()
        };
        for changed in [oat, noted] {
            assert_ne!(Some(source_for(&changed, Some(&sent))), sent.source);
        }
        assert_ne!(source_for(&milk, None), source_for(&milk, None));
    }
}
