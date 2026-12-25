//! A task as a row: a checkbox in its priority's
//! color, the due date in a colored chip, the title, small icons for notes,
//! reminders and a repeat, and the list's name in views that span lists.
//! Right-click for the task menu; drag it onto a list or a view.

use std::cell::RefCell;
use std::rc::Rc;

use asst_core::api::{Change, ListView, TaskView};
use asst_core::fmt;
use asst_core::task::priority_level;
use chrono::{DateTime, Duration};
use chrono_tz::Tz;
use relm4::gtk::prelude::*;
use relm4::gtk::{self, gdk, glib, pango};

use crate::pickers::{self, DateOpts, Schedule};
use crate::ui::{self, Item};
use crate::window::{Msg, Then, Tx};
use crate::{model, motion};

/// What a drag of a task carries.
pub const DRAG_PREFIX: &str = "asst-task:";

thread_local! {
    /// The href a task drag is carrying, while one is in the air. Drop
    /// targets that need the value before the drop (the Plan ghost) read it.
    static DRAGGING: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The task href a drag is carrying, if one is in the air.
pub fn dragging() -> Option<String> {
    DRAGGING.with(|d| d.borrow().clone())
}

/// No drag is in the air: it ended, or its row left the window, after which
/// nothing would say that it ended.
pub fn forget_drag() {
    DRAGGING.with(|d| *d.borrow_mut() = None);
}

pub struct RowOpts {
    pub now: DateTime<Tz>,
    pub show_list: bool,
    /// A narrow column: the title keeps the room, and the origin and list
    /// captions are left off (the list is in the tooltip).
    pub compact: bool,
    pub completing: bool,
    /// Checked since the row was last drawn: the box pops.
    pub just_checked: bool,
    /// A repeating task checked and moved on: its new date lights up.
    pub rolled: bool,
    pub select_mode: bool,
    /// Select mode just began: the box slides in.
    pub selecting: bool,
    pub selected: bool,
    /// In a list shown in custom order: a task dropped on this row moves to
    /// just before it, or after it when dropped on its lower half.
    pub on_drop: Option<Dropped>,
}

/// `(moved, target, after)`
pub type Dropped = std::rc::Rc<dyn Fn(&str, &str, bool)>;

/// Why a task in the list of the public `repo` has no issue there. asst can
/// have put it in the list itself, or another app.
pub fn why_kept_off(repo: &str) -> String {
    format!(
        "{repo} is public, so a task you did not add to its list yourself opens no issue there. \
         Publish it from the ⋮ menu."
    )
}

/// The grey caption after a row's title and its tooltip, or none. Only an
/// origin that tells the reader something is named (`steno`, `github`);
/// `asst`, `phone` and `other` would sit on every row of an ordinary list.
/// A paired issue's number rides on the same line (#18) whatever the
/// origin: a task made in asst on a linked list has one too. A task kept
/// off its list's public repo says so, since it is the one open task there
/// with no number.
fn origin_caption(
    origin: &str,
    issue: Option<u32>,
    kept_off: Option<&str>,
) -> Option<(String, String)> {
    let (name, tip) = match origin {
        "steno" => (Some("steno"), "Filed from a Steno meeting"),
        "github" => (Some("github"), "GitHub issue"),
        _ => (None, "GitHub issue"),
    };
    let text: Vec<String> = name
        .map(str::to_string)
        .into_iter()
        .chain(issue.map(|n| format!("#{n}")))
        .collect();
    let mut text = text.join(" ");
    let tip = match kept_off {
        Some(repo) => {
            let from = name.map_or(String::new(), |_| format!("{tip}. "));
            text = [text.as_str(), "not on GitHub"]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            format!("{from}{}", why_kept_off(repo))
        }
        None => tip.to_string(),
    };
    (!text.is_empty()).then_some((text, tip))
}

/// The date picker for task `t`. It stays open over several answers, and each
/// sends only what it changed from the one before, starting from the task as
/// the picker opened: the task as shown elsewhere stands still while it is
/// open, and another client may change a field the person did not touch,
/// which keeps that change.
pub fn date_picker(t: &TaskView, sunday_first: bool, tx: &Tx) -> gtk::Popover {
    let (tx, href) = (tx.clone(), t.href.clone());
    let shown = RefCell::new(Schedule::of(&t.task));
    let zone = pickers::zone();
    pickers::date_popover(
        Schedule::of(&t.task),
        DateOpts {
            sunday_first,
            full: true,
            clear: false,
        },
        move |s| {
            if let Some(c) = schedule_step(&shown.replace(s.clone()), &s, zone) {
                tx.emit(Msg::Edit(href.clone(), Box::new(c)));
            }
        },
    )
}

/// The fields `s` changes from `before`, or none.
fn schedule_step(before: &Schedule, s: &Schedule, zone: Tz) -> Option<Change> {
    let mut c = Change::default();
    if s.due != before.due {
        c.due = Some(s.due.clone());
    }
    // The end of a repeat goes along with a new due date in asstd by itself.
    if s.rrule != before.with_due(s.due.clone(), zone).rrule {
        c.rrule = Some(s.rrule.clone());
    }
    (c != Change::default()).then_some(c)
}

pub fn task_row(t: &TaskView, o: &RowOpts, tx: &Tx) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("task-row");
    row.set_widget_name(&t.href);

    let item = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    item.add_css_class("task-item");
    let finished = !t.task.is_open();
    if finished || o.completing {
        item.add_css_class("done");
    }
    if o.completing {
        item.add_css_class("completing");
    }
    if o.just_checked {
        item.add_css_class("just-checked");
    }
    if o.selected {
        item.add_css_class("selected");
    }

    let level = priority_level(t.task.priority);
    let check = gtk::CheckButton::new();
    check.set_active(finished || o.completing);
    check.set_valign(gtk::Align::Center);
    check.add_css_class("task-check");
    check.add_css_class(&format!("priority-{level}"));
    check.set_tooltip_text(Some(if finished { "Reopen" } else { "Complete" }));
    {
        let tx = tx.clone();
        let href = t.href.clone();
        check.connect_toggled(move |c| tx.emit(Msg::Check(href.clone(), c.is_active())));
    }
    item.append(&check);

    let body = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    body.add_css_class("task-body");
    body.set_hexpand(true);
    if finished {
        if let Some(at) = t.task.completed {
            let day = at.with_timezone(&o.now.timezone()).date_naive();
            let text = model::capitalize(&fmt::day_label(day, o.now.date_naive()));
            body.append(&ui::chip(&text, "done", false));
        }
    } else if let Some(due) = &t.task.due {
        let (text, class) = model::due_chip(due, o.now);
        let chip = ui::chip(&text, class, t.task.rrule.is_some());
        if o.rolled {
            chip.add_css_class("rolled");
        }
        if let Some(r) = &t.task.rrule {
            chip.set_tooltip_text(Some(&model::capitalize(&fmt::repeat_label(
                r,
                Some(due),
                o.now.timezone(),
            ))));
        }
        body.append(&chip);
    }
    let title = gtk::Label::builder()
        .label(&t.task.summary)
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    title.add_css_class("task-title");
    title.set_tooltip_text(Some(&if o.compact {
        format!("{}\n{}", t.task.summary, t.list_name)
    } else {
        t.task.summary.clone()
    }));
    body.append(&title);

    if let Some(notes) = t
        .task
        .description
        .as_deref()
        .filter(|d| !d.trim().is_empty())
    {
        let i = ui::icon("paper-symbolic", 12);
        i.add_css_class("dim-label");
        let first: String = notes
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(120)
            .collect();
        i.set_tooltip_text(Some(&first));
        body.append(&i);
    }
    let alarms = t.task.alarms.len() + t.task.location_alarms.len();
    if alarms > 0 {
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        b.add_css_class("dim-label");
        b.append(&ui::icon("alarm-symbolic", 12));
        let n = gtk::Label::new(Some(&alarms.to_string()));
        n.add_css_class("caption");
        b.append(&n);
        body.append(&b);
    }
    if t.pending {
        let i = ui::icon("update-symbolic", 12);
        i.add_css_class("dim-label");
        i.set_tooltip_text(Some("Not on the server yet"));
        body.append(&i);
    }
    if !o.compact
        && let Some((text, tip)) = origin_caption(
            &t.origin,
            t.issue.as_ref().map(|i| i.number),
            t.kept_off.as_deref(),
        )
    {
        // Grey caption, same weight as the list name — provenance is
        // context, not a state colour.
        let o = gtk::Label::builder().label(&text).build();
        o.add_css_class("caption");
        o.add_css_class("dim-label");
        o.set_tooltip_text(Some(&tip));
        body.append(&o);
    }
    if o.show_list {
        let l = gtk::Label::builder()
            .label(&t.list_name)
            .hexpand(true)
            .halign(gtk::Align::End)
            .max_width_chars(16)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        l.add_css_class("caption");
        l.add_css_class("dim-label");
        body.append(&l);
    }
    item.append(&body);

    if o.select_mode {
        let sel = gtk::CheckButton::new();
        sel.set_active(o.selected);
        sel.add_css_class("selection-mode");
        sel.set_valign(gtk::Align::Center);
        let tx = tx.clone();
        let href = t.href.clone();
        sel.connect_toggled(move |_| tx.emit(Msg::SelectToggle(href.clone())));
        if o.selecting {
            item.append(&motion::opening(
                &sel,
                gtk::RevealerTransitionType::SlideLeft,
            ));
        } else {
            item.append(&sel);
        }
    }
    row.set_child(Some(&item));

    // Ctrl+click selects.
    let click = gtk::GestureClick::new();
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let tx = tx.clone();
        let href = t.href.clone();
        click.connect_pressed(move |g, _, _, _| {
            if g.current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK)
            {
                g.set_state(gtk::EventSequenceState::Claimed);
                tx.emit(Msg::SelectToggle(href.clone()));
            }
        });
    }
    row.add_controller(click);

    let menu_click = gtk::GestureClick::builder()
        .button(gdk::BUTTON_SECONDARY)
        .build();
    {
        let tx = tx.clone();
        let t = t.clone();
        let now = o.now;
        let row_weak = row.downgrade();
        menu_click.connect_pressed(move |g, _, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            if let Some(row) = row_weak.upgrade() {
                let at = gdk::Rectangle::new(x as i32, y as i32, 1, 1);
                let menu = task_menu(&t, now, row.upcast_ref(), at, &tx);
                show_at(&menu, &row, at);
            }
        });
    }
    row.add_controller(menu_click);

    if !finished {
        let drag = gtk::DragSource::new();
        drag.set_actions(gdk::DragAction::MOVE | gdk::DragAction::COPY);
        let payload = format!("{DRAG_PREFIX}{}", t.href);
        drag.connect_prepare(move |_, _, _| {
            Some(gdk::ContentProvider::for_value(&payload.to_value()))
        });
        let item_weak = item.downgrade();
        let href = t.href.clone();
        drag.connect_drag_begin(move |src, _| {
            DRAGGING.with(|d| *d.borrow_mut() = Some(href.clone()));
            if let Some(item) = item_weak.upgrade() {
                src.set_icon(Some(&gtk::WidgetPaintable::new(Some(&item))), 12, 12);
            }
        });
        let tx = tx.clone();
        drag.connect_drag_end(move |_, _, _| {
            forget_drag();
            tx.emit(Msg::Resume);
        });
        row.add_controller(drag);
    }
    if let Some(on_drop) = o.on_drop.clone() {
        let target = gtk::DropTarget::new(glib::Type::STRING, gdk::DragAction::MOVE);
        let lower_half = |t: &gtk::DropTarget, y: f64| {
            t.widget().is_some_and(|w| y > f64::from(w.height()) / 2.0)
        };
        target.connect_motion(move |t, _, y| {
            if let Some(w) = t.widget() {
                let below = lower_half(t, y);
                w.remove_css_class(if below { "drop-above" } else { "drop-below" });
                w.add_css_class(if below { "drop-below" } else { "drop-above" });
            }
            gdk::DragAction::MOVE
        });
        target.connect_leave(|t| {
            if let Some(w) = t.widget() {
                w.remove_css_class("drop-above");
                w.remove_css_class("drop-below");
            }
        });
        let href = t.href.clone();
        target.connect_drop(move |t, value, _, y| {
            if let Some(w) = t.widget() {
                w.remove_css_class("drop-above");
                w.remove_css_class("drop-below");
            }
            let Some(moved) = value
                .get::<String>()
                .ok()
                .and_then(|v| v.strip_prefix(DRAG_PREFIX).map(str::to_string))
            else {
                return false;
            };
            on_drop(&moved, &href, lower_half(t, y));
            true
        });
        row.add_controller(target);
    }
    row
}

