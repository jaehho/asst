//! A task opened in place: its row grows into a card
//! with the title to edit, notes under it, and a bar of buttons for the
//! date, list, priority and reminders. There is one editor, and each rebuild
//! of the view moves it into the open task's row, so what is being typed
//! survives. Typing saves after a pause; buttons save as you pick. It starts
//! out the size of the row it replaces, then grows (`expand`), and shrinks
//! back before the row returns (`collapse`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use asst_core::api::{Change, ListView, TaskView};
use asst_core::fmt;
use asst_core::nominatim::Place;
use asst_core::store::TextField;
use asst_core::task::{Task, priority_level};
use relm4::gtk::prelude::*;
use relm4::gtk::{self, gdk, glib, pango};

use crate::model::{self, capitalize};
use crate::motion;
use crate::pickers;
use crate::row::date_picker;
use crate::ui::{self, Item};
use crate::window::{Msg, Then, Tx};

pub struct Editor {
    pub root: gtk::Box,
    /// The notes and the buttons, under the title.
    details: gtk::Revealer,
    /// Counts openings, so a grow still waiting for its frame doesn't undo
    /// a close that came first.
    opened: Rc<Cell<u64>>,
    tx: Tx,
    task: RefCell<Option<TaskView>>,
    lists: RefCell<Vec<ListView>>,
    sunday_first: Cell<bool>,
    check: gtk::CheckButton,
    title: Field,
    notes: Field,
    date: gtk::MenuButton,
    date_icon: gtk::Image,
    date_label: gtk::Label,
    date_clear: gtk::Revealer,
    list: gtk::MenuButton,
    list_ring: gtk::Box,
    list_label: gtk::Label,
    priority: gtk::MenuButton,
    priority_icon: gtk::Image,
    reminders: gtk::MenuButton,
    reminder_dot: gtk::Widget,
    menu: gtk::MenuButton,
    /// Start work on the task's GitHub issue; shown for a paired task.
    work: gtk::Button,
    /// The paired issue's number, at the end of the title line (#18).
    issue: gtk::Label,
    /// The place picker's shared state: its results list, and the places
    /// found so far.
    place_results: pickers::PlaceSlot,
    places: Rc<RefCell<Vec<Place>>>,
    /// Setting fields from the task, not the user changing them.
    loading: Cell<bool>,
    /// Typed edits asstd has not answered yet.
    sending: Cell<usize>,
    /// An input method is composing in the title or the notes.
    composing: Cell<bool>,
}

/// Text typed in the open card, on its way to asstd.
#[derive(Debug, Clone)]
pub struct TypedEdit {
    pub href: String,
    /// What asstd finds the task by: a move to another list, here or on the
    /// phone, changes the href.
    pub uid: String,
    pub change: Change,
    /// What the field came to say elsewhere meanwhile, which this replaces.
    pub other: Option<Change>,
}

impl TypedEdit {
    pub fn text(&self) -> String {
        words_in(&self.change)
    }

    pub fn field(&self) -> TextField {
        match self.change.summary {
            Some(_) => TextField::Title,
            None => TextField::Notes,
        }
    }

    /// The edit that puts back what this one replaced.
    pub fn back(&self) -> Option<TypedEdit> {
        Some(TypedEdit {
            change: self.other.clone()?,
            other: None,
            ..self.clone()
        })
    }
}

/// The text a typed change saves.
fn words_in(change: &Change) -> String {
    (change.summary.clone())
        .or_else(|| change.description.clone().flatten())
        .unwrap_or_default()
}

/// A typed change put into a copy of its task.
pub fn put_typed(t: &mut Task, change: &Change) {
    if let Some(s) = &change.summary {
        t.summary = s.clone();
    }
    if let Some(d) = &change.description {
        t.description = d.clone();
    }
}

/// What a field is about to do with its text.
#[derive(Debug, PartialEq)]
enum ToSend {
    Nothing,
    Text,
    /// The task's text is no longer what the typing started from.
    Over,
}

/// Whether `text` needs sending: typed on top of `start`, for a task that
/// says `now` (none when that is not known).
fn send(text: &str, start: &str, now: Option<&str>) -> ToSend {
    match now {
        _ if text == start => ToSend::Nothing,
        Some(now) if now == text => ToSend::Nothing,
        Some(now) if now != start => ToSend::Over,
        _ => ToSend::Text,
    }
}

/// The title or the notes.
struct Field {
    view: gtk::TextView,
    timer: RefCell<Option<glib::SourceId>>,
    /// How long after the last key it is saved.
    pause: Duration,
    /// Its text as it is saved.
    words: fn(&str) -> String,
    of: fn(&Task) -> String,
    change: fn(String) -> Change,
    /// Whether it may be saved empty.
    optional: bool,
    /// Typed here and not in the task yet, so nothing may load over it.
    typed: Cell<bool>,
    /// The saved words that what is typed started from.
    start: RefCell<String>,
    /// The words last sent, until asstd answers.
    sent: RefCell<Option<String>>,
    /// asstd refused this text, and the task was not read since: the window's
    /// copy has the text in it, so what asstd has is not known.
    refused: Cell<bool>,
    /// Refused text went again once. After that it waits for Enter, more
    /// typing or the card closing.
    again: Cell<bool>,
}