/// The row of the task open in place: the editor, moved in from wherever
/// it was. Clicks in it edit rather than open, and it doesn't drag.
pub fn editor_row(href: &str, editor: &gtk::Box) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("task-row");
    row.add_css_class("editing");
    row.set_widget_name(href);
    row.set_activatable(false);
    row.set_focusable(false);
    ui::detach(editor);
    row.set_child(Some(editor));
    row
}

/// Pop a popover up at a point in `parent`, and let go of it once closed.
pub fn show_at(p: &gtk::Popover, parent: &impl IsA<gtk::Widget>, at: gdk::Rectangle) {
    p.set_parent(parent);
    p.set_pointing_to(Some(&at));
    p.set_position(gtk::PositionType::Bottom);
    // Kept until the popover is let go of: a click on a menu item may
    // rebuild what the menu hangs from before the idle below runs, and GTK
    // would finalize it with the popover still a child, whose `parent()` is
    // then freed memory.
    let parent: gtk::Widget = parent.clone().upcast();
    p.connect_closed(move |p| {
        let (p, parent) = (p.clone(), parent.clone());
        glib::idle_add_local_once(move || {
            if p.parent().is_some() {
                p.unparent();
            }
            drop(parent);
        });
    });
    p.popup();
}

/// A picker chosen from a task's menu. The window builds it from the task
/// as it holds it once the menu has closed, not as the menu saw it: a sync
/// or another client can change the task while the menu is open, and a move
/// to another list gives it a new href, so the window looks for the UID
/// when the href is gone (#41).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picker {
    Date,
    List,
}

/// Pop up picker `kind` for task `t` on its row in `window`: `anchor`,
/// the row its menu hung from, if it is still there.
#[allow(clippy::too_many_arguments)]
pub fn show_picker(
    kind: Picker,
    t: &TaskView,
    lists: &[ListView],
    sunday_first: bool,
    window: &gtk::Widget,
    anchor: Option<gtk::Widget>,
    at: gdk::Rectangle,
    tx: &Tx,
) {
    let h = t.href.clone();
    let picker = match kind {
        Picker::Date => date_picker(t, sunday_first, tx),
        Picker::List => {
            let make = {
                let (tx, h) = (tx.clone(), h.clone());
                Rc::new(move |name| tx.emit(Msg::MakeList(name, Then::Move(h.clone()))))
                    as crate::addcard::MakeList
            };
            let (tx, h) = (tx.clone(), h.clone());
            pickers::list_popover_with(
                lists,
                Some(&t.list),
                move |to| tx.emit(Msg::Move(h.clone(), to)),
                Some(make),
            )
        }
    };
    show_on_row(picker, window, anchor, &h, at);
}

/// Pop up a picker chosen from task `href`'s menu, on the task's row, once
/// the menu has closed. A change held back while the menu was open can
/// rebuild the rows before then, and a popover on a row that has left the
/// window crashes GTK (#38); a row folding away (`motion::fold`) leaves
/// soon after. So the picker opens on the row that shows the task by then,
/// and not at all when none does.
fn show_on_row(
    picker: gtk::Popover,
    window: &gtk::Widget,
    row: Option<gtk::Widget>,
    href: &str,
    at: gdk::Rectangle,
) {
    let (window, href) = (window.downgrade(), href.to_string());
    glib::idle_add_local_once(move || {
        // A folding row is still in the window, but no longer takes clicks.
        let staying = |r: &gtk::Widget| r.root().is_some() && r.can_target();
        let row = row.filter(staying).or_else(|| {
            let window = window.upgrade()?;
            ui::descendant(&window, |w| {
                w.is::<gtk::ListBoxRow>() && w.widget_name() == href && staying(w)
            })
        });
        if let Some(row) = row {
            show_at(&picker, &row, at);
        }
    });
}