impl Field {
    fn title(view: gtk::TextView) -> Field {
        Field {
            view,
            timer: RefCell::default(),
            pause: Duration::from_millis(800),
            words: title_words,
            of: |t| title_words(&t.summary),
            change: |s| Change {
                summary: Some(s),
                ..Change::default()
            },
            optional: false,
            typed: Cell::default(),
            start: RefCell::default(),
            sent: RefCell::default(),
            refused: Cell::default(),
            again: Cell::default(),
        }
    }

    fn notes(view: gtk::TextView) -> Field {
        Field {
            pause: Duration::from_millis(1000),
            words: notes_words,
            of: |t| notes_words(t.description.as_deref().unwrap_or("")),
            change: |s| Change {
                description: Some(Some(s).filter(|s| !s.is_empty())),
                ..Change::default()
            },
            optional: true,
            ..Field::title(view)
        }
    }

    fn saved(&self) -> String {
        (self.words)(&text_of(&self.view))
    }

    fn stop_timer(&self) {
        if let Some(id) = self.timer.take() {
            id.remove();
        }
    }

    fn started_from(&self, words: String) {
        self.typed.set(false);
        *self.start.borrow_mut() = words;
        *self.sent.borrow_mut() = None;
        self.refused.set(false);
        self.again.set(false);
    }

    /// What was typed, once, as the change to send.
    fn edit(&self, t: &TaskView) -> Option<TypedEdit> {
        self.stop_timer();
        let text = self.saved();
        if !self.typed.get() || (text.is_empty() && !self.optional) {
            return None;
        }
        let now = (self.of)(&t.task);
        let start = (self.sent.borrow().clone()).unwrap_or_else(|| self.start.borrow().clone());
        let known = !self.refused.get();
        let send = send(&text, &start, known.then_some(now.as_str()));
        self.typed.set(false);
        if send == ToSend::Nothing {
            return None;
        }
        *self.sent.borrow_mut() = Some(text.clone());
        Some(TypedEdit {
            href: t.href.clone(),
            uid: t.task.uid.clone(),
            change: (self.change)(text),
            other: (send == ToSend::Over).then(|| (self.change)(now)),
        })
    }

    fn answered(&self, change: &Change, taken: bool) {
        let words = words_in(change);
        let typed_here = self.sent.borrow().is_some();
        // Else later text is still on its way.
        if self.sent.borrow().as_ref() == Some(&words) {
            *self.sent.borrow_mut() = None;
            // Text refused just before may have marked it.
            if taken && self.saved() == words {
                self.typed.set(false);
            }
        }
        if taken {
            // The words of "Use the Other" are not in the field while an
            // input method holds it.
            if typed_here {
                *self.start.borrow_mut() = words;
            }
            self.again.set(false);
        } else {
            self.typed.set(true);
        }
        self.refused.set(!taken);
    }
}

const FIELDS: [fn(&Editor) -> &Field; 2] = [|e| &e.title, |e| &e.notes];

fn text_of(view: &gtk::TextView) -> String {
    let b = view.buffer();
    b.text(&b.start_iter(), &b.end_iter(), false).to_string()
}

/// A title as it is saved: one line, with no space around it.
fn title_words(text: &str) -> String {
    text.replace('\n', " ").trim().to_string()
}

/// Notes as they are saved.
fn notes_words(text: &str) -> String {
    text.trim_end().to_string()
}