/// The task menu: complete, dates, priority, move, duplicate, delete.
pub fn task_menu(
    t: &TaskView,
    now: DateTime<Tz>,
    anchor: &gtk::Widget,
    at: gdk::Rectangle,
    tx: &Tx,
) -> gtk::Popover {
    let zone = now.timezone();
    let today = now.date_naive();
    let href = t.href.clone();
    let mut items: Vec<gtk::Widget> = Vec::new();
    let send = {
        let tx = tx.clone();
        move |m: Msg| tx.emit(m)
    };

    if t.task.is_open() {
        let (send, h) = (send.clone(), href.clone());
        items.push(
            Item::new(Some("check-round-outline-symbolic"), "Complete")
                .secondary("x")
                .build(move || send(Msg::Complete(h.clone())))
                .upcast(),
        );
    } else {
        let (send, h) = (send.clone(), href.clone());
        items.push(
            Item::new(Some("check-round-outline-symbolic"), "Reopen")
                .secondary("x")
                .build(move || send(Msg::Reopen(h.clone())))
                .upcast(),
        );
    }
    {
        let (send, h) = (send.clone(), href.clone());
        items.push(
            Item::new(Some("edit-symbolic"), "Edit")
                .secondary("e")
                .build(move || send(Msg::Open(h.clone())))
                .upcast(),
        );
    }
    items.push(ui::separator());

    let move_to = |date: chrono::NaiveDate| Change {
        due: Some(Some(model::on_date(t.task.due.as_ref(), date, zone))),
        ..Change::default()
    };
    for (icon, title, date, key) in [
        ("star-outline-thick-symbolic", "Today", today, "t"),
        (
            "today-calendar-symbolic",
            "Tomorrow",
            today + Duration::days(1),
            "m",
        ),
        (
            "month-symbolic",
            "Next week",
            today + Duration::days(7),
            "w",
        ),
    ] {
        let (send, h) = (send.clone(), href.clone());
        let change = move_to(date);
        let secondary = if key == "w" {
            date.format("%a %b %-d").to_string()
        } else {
            date.format("%a").to_string()
        };
        items.push(
            Item::new(Some(icon), title)
                .secondary(&secondary)
                .build(move || send(Msg::Edit(h.clone(), Box::new(change.clone()))))
                .upcast(),
        );
    }
    let pick = |kind| {
        let (send, task) = (send.clone(), (href.clone(), t.task.uid.clone()));
        let anchor = glib::SendWeakRef::from(anchor.downgrade());
        move || send(Msg::Pick(task.clone(), kind, anchor.clone(), at))
    };
    items.push(
        Item::new(Some("month-symbolic"), "Pick a date…")
            .build(pick(Picker::Date))
            .upcast(),
    );
    if t.task.due.is_some() {
        let (send, h) = (send.clone(), href.clone());
        items.push(
            Item::new(Some("cross-large-circle-filled-symbolic"), "No date")
                .build(move || {
                    send(Msg::Edit(
                        h.clone(),
                        Box::new(Change {
                            due: Some(None),
                            rrule: Some(None),
                            ..Change::default()
                        }),
                    ))
                })
                .upcast(),
        );
    }
    items.push(ui::separator());

    // Priorities side by side.
    let flags = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    flags.set_homogeneous(true);
    flags.set_margin_start(6);
    flags.set_margin_end(6);
    let current = priority_level(t.task.priority);
    for level in 1..=4u8 {
        let b = gtk::Button::from_icon_name("flag-outline-thick-symbolic");
        b.add_css_class("flat");
        b.add_css_class(&format!("priority-{level}-button"));
        if level == current {
            b.add_css_class("current");
        }
        b.set_tooltip_text(Some(model::priority_name(level)));
        let (send, h) = (send.clone(), href.clone());
        b.connect_clicked(move |b| {
            ui::popdown(b);
            send(Msg::Edit(
                h.clone(),
                Box::new(Change {
                    priority: Some(level),
                    ..Change::default()
                }),
            ));
        });
        flags.append(&b);
    }
    items.push(flags.upcast());
    items.push(ui::separator());

    items.push(
        Item::new(Some("arrow3-right-symbolic"), "Move to…")
            .build(pick(Picker::List))
            .upcast(),
    );
    // Where the task came from, in the app that has it.
    let elsewhere = items.len();
    if let Some(issue) = &t.issue {
        let (start, h) = (send.clone(), href.clone());
        items.push(
            Item::new(
                Some("go-next-symbolic"),
                &format!("Start work on #{}…", issue.number),
            )
            .build(move || start(Msg::StartWork(h.clone())))
            .upcast(),
        );
        let (open, url) = (send.clone(), issue.url.clone());
        items.push(
            Item::new(
                Some("external-link-symbolic"),
                &format!("Open #{} on GitHub", issue.number),
            )
            .build(move || open(Msg::OpenUrl(url.clone())))
            .upcast(),
        );
    }
    if let Some(repo) = &t.kept_off {
        items.push(publish_item(repo, &t.href, tx));
    }
    if items.len() > elsewhere {
        items.push(ui::separator());
    }
    {
        let (send, h) = (send.clone(), href.clone());
        items.push(
            Item::new(Some("tabs-stack-symbolic"), "Duplicate")
                .build(move || send(Msg::Duplicate(h.clone())))
                .upcast(),
        );
    }
    {
        let (send, h) = (send.clone(), href.clone());
        items.push(
            Item::new(Some("clipboard-symbolic"), "Copy to clipboard")
                .build(move || send(Msg::Copy(h.clone())))
                .upcast(),
        );
    }
    items.push(ui::separator());
    {
        let (send, h) = (send.clone(), href.clone());
        items.push(
            Item::new(Some("user-trash-symbolic"), "Delete task")
                .secondary("dd")
                .danger()
                .build(move || send(Msg::Delete(h.clone())))
                .upcast(),
        );
    }
    let p = ui::menu(&items);
    p.set_width_request(260);
    p
}

/// Publish a task kept off its list's public repo: it opens an issue there,
/// notes and all. The same item in the row's menu and the open card's.
pub fn publish_item(repo: &str, href: &str, tx: &Tx) -> gtk::Widget {
    let (tx, href) = (tx.clone(), href.to_string());
    Item::new(
        Some("external-link-symbolic"),
        &format!("Publish as an issue on {repo}"),
    )
    .build(move || tx.emit(Msg::Publish(href.clone())))
    .upcast()
}

#[cfg(test)]
mod tests {
    use asst_core::time::When;

    use super::*;

    #[test]
    fn a_picker_answer_sends_only_what_it_changed() {
        let day = |d| When::Date {
            date: chrono::NaiveDate::from_ymd_opt(2026, 12, d).unwrap(),
        };
        let shown = Schedule {
            due: Some(day(14)),
            rrule: None,
        };
        let moved = Schedule {
            due: Some(day(16)),
            rrule: None,
        };
        // A repeat another client set while the picker was open is not in
        // the change, so it stays (#41).
        let c = schedule_step(&shown, &moved, Tz::UTC).expect("the date changed");
        assert_eq!(c.due, Some(Some(day(16))));
        assert_eq!(c.rrule, None);
        assert_eq!(schedule_step(&moved, &moved, Tz::UTC), None);
    }