/// Where the character offset `at` in `old` is once the text is `new`: by the
/// text around it that both have.
fn offset_in(old: &str, new: &str, at: i32) -> i32 {
    let old: Vec<char> = old.chars().collect();
    let new: Vec<char> = new.chars().collect();
    let before = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let after = (old[before..].iter().rev())
        .zip(new[before..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let at = (at.max(0) as usize).min(old.len());
    let moved = if at <= before {
        at
    } else if at >= old.len() - after {
        at + new.len() - old.len()
    } else {
        at.min(new.len() - after)
    };
    moved as i32
}

/// A flat icon button with a dot for "this has a value".
fn dotted(icon: &str, tooltip: &str) -> (gtk::MenuButton, gtk::Overlay, gtk::Widget) {
    let button = gtk::MenuButton::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .build();
    button.add_css_class("flat");
    let dot = gtk::Box::builder()
        .halign(gtk::Align::End)
        .valign(gtk::Align::Start)
        .can_target(false)
        .visible(false)
        .build();
    dot.add_css_class("indicator");
    let overlay = gtk::Overlay::builder().child(&button).build();
    overlay.add_overlay(&dot);
    (button, overlay, dot.upcast())
}

impl Editor {
    pub fn new(tx: Tx) -> Rc<Editor> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("task-editor");

        let top = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let check = gtk::CheckButton::builder()
            .valign(gtk::Align::Start)
            .build();
        check.add_css_class("task-check");
        check.add_css_class("editor-check");
        top.append(&check);
        let title = ui::text_view("Task name");
        title.add_css_class("editor-title");
        top.append(&title);
        let issue = gtk::Label::builder().valign(gtk::Align::Start).build();
        issue.add_css_class("caption");
        issue.add_css_class("dim-label");
        issue.add_css_class("editor-issue");
        issue.set_visible(false);
        top.append(&issue);
        let collapse = gtk::Button::from_icon_name("go-up-symbolic");
        collapse.add_css_class("flat");
        collapse.add_css_class("editor-collapse");
        collapse.set_valign(gtk::Align::Start);
        ui::tip(&collapse, "Close", "Esc");
        top.append(&collapse);
        root.append(&top);

        let below = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let details = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(motion::ROW_MS)
            .child(&below)
            .build();
        root.append(&details);

        let notes = ui::text_view("Notes");
        notes.add_css_class("editor-notes");
        crate::notes::enhance(&notes);
        below.append(&notes);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        actions.add_css_class("editor-actions");

        let date_icon = gtk::Image::from_icon_name("month-symbolic");
        // When narrow, the list's name gives way before the date does.
        let date_label = gtk::Label::builder()
            .label("Date")
            .width_chars(9)
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let date_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        date_content.append(&date_icon);
        date_content.append(&date_label);
        let date = gtk::MenuButton::builder().child(&date_content).build();
        date.add_css_class("flat");
        date.set_tooltip_text(Some("Date"));
        let clear = gtk::Button::from_icon_name("cross-large-circle-filled-symbolic");
        clear.add_css_class("flat");
        clear.add_css_class("circular");
        clear.add_css_class("editor-clear");
        clear.set_valign(gtk::Align::Center);
        clear.set_tooltip_text(Some("Remove the date"));
        // Sliding, so it takes no room until it shows.
        let date_clear = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideRight)
            .child(&clear)
            .build();
        let date_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        date_box.append(&date);
        date_box.append(&date_clear);
        actions.append(&date_box);

        let list_ring = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let list_label = gtk::Label::builder()
            .max_width_chars(18)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let list_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        list_content.append(&list_ring);
        list_content.append(&list_label);
        let list = gtk::MenuButton::builder().child(&list_content).build();
        list.add_css_class("flat");
        list.set_tooltip_text(Some("Move to a list"));

        let right = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        right.set_hexpand(true);
        right.set_halign(gtk::Align::End);
        let work = gtk::Button::from_icon_name("go-next-symbolic");
        work.add_css_class("flat");
        work.set_visible(false);
        right.append(&work);
        right.append(&list);
        let priority_icon = gtk::Image::from_icon_name("flag-outline-thick-symbolic");
        let priority = gtk::MenuButton::builder()
            .child(&priority_icon)
            .tooltip_text("Priority")
            .build();
        priority.add_css_class("flat");
        right.append(&priority);
        let (reminders, reminder_box, reminder_dot) = dotted("alarm-symbolic", "Reminders");
        right.append(&reminder_box);
        let menu = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("More")
            .build();
        menu.add_css_class("flat");
        right.append(&menu);
        actions.append(&right);
        below.append(&actions);

        let e = Rc::new(Editor {
            root,
            details,
            opened: Rc::default(),
            tx,
            task: RefCell::default(),
            lists: RefCell::default(),
            sunday_first: Cell::new(false),
            check,
            title: Field::title(title),
            notes: Field::notes(notes),
            date,
            date_icon,
            date_label,
            date_clear,
            list,
            list_ring,
            list_label,
            priority,
            priority_icon,
            reminders,
            reminder_dot,
            menu,
            work,
            issue,
            place_results: Rc::default(),
            places: Rc::default(),
            loading: Cell::new(false),
            sending: Cell::default(),
            composing: Cell::default(),
        });
        e.connect(&collapse, &clear, &date_box);
        e
    }

    /// Something for a closure to reach the editor by, without keeping it.
    fn with(self: &Rc<Self>, f: impl Fn(&Rc<Editor>) + 'static) -> impl Fn() + 'static {
        let weak = Rc::downgrade(self);
        move || {
            if let Some(e) = weak.upgrade() {
                f(&e);
            }
        }
    }

    fn connect(self: &Rc<Self>, collapse: &gtk::Button, clear: &gtk::Button, date_box: &gtk::Box) {
        {
            let close = self.with(|e| e.tx.emit(Msg::CloseEditor));
            collapse.connect_clicked(move |_| close());
        }
        {
            let weak = Rc::downgrade(self);
            self.check.connect_toggled(move |c| {
                if let Some(e) = weak.upgrade()
                    && !e.loading.get()
                    && let Some(href) = e.href()
                {
                    e.tx.emit(Msg::Check(href, c.is_active()));
                }
            });
        }

        {
            let weak = Rc::downgrade(self);
            self.work.connect_clicked(move |_| {
                if let Some(e) = weak.upgrade()
                    && let Some(href) = e.href()
                {
                    e.tx.emit(Msg::StartWork(href));
                }
            });
        }

        // Each field is saved a moment after typing in it stops.
        for field in FIELDS {
            let schedule = self.with(move |e| {
                if !e.loading.get() {
                    field(e).typed.set(true);
                    e.schedule(field);
                }
            });
            field(self)
                .view
                .buffer()
                .connect_changed(move |_| schedule());
        }
        // The title: Enter saves and closes, Tab goes on to the notes.
        {
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, state| {
                let Some(e) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                match key {
                    gdk::Key::Return | gdk::Key::KP_Enter => {
                        e.save(&e.title);
                        e.tx.emit(Msg::CloseEditor);
                    }
                    gdk::Key::Tab if !state.contains(gdk::ModifierType::SHIFT_MASK) => {
                        e.notes.view.grab_focus();
                    }
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            });
            self.title.view.add_controller(keys);
        }
        {
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, state| {
                let Some(e) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                match key {
                    // Shift+Tab reads as ISO_Left_Tab.
                    gdk::Key::ISO_Left_Tab => e.focus(),
                    // Enter is a new line here; Ctrl+Enter is done.
                    gdk::Key::Return | gdk::Key::KP_Enter
                        if state.contains(gdk::ModifierType::CONTROL_MASK) =>
                    {
                        // Closing sends what is typed.
                        e.tx.emit(Msg::CloseEditor);
                    }
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            });
            self.notes.view.add_controller(keys);
        }
        {
            // The pickers, from the keyboard.
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, state| {
                let Some(e) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if !state.contains(gdk::ModifierType::CONTROL_MASK) || !e.date.is_sensitive() {
                    return glib::Propagation::Proceed;
                }
                match key {
                    gdk::Key::d => e.date.popup(),
                    gdk::Key::r => e.reminders.popup(),
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            });
            self.root.add_controller(keys);
        }
        // The view holds off rebuilding while a field is typed in; leaving
        // one lets it catch up.
        for view in [&self.title.view, &self.notes.view] {
            let focus = gtk::EventControllerFocus::new();
            // A composition ends with the keyboard's stay in the field, which
            // an input method need not say.
            let leave = self.with(|e| {
                e.composing.set(false);
                e.tx.emit(Msg::Resume);
            });
            focus.connect_leave(move |_| leave());
            view.add_controller(focus);

            // What arrived during a composition goes in once it is over,
            // after the event that ended it: its text can still be on the
            // way to the buffer.
            let load = Rc::new(self.with(|e| e.load_text()));
            let weak = Rc::downgrade(self);
            view.connect_preedit_changed(move |_, composed| {
                let Some(e) = weak.upgrade() else { return };
                e.composing.set(!composed.is_empty());
                if composed.is_empty() {
                    let load = load.clone();
                    glib::idle_add_local_once(move || load());
                }
            });
        }

        {
            let clear_date = self.with(|e| {
                if let Some(t) = e.task.borrow().clone() {
                    e.tx.emit(Msg::Edit(
                        t.href.clone(),
                        Box::new(Change {
                            due: Some(None),
                            rrule: Some(None),
                            ..Change::default()
                        }),
                    ));
                }
            });
            clear.connect_clicked(move |_| clear_date());
        }
        {
            // The clear button shows while the pointer is over the date.
            let motion = gtk::EventControllerMotion::new();
            let enter = self.with(|e| {
                let dated = e
                    .task
                    .borrow()
                    .as_ref()
                    .is_some_and(|t| t.task.due.is_some());
                e.date_clear
                    .set_reveal_child(dated && e.date.is_sensitive());
            });
            motion.connect_enter(move |_, _, _| enter());
            let leave = self.with(|e| e.date_clear.set_reveal_child(false));
            motion.connect_leave(move |_| leave());
            date_box.add_controller(motion);
        }

        // Each button opens a fresh picker, seeded with the task as it is.
        {
            let weak = Rc::downgrade(self);
            self.date.set_create_popup_func(move |mb| {
                let Some(e) = weak.upgrade() else { return };
                let Some(t) = e.task.borrow().clone() else {
                    return;
                };
                mb.set_popover(Some(&date_picker(&t, e.sunday_first.get(), &e.tx)));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.list.set_create_popup_func(move |mb| {
                let Some(e) = weak.upgrade() else { return };
                let Some(t) = e.task.borrow().clone() else {
                    return;
                };
                let tx = e.tx.clone();
                let lists = e.lists.borrow().clone();
                let make = {
                    let (tx, href) = (tx.clone(), t.href.clone());
                    Rc::new(move |name| tx.emit(Msg::MakeList(name, Then::Move(href.clone()))))
                        as crate::addcard::MakeList
                };
                mb.set_popover(Some(&pickers::list_popover_with(
                    &lists,
                    Some(&t.list),
                    move |to| tx.emit(Msg::Move(t.href.clone(), to)),
                    Some(make),
                )));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.priority.set_create_popup_func(move |mb| {
                let Some(e) = weak.upgrade() else { return };
                let Some(t) = e.task.borrow().clone() else {
                    return;
                };
                let tx = e.tx.clone();
                mb.set_popover(Some(&pickers::priority_popover(
                    priority_level(t.task.priority),
                    move |level| {
                        tx.emit(Msg::Edit(
                            t.href.clone(),
                            Box::new(Change {
                                priority: Some(level),
                                ..Change::default()
                            }),
                        ))
                    },
                )));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.reminders.set_create_popup_func(move |mb| {
                let Some(e) = weak.upgrade() else { return };
                let Some(t) = e.task.borrow().clone() else {
                    return;
                };
                let tx = e.tx.clone();
                let href = t.href.clone();
                mb.set_popover(Some(&pickers::reminder_popover(
                    &t.task,
                    {
                        let tx = tx.clone();
                        move |alarms, location_alarms| {
                            tx.emit(Msg::Edit(
                                href.clone(),
                                Box::new(Change {
                                    alarms,
                                    location_alarms,
                                    ..Change::default()
                                }),
                            ))
                        }
                    },
                    Some(pickers::PlaceSearch {
                        search: {
                            let tx = tx.clone();
                            Rc::new(move |query: String| tx.emit(Msg::PlaceSearch(query)))
                        },
                        results: e.place_results.clone(),
                        places: e.places.clone(),
                    }),
                )));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.menu.set_create_popup_func(move |mb| {
                let Some(e) = weak.upgrade() else { return };
                let Some(t) = e.task.borrow().clone() else {
                    return;
                };
                mb.set_popover(Some(&e.task_menu(&t)));
            });
        }
    }

    /// Where it came from, duplicate, copy, save, delete, and when it was
    /// made and changed.
    fn task_menu(&self, t: &TaskView) -> gtk::Popover {
        let tx = self.tx.clone();
        let mut items: Vec<gtk::Widget> = Vec::new();
        if let Some(issue) = &t.issue {
            let (tx2, h) = (tx.clone(), t.href.clone());
            items.push(
                Item::new(
                    Some("go-next-symbolic"),
                    &format!("Start work on #{}…", issue.number),
                )
                .build(move || tx2.emit(Msg::StartWork(h.clone())))
                .upcast(),
            );
            let (tx2, url) = (tx.clone(), issue.url.clone());
            items.push(
                Item::new(
                    Some("external-link-symbolic"),
                    &format!("Open #{} on GitHub", issue.number),
                )
                .build(move || tx2.emit(Msg::OpenUrl(url.clone())))
                .upcast(),
            );
        }
        if let Some(repo) = &t.kept_off {
            items.push(crate::row::publish_item(repo, &t.href, &tx));
        }
        if !items.is_empty() {
            items.push(ui::separator());
        }
        items.extend::<Vec<gtk::Widget>>(vec![
            {
                let (tx, h) = (tx.clone(), t.href.clone());
                Item::new(Some("tabs-stack-symbolic"), "Duplicate")
                    .build(move || tx.emit(Msg::Duplicate(h.clone())))
                    .upcast()
            },
            {
                let (tx, h) = (tx.clone(), t.href.clone());
                Item::new(Some("clipboard-symbolic"), "Copy to clipboard")
                    .build(move || tx.emit(Msg::Copy(h.clone())))
                    .upcast()
            },
            {
                let (tx, h) = (tx.clone(), t.href.clone());
                Item::new(Some("folder-download-symbolic"), "Save as .ics…")
                    .build(move || tx.emit(Msg::SaveIcs(h.clone())))
                    .upcast()
            },
            ui::separator(),
            {
                let (tx, h) = (tx.clone(), t.href.clone());
                Item::new(Some("user-trash-symbolic"), "Delete task")
                    .secondary("dd")
                    .danger()
                    .build(move || tx.emit(Msg::Delete(h.clone())))
                    .upcast()
            },
        ]);
        let info = history(t);
        if !info.is_empty() {
            items.push(ui::separator());
            let label = ui::label(&info, &["caption", "dim-label", "menu-info"]);
            label.set_wrap(true);
            label.set_ellipsize(pango::EllipsizeMode::None);
            items.push(label.upcast());
        }
        ui::menu(&items)
    }

    pub fn href(&self) -> Option<String> {
        self.task.borrow().as_ref().map(|t| t.href.clone())
    }

    /// Whether the keyboard is in the title or the notes.
    pub fn typing(&self) -> bool {
        let focus = self.root.root().and_then(|r| r.focus());
        focus.is_some_and(|f| {
            f == *self.title.view.upcast_ref::<gtk::Widget>()
                || f == *self.notes.view.upcast_ref::<gtk::Widget>()
        })
    }

    /// Row-sized, at once: ready to be moved into the next task's row and
    /// grow there.
    pub fn fold(&self) {
        self.opened.set(self.opened.get() + 1);
        self.root.remove_css_class("expanded");
        self.details.set_transition_duration(0);
        self.details.set_reveal_child(false);
        self.details.set_transition_duration(motion::ROW_MS);
    }

    /// Grow into the card, once the row-sized editor has been drawn.
    pub fn expand(&self) {
        let opened = self.opened.get();
        let (root, details) = (self.root.clone(), self.details.clone());
        let now = self.opened.clone();
        motion::after_frame(&self.root, move || {
            if now.get() == opened {
                root.add_css_class("expanded");
                details.set_reveal_child(true);
            }
        });
    }

    /// Shrink back to the row's size. How long that takes, before the row
    /// can take the editor's place.
    pub fn collapse(&self) -> Duration {
        self.opened.set(self.opened.get() + 1);
        let shown = self.root.is_mapped() && self.root.has_css_class("expanded");
        self.root.remove_css_class("expanded");
        self.details.set_reveal_child(false);
        if shown {
            motion::lasts(motion::ROW_MS)
        } else {
            Duration::ZERO
        }
    }

    /// The title, with the cursor after the text.
    pub fn focus(&self) {
        let buffer = self.title.view.buffer();
        buffer.place_cursor(&buffer.end_iter());
        self.title.view.grab_focus();
    }

    fn schedule(self: &Rc<Self>, field: fn(&Editor) -> &Field) {
        let f = field(self);
        f.stop_timer();
        let weak = Rc::downgrade(self);
        *f.timer.borrow_mut() = Some(glib::timeout_add_local_once(f.pause, move || {
            if let Some(e) = weak.upgrade() {
                field(&e).timer.take();
                e.save(field(&e));
            }
        }));
    }

    /// Send what was typed in a field; with nothing to send, it takes what
    /// changed elsewhere meanwhile.
    fn save(&self, field: &Field) {
        match self.edit(field) {
            Some(edit) => self.tx.emit(Msg::Typed(Box::new(edit))),
            None => self.load_text(),
        }
    }

    fn edit(&self, field: &Field) -> Option<TypedEdit> {
        let t = self.task.borrow().clone()?;
        let edit = field.edit(&t)?;
        self.sending.set(self.sending.get() + 1);
        self.remember(&edit.change);
        Some(edit)
    }

    /// Note an edit on the shown copy, before the daemon's answer arrives.
    fn remember(&self, change: &Change) {
        if let Some(t) = self.task.borrow_mut().as_mut() {
            put_typed(&mut t.task, change);
        }
    }

    /// The field a typed change is for.
    fn field(&self, change: &Change) -> &Field {
        if change.summary.is_some() {
            &self.title
        } else {
            &self.notes
        }
    }

    /// Whether typed text is on its way: a copy of the tasks that arrives
    /// now can be from before it.
    pub fn sending(&self) -> bool {
        self.sending.get() > 0
    }

    /// asstd's answer to a typed edit, and whether its task is still open
    /// here. Text it refused then stays in the field.
    pub fn answered(&self, edit: &TypedEdit, taken: bool) -> bool {
        self.sending.set(self.sending.get().saturating_sub(1));
        let here = self.href().as_ref() == Some(&edit.href);
        if here {
            self.field(&edit.change).answered(&edit.change, taken);
        }
        here
    }

    /// The tasks were read, the open one as `t` unless it is gone: text
    /// refused before goes again, once.
    pub fn read(&self, t: Option<&TaskView>) {
        if let Some(t) = t {
            *self.task.borrow_mut() = Some(t.clone());
        }
        for field in [&self.title, &self.notes] {
            if field.refused.get() {
                field.refused.set(t.is_none());
                if !field.again.replace(true) {
                    self.save(field);
                }
            }
        }
    }

    /// The words of `edit` in place of what is typed, about to be sent. The
    /// edit that puts back what they replace: the open card's text, saved or
    /// not, or what `task` says.
    pub fn take(&self, edit: &TypedEdit, task: Option<&TaskView>) -> Option<TypedEdit> {
        let field = self.field(&edit.change);
        let now = if self.href().as_ref() == Some(&edit.href) {
            let now = field.saved();
            field.stop_timer();
            field.typed.set(false);
            field.refused.set(false);
            self.remember(&edit.change);
            self.load_text();
            Some(now)
        } else {
            task.map(|t| (field.of)(&t.task))
        };
        self.sending.set(self.sending.get() + 1);
        let now = now.filter(|now| *now != edit.text() && (field.optional || !now.is_empty()))?;
        Some(TypedEdit {
            change: (field.change)(now),
            ..edit.clone()
        })
    }

    /// Send what is still waiting on a pause in typing.
    pub fn flush(&self) {
        for edit in self.pending_edits() {
            self.tx.emit(Msg::Typed(Box::new(edit)));
        }
    }

    /// What is still waiting on a pause in typing, as edits to send.
    pub fn pending_edits(&self) -> Vec<TypedEdit> {
        [&self.title, &self.notes]
            .into_iter()
            .filter_map(|field| self.edit(field))
            .collect()
    }

    /// Let go of the task, handing back the typing not saved yet.
    pub fn close(&self) -> Vec<TypedEdit> {
        let edits = self.pending_edits();
        *self.task.borrow_mut() = None;
        edits
    }

    pub fn show(&self, t: &TaskView, lists: &[ListView], sunday_first: bool) {
        let now = pickers::now();
        let same = self.href().as_deref() == Some(t.href.as_str());
        if !same {
            self.flush();
        }
        *self.lists.borrow_mut() = lists.to_vec();
        self.sunday_first.set(sunday_first);
        *self.task.borrow_mut() = Some(t.clone());
        let open = t.task.is_open();

        if same {
            self.load_text();
        } else {
            for field in [&self.title, &self.notes] {
                field.started_from((field.of)(&t.task));
            }
            self.loading.set(true);
            self.title.view.buffer().set_text(&t.task.summary);
            self.notes
                .view
                .buffer()
                .set_text(t.task.description.as_deref().unwrap_or(""));
            self.loading.set(false);
        }
        self.loading.set(true);
        self.check.set_active(!open);
        self.loading.set(false);
        match &t.issue {
            Some(issue) => {
                self.work.set_visible(true);
                self.work
                    .set_tooltip_text(Some(&format!("Start work on #{}", issue.number)));
                self.issue.set_text(&format!("#{}", issue.number));
                self.issue
                    .set_tooltip_text(Some(&match model::issue_repo(&issue.url) {
                        Some(repo) => format!("GitHub issue #{} of {repo}", issue.number),
                        None => format!("GitHub issue #{}", issue.number),
                    }));
                self.issue.set_visible(true);
            }
            None => {
                self.work.set_visible(false);
                self.issue.set_visible(t.kept_off.is_some());
                if let Some(repo) = &t.kept_off {
                    self.issue.set_text("not on GitHub");
                    self.issue
                        .set_tooltip_text(Some(&crate::row::why_kept_off(repo)));
                }
            }
        }

        let level = priority_level(t.task.priority);
        for l in 1..=4 {
            self.check.remove_css_class(&format!("priority-{l}"));
            self.priority_icon
                .remove_css_class(&format!("priority-{l}-icon"));
        }
        self.check.add_css_class(&format!("priority-{level}"));
        self.check
            .set_tooltip_text(Some(if open { "Complete" } else { "Reopen" }));
        self.priority_icon
            .add_css_class(&format!("priority-{level}-icon"));
        self.priority
            .set_tooltip_text(Some(model::priority_name(level)));

        match &t.task.due {
            Some(d) => {
                let zone = now.timezone();
                let day = d.local_date(zone);
                self.date_label
                    .set_text(&capitalize(&fmt::due_label(d, now)));
                self.date_icon
                    .set_icon_name(Some(if t.task.rrule.is_some() {
                        "playlist-repeat-symbolic"
                    } else if day == now.date_naive() {
                        "star-outline-thick-symbolic"
                    } else if day == now.date_naive().succ_opt().unwrap_or(day) {
                        "today-calendar-symbolic"
                    } else {
                        "month-symbolic"
                    }));
                let tip = match &t.task.rrule {
                    Some(r) => capitalize(&fmt::repeat_label(r, Some(d), now.timezone())),
                    None => "Date".into(),
                };
                self.date.set_tooltip_text(Some(&tip));
            }
            None => {
                self.date_label.set_text("Date");
                self.date_icon.set_icon_name(Some("month-symbolic"));
                self.date.set_tooltip_text(Some("Date"));
                self.date_clear.set_reveal_child(false);
            }
        }

        let list = lists.iter().find(|l| l.href == t.list);
        ui::clear(&self.list_ring);
        self.list_ring.append(&ui::list_mark_of(list, 14));
        self.list_label.set_text(&t.list_name);

        self.reminder_dot
            .set_visible(!t.task.alarms.is_empty() || !t.task.location_alarms.is_empty());
        let mut reminders = match t.task.alarms.as_slice() {
            [] => "Reminders".to_string(),
            [one] => model::reminder_label(&one.trigger, &t.task, now),
            many => format!("{} reminders", many.len()),
        };
        let places = t.task.location_alarms.len();
        if places > 0 {
            reminders = if reminders == "Reminders" {
                match places {
                    1 => format!("On arrival at {}", t.task.location_alarms[0].title),
                    n => format!("{n} location reminders"),
                }
            } else {
                format!("{reminders}, {places} location")
            };
        }
        self.reminders.set_tooltip_text(Some(&reminders));

        let focus = || self.root.root().and_then(|r| r.focus());
        let in_card = focus().is_some_and(|f| f.is_ancestor(&self.root));
        for w in [&self.date, &self.list, &self.priority, &self.reminders] {
            w.set_sensitive(open);
        }
        // A task done elsewhere: GTK takes the keyboard from a button that
        // goes insensitive, and the next key would act on a task in the list.
        // The menu's button stays on, and letters typed on it go nowhere.
        if in_card && focus().is_none() {
            self.menu.grab_focus();
        }
    }

    /// The task's title and notes into the fields, as they are now, but not
    /// over text typed here and not in the task yet.
    fn load_text(&self) {
        let Some(t) = self.task.borrow().clone() else {
            return;
        };
        if self.sending() {
            return;
        }
        let focus = self.root.root().and_then(|r| r.focus());
        let typing_in = |v: &gtk::TextView| {
            focus
                .as_ref()
                .is_some_and(|f| f == v.upcast_ref::<gtk::Widget>())
        };
        // An emptied title is never sent, so once left it is the task's again.
        if !typing_in(&self.title.view) && self.title.saved().is_empty() {
            self.title.typed.set(false);
        }
        let title = t.task.summary.as_str();
        let notes = t.task.description.as_deref().unwrap_or("");
        self.loading.set(true);
        for (field, words) in [(&self.title, title), (&self.notes, notes)] {
            let view = &field.view;
            let typing = typing_in(view);
            // Setting the text would end a composition and lose it.
            if field.typed.get() || field.refused.get() || (typing && self.composing.get()) {
                continue;
            }
            field.started_from((field.of)(&t.task));
            let shown = text_of(view);
            if shown == words || (typing && (field.words)(&shown) == (field.words)(words)) {
                continue;
            }
            // Space typed last is not saved, but the next word follows it.
            let text = if typing {
                format!("{}{}", words.trim_end(), &shown[shown.trim_end().len()..])
            } else {
                words.to_string()
            };
            let buffer = view.buffer();
            let at = |mark: gtk::TextMark| buffer.iter_at_mark(&mark).offset();
            let (cursor, anchor) = (at(buffer.get_insert()), at(buffer.selection_bound()));
            buffer.set_text(&text);
            let moved = |offset| buffer.iter_at_offset(offset_in(&shown, &text, offset));
            buffer.select_range(&moved(cursor), &moved(anchor));
        }
        self.loading.set(false);
    }

    /// Replace the title or the notes as if typed, for scripted checks.
    pub fn type_title(&self, text: &str) {
        self.title.view.buffer().set_text(text);
    }

    pub fn type_notes(&self, text: &str) {
        self.notes.view.buffer().set_text(text);
    }

    /// Enter in the notes, at the end, for scripted checks.
    pub fn type_newline(&self) {
        let buffer = self.notes.view.buffer();
        buffer.place_cursor(&buffer.end_iter());
        buffer.insert_at_cursor("\n");
    }

    /// Place search results arrived: show them in the picker, if it is open.
    pub fn show_places(&self, places: Vec<Place>) {
        *self.places.borrow_mut() = places;
        if let Some((list, picked)) = self.place_results.borrow().as_ref() {
            pickers::fill_places(list, &self.places.borrow(), picked);
        }
    }

    /// Open a button's picker, for scripted checks.
    pub fn popup(&self, which: &str) -> bool {
        let button = match which {
            "date" => &self.date,
            "list" => &self.list,
            "priority" => &self.priority,
            "reminders" => &self.reminders,
            "menu" => &self.menu,
            _ => return false,
        };
        button.popup();
        true
    }
}

/// When the task was made, changed and done, and where it came from.
fn history(t: &TaskView) -> String {
    let now = pickers::now();
    let mut lines = Vec::new();
    let mut made = Vec::new();
    if let Some(c) = t.task.created {
        made.push(format!("Created {}", model::ago(c, now)));
    }
    if let Some(m) = t.task.modified.filter(|m| Some(*m) != t.task.created) {
        made.push(format!("updated {}", model::ago(m, now)));
    }
    if !made.is_empty() {
        lines.push(capitalize(&made.join(", ")));
    }
    if !t.task.is_open()
        && let Some(c) = t.task.completed
    {
        lines.push(format!("Completed {}", model::ago(c, now)));
    }
    if t.pending {
        lines.push("Not on the server yet".into());
    }
    if let Some(s) = &t.task.source {
        lines.push(format!("From {s}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{ToSend, offset_in, send};

    #[test]
    fn typed_text_is_sent_unless_it_is_what_it_started_from() {
        assert_eq!(send("Milk!", "Milk", Some("Milk")), ToSend::Text);
        // A letter typed and taken back is no reason to undo a new title.
        assert_eq!(send("Milk", "Milk", Some("Eggs")), ToSend::Nothing);
        assert_eq!(send("Milk!", "Milk", Some("Eggs")), ToSend::Over);
        assert_eq!(send("Eggs", "Milk", Some("Eggs")), ToSend::Nothing);
        // Refused, and asstd not asked since.
        assert_eq!(send("Milk!", "Milk", None), ToSend::Text);
    }

    #[test]
    fn the_cursor_keeps_its_place_in_text_changed_elsewhere() {
        // Before the change, after it, and with nothing else in common.
        assert_eq!(offset_in("Buy milk", "Buy milk and eggs", 3), 3);
        assert_eq!(offset_in("Buy milk", "Buy milk and eggs", 8), 8);
        assert_eq!(offset_in("milk", "Buy milk", 2), 6);
        assert_eq!(offset_in("Buy milk today", "Buy eggs today", 11), 11);
        assert_eq!(offset_in("Buy milk", "Call", 8), 4);
        assert_eq!(offset_in("Buy milk", "", 8), 0);
        // In characters, as the buffer counts.
        assert_eq!(offset_in("우유 사기", "내일 우유 사기", 2), 5);
        // A run both ends share counts once.
        assert_eq!(offset_in("aa", "aaa", 2), 2);
        assert_eq!(offset_in("aaa", "aa", 3), 2);
    }
}