    /// #74: a repeat written in New York, its due date changed step by step in
    /// one picker on a machine elsewhere.
    #[test]
    fn a_repeat_keeps_its_last_day_through_each_step_of_a_picker() {
        let day = |d| chrono::NaiveDate::from_ymd_opt(2026, 9, d).unwrap();
        let at = |h, m| chrono::NaiveTime::from_hms_opt(h, m, 0).unwrap();
        let ny: Tz = "America/New_York".parse().unwrap();
        for zone in [ny, Tz::Europe__Lisbon, Tz::Asia__Seoul] {
            let last_day = |s: &Schedule| {
                let rule = s.rrule.as_deref().unwrap();
                let end = model::Repeat::parse(rule, s.due.as_ref(), zone)
                    .unwrap()
                    .end;
                (fmt::repeat_label(rule, s.due.as_ref(), zone), end)
            };
            let ends_on = |d| {
                let label = format!("daily until Sep {d} 2026");
                (label, model::End::Until(day(d)))
            };
            let time = |s: &Schedule, h| model::at_time(s.due.as_ref(), at(h, 0), day(1), zone);
            let no_time = |s: &Schedule| When::Date {
                date: s.due.as_ref().unwrap().local_date(zone),
            };
            let mut s = Schedule {
                due: Some(When::local(day(14).and_time(at(20, 30)), ny)),
                rrule: Some("FREQ=DAILY;UNTIL=20260921T035959Z".into()),
            };
            assert_eq!(last_day(&s), ends_on(20), "{zone}");

            let mut step = |change: &dyn Fn(&Schedule) -> When| {
                let next = s.with_due(Some(change(&s)), zone);
                let sent = schedule_step(&s, &next, zone).expect("the due date changed");
                assert_eq!(sent.due, Some(next.due.clone()), "{zone}");
                assert_eq!(sent.rrule, None, "{zone}: the repeat was not touched");
                s = next;
                last_day(&s)
            };
            assert_eq!(step(&|s| time(s, 18)), ends_on(20), "{zone}");
            assert_eq!(step(&no_time), ends_on(20), "{zone}, all day");
            let other_day = |s: &Schedule| model::on_date(s.due.as_ref(), day(17), zone);
            assert_eq!(step(&other_day), ends_on(20), "{zone}, another day");
            assert_eq!(step(&|s| time(s, 9)), ends_on(20), "{zone}, its own time");
            assert_eq!(step(&|s| time(s, 20)), ends_on(20), "{zone}, another time");

            // An end picked in Custom goes out as its day, and stays.
            let picked = Schedule {
                rrule: Some("FREQ=DAILY;UNTIL=20260922".into()),
                ..s.clone()
            };
            let sent = schedule_step(&s, &picked, zone).expect("the repeat changed");
            assert_eq!((sent.due, sent.rrule), (None, Some(picked.rrule.clone())));
            let all_day = picked.with_due(Some(no_time(&picked)), zone);
            assert_eq!(last_day(&all_day), ends_on(22), "{zone}");
            let sent = schedule_step(&picked, &all_day, zone).expect("the due date changed");
            assert_eq!(sent.rrule, None, "{zone}");
        }
    }

    fn text(origin: &str, issue: Option<u32>) -> Option<String> {
        origin_caption(origin, issue, None).map(|(text, _)| text)
    }

    #[test]
    fn only_informative_origins_get_a_caption() {
        assert_eq!(text("steno", None).as_deref(), Some("steno"));
        assert_eq!(text("github", None).as_deref(), Some("github"));
        for plain in ["asst", "phone", "other"] {
            assert_eq!(text(plain, None), None, "{plain}");
        }
    }

    #[test]
    fn a_paired_issue_keeps_its_number() {
        assert_eq!(text("github", Some(18)).as_deref(), Some("github #18"));
        assert_eq!(text("steno", Some(4)).as_deref(), Some("steno #4"));
        assert_eq!(text("asst", Some(18)).as_deref(), Some("#18"));
    }

    #[test]
    fn a_task_kept_off_a_public_repo_says_why_it_has_no_number() {
        let (text, tip) = origin_caption("steno", None, Some("jaehho/demo")).unwrap();
        assert_eq!(text, "steno · not on GitHub");
        assert!(tip.starts_with("Filed from a Steno meeting. jaehho/demo is public"));
        assert!(tip.ends_with("Publish it from the ⋮ menu."));
        // One that asst put there itself is held off too.
        assert!(!tip.contains("app"), "{tip}");
        // Another app's stamp has no name of its own, so the reason stands
        // alone
        let (text, tip) = origin_caption("other", None, Some("jaehho/demo")).unwrap();
        assert_eq!(text, "not on GitHub");
        assert!(tip.starts_with("jaehho/demo is public"));
    }
}
