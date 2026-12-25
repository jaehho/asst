//! Quick Find: jump to a view or a list, or find a task by its words,
//! completed ones included. Views answer to other words too (`upcoming`,
//! `no date`), `p1` to `p4` list tasks by priority, and what matched shows
//! in bold, with the line of notes it was found in.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use asst_core::api::{ListView, TaskView, query};
use asst_core::fmt;
use asst_core::store::{Query, View};
use asst_core::task::priority_level;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk, glib, pango};

use crate::model::{self, Nav, capitalize};
use crate::pickers;
use crate::prefs::Prefs;
use crate::ui;
use crate::window::{Msg, Tx};

enum Hit {
    Nav(Nav),
    Task(String),
}

/// `text` as markup, with each place `q` (lowercase) occurs in bold.
fn bold(text: &str, q: &str) -> String {
    let lower = text.to_lowercase();
    // Lowercasing changed where characters are: no bold rather than wrong bold.
    let starts = |s: &str| s.char_indices().map(|(i, _)| i).collect::<Vec<_>>();
    if q.is_empty() || lower.len() != text.len() || starts(&lower) != starts(text) {
        return glib::markup_escape_text(text).to_string();
    }
    let mut out = String::new();
    let mut at = 0;
    while let Some(i) = lower[at..].find(q).map(|i| i + at) {
        out.push_str(&glib::markup_escape_text(&text[at..i]));
        out.push_str("<b>");
        out.push_str(&glib::markup_escape_text(&text[i..i + q.len()]));
        out.push_str("</b>");
        at = i + q.len();
    }
    out.push_str(&glib::markup_escape_text(&text[at..]));
    out
}

/// The line of `notes` where `q` first occurs, cut to a few words either
/// side of it.
fn excerpt(notes: &str, q: &str) -> Option<String> {
    let line = notes.lines().find(|l| l.to_lowercase().contains(q))?.trim();
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= 70 {
        return Some(line.to_string());
    }
    let hit = line
        .to_lowercase()
        .find(q)
        .and_then(|b| line.get(..b))
        .map_or(0, |before| before.chars().count());
    let start = hit.saturating_sub(25);
    let end = (start + 70).min(chars.len());
    let mut out: String = chars[start..end].iter().collect();
    if start > 0 {
        out.insert(0, '…');
    }
    if end < chars.len() {
        out.push('…');
    }
    Some(out)
}

/// `p1` … `p4`, or a priority's name.
fn priority_query(q: &str) -> Option<u8> {
    match q {
        "p1" | "high" => Some(1),
        "p2" | "medium" => Some(2),
        "p3" | "low" => Some(3),
        "p4" => Some(4),
        _ => None,
    }
}

fn header(text: &str) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::builder()
        .activatable(false)
        .selectable(false)
        .build();
    let l = ui::label(text, &["caption-heading", "dim-label"]);
    l.set_margin_top(9);
    l.set_margin_start(9);
    l.set_margin_bottom(3);
    row.set_child(Some(&l));
    row
}

/// What a query with no hit shows. Not selectable, so Enter closes.
fn no_matches() -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::builder()
        .activatable(false)
        .selectable(false)
        .build();
    let l = ui::label("No matches", &["dim-label"]);
    l.set_margin_top(12);
    l.set_margin_bottom(12);
    l.set_margin_start(9);
    row.set_child(Some(&l));
    row
}

/// A result: `title` is markup; under it a plain subtitle and a line of
/// notes (markup).
fn result_row(
    icon: gtk::Widget,
    title: &str,
    subtitle: Option<&str>,
    notes: Option<&str>,
) -> gtk::ListBoxRow {
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    line.set_margin_top(6);
    line.set_margin_bottom(6);
    line.set_margin_start(9);
    line.set_margin_end(9);
    line.append(&icon);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
    text.set_hexpand(true);
    let t = gtk::Label::builder()
        .label(title)
        .use_markup(true)
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    text.append(&t);
    if let Some(s) = subtitle {
        text.append(&ui::label(s, &["caption", "dim-label"]));
    }
    if let Some(n) = notes {
        let l = ui::label("", &["caption", "dim-label", "find-excerpt"]);
        l.set_markup(n);
        text.append(&l);
    }
    line.append(&text);
    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&line));
    row
}

/// A task as a result: its list and date under it, and the notes line that
/// matched when the title didn't.
fn task_row(t: &TaskView, q: &str, sub: &str) -> gtk::ListBoxRow {
    let in_title = t.task.summary.to_lowercase().contains(q);
    let notes = (!in_title && !q.is_empty())
        .then(|| t.task.description.as_deref().and_then(|d| excerpt(d, q)))
        .flatten()
        .map(|e| bold(&e, q));
    let check = if t.task.is_open() {
        "check-round-outline-symbolic"
    } else {
        "check-round-outline-whole-symbolic"
    };
    let icon = ui::icon(check, 16);
    icon.add_css_class(&format!(
        "priority-{}-icon",
        priority_level(t.task.priority)
    ));
    result_row(
        icon.upcast(),
        &bold(&t.task.summary, q),
        Some(sub),
        notes.as_deref(),
    )
}

/// The lists `q` (trimmed, lowercase) finds, each with the caption under
/// it. An empty query offers the sidebar's rows, so nothing under Hidden
/// lists, and not the inbox while its tile shows; a typed one finds the
/// hidden lists too, after the rest, captioned as they are there
/// (`Archived`, `All done`). The inbox list is found as the Inbox view
/// (`inbox_alias`), never twice. `current` is the view on screen, whose
/// list the sidebar never puts away.
fn list_hits(
    lists: &[ListView],
    q: &str,
    prefs: &Prefs,
    current: &Nav,
) -> Vec<(ListView, Option<&'static str>)> {
    let split = prefs.split_lists(lists, current);
    let shown = split.shown.into_iter().map(|l| (l, None));
    if q.is_empty() {
        return shown.collect();
    }
    let inbox = model::inbox(lists).map(|l| l.href.clone());
    let hidden = split
        .hidden
        .into_iter()
        .map(|(l, why)| (l, Some(why.caption())));
    shown
        .chain(hidden)
        .filter(|(l, _)| Some(&l.href) != inbox.as_ref() && l.name.to_lowercase().contains(q))
        .collect()
}

/// The inbox list's name when `q` is part of it and the Inbox view's own
/// name does not already say so: a list named "Work" that is the inbox is
/// found by "wor" as the Inbox view.
fn inbox_alias<'a>(lists: &'a [ListView], q: &str) -> Option<&'a str> {
    let name = model::inbox(lists)?.name.as_str();
    (!q.is_empty() && name.to_lowercase().contains(q) && !"inbox".contains(q)).then_some(name)
}

pub fn open(
    parent: &impl IsA<gtk::Widget>,
    lists: &[ListView],
    open: &[TaskView],
    prefs: &Prefs,
    current: &Nav,
    text: &str,
    tx: Tx,
) {
    let dialog = adw::Dialog::builder()
        .content_width(560)
        .content_height(480)
        .title("Quick Find")
        .build();
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Find views, lists and tasks")
        .hexpand(true)
        .build();
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    top.set_margin_top(12);
    top.set_margin_bottom(6);
    top.set_margin_start(12);
    top.set_margin_end(12);
    top.append(&search);

    let results = gtk::ListBox::new();
    results.add_css_class("quick-find-list");
    results.set_selection_mode(gtk::SelectionMode::Browse);
    let scroller = gtk::ScrolledWindow::builder()
        .child(&results)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&top);
    view.set_content(Some(&scroller));
    dialog.set_child(Some(&view));

    let hits: Rc<std::cell::RefCell<Vec<(gtk::ListBoxRow, Hit)>>> = Rc::default();
    let generation = Rc::new(Cell::new(0u64));
    let lists = lists.to_vec();
    let open = open.to_vec();
    let prefs = prefs.clone();
    let current = current.clone();
    // The sidebar's views first; typing finds the hidden ones too.
    let shown = prefs.sidebar_views();
    let mut navs = shown.clone();
    navs.extend(Nav::filters().into_iter().filter(|n| !shown.contains(n)));

    let fill = {
        let results = results.clone();
        let hits = hits.clone();
        let generation = generation.clone();
        Rc::new(move |q: String| {
            generation.set(generation.get() + 1);
            let this = generation.get();
            results.remove_all();
            hits.borrow_mut().clear();
            let q = q.trim().to_lowercase();
            let now = pickers::now();
            let matches = |s: &str| q.is_empty() || s.to_lowercase().contains(&q);

            let add = |row: gtk::ListBoxRow, hit: Hit| {
                results.append(&row);
                hits.borrow_mut().push((row, hit));
            };
            // Other words for a view count from two letters: "no" for "no date".
            let known_as = |n: &Nav| {
                q.chars().count() >= 2 && n.keywords().iter().any(|k| k.starts_with(q.as_str()))
            };
            // The inbox list's own name finds the Inbox view too.
            let alias = inbox_alias(&lists, &q);
            let named = |n: &Nav| *n == Nav::Inbox && alias.is_some();
            let views: Vec<&Nav> = navs
                .iter()
                .filter(|n| {
                    (matches(&n.title(&[])) || known_as(n) || named(n))
                        && (!q.is_empty() || shown.contains(n))
                })
                .collect();
            if !views.is_empty() {
                results.append(&header("Views"));
                for n in views {
                    let icon = ui::icon(n.icon(), 16);
                    icon.add_css_class(n.tint());
                    let title = bold(&n.title(&[]), &q);
                    let also = (!n.title(&[]).to_lowercase().contains(&q))
                        .then(|| {
                            n.keywords()
                                .iter()
                                .find(|k| k.starts_with(q.as_str()))
                                .copied()
                                .or(alias.filter(|_| named(n)))
                        })
                        .flatten()
                        .map(|k| format!("“{k}”"));
                    add(
                        result_row(icon.upcast(), &title, also.as_deref(), None),
                        Hit::Nav(n.clone()),
                    );
                }
            }
            let found_lists = list_hits(&lists, &q, &prefs, &current);
            if !found_lists.is_empty() {
                results.append(&header("Lists"));
                for (l, sub) in found_lists {
                    add(
                        result_row(ui::list_mark(&l, 16), &bold(&l.name, &q), sub, None),
                        Hit::Nav(Nav::List(l.href.clone())),
                    );
                }
            }
            // Nothing is selected until a query is typed or Down is pressed,
            // so Enter on an empty field closes instead of picking a view.
            if q.is_empty() {
                return;
            }
            let where_ = |t: &TaskView| match &t.task.due {
                Some(d) => format!("{} · {}", t.list_name, capitalize(&fmt::due_label(d, now))),
                None => t.list_name.clone(),
            };
            if let Some(level) = priority_query(&q) {
                let mut tasks: Vec<TaskView> = open
                    .iter()
                    .filter(|t| priority_level(t.task.priority) == level)
                    .cloned()
                    .collect();
                tasks = model::sorted(tasks, model::Sort::Due, pickers::zone());
                if !tasks.is_empty() {
                    results.append(&header(model::priority_name(level)));
                    for t in tasks.iter().take(40) {
                        add(task_row(t, "", &where_(t)), Hit::Task(t.href.clone()));
                    }
                }
            }
            let tasks: Vec<&TaskView> = open
                .iter()
                .filter(|t| {
                    matches(&t.task.summary) || t.task.description.as_deref().is_some_and(matches)
                })
                .take(40)
                .collect();
            if !tasks.is_empty() {
                results.append(&header("Tasks"));
                for t in tasks {
                    add(task_row(t, &q, &where_(t)), Hit::Task(t.href.clone()));
                }
            }
            select_first(&results);
            if q.chars().count() < 2 {
                if hits.borrow().is_empty() {
                    results.append(&no_matches());
                }
                return;
            }
            // Completed tasks are the daemon's to search.
            let (results, hits, generation) = (results.clone(), hits.clone(), generation.clone());
            let text = q.clone();
            let q = q.clone();
            crate::client::call(
                async move {
                    let q = Query {
                        text: Some(text),
                        limit: Some(20),
                        ..query(View::Completed)
                    };
                    crate::client::tasks(&q).await
                },
                move |r| {
                    if generation.get() != this {
                        return;
                    }
                    // A failed search counts as none: the rest was found here.
                    let done = r.unwrap_or_default();
                    if done.is_empty() {
                        // Said once the daemon has answered, so a hit among
                        // the completed tasks does not replace it.
                        if hits.borrow().is_empty() {
                            results.append(&no_matches());
                        }
                        return;
                    }
                    results.append(&header("Completed"));
                    for t in done {
                        let when = t
                            .task
                            .completed
                            .map(|c| {
                                capitalize(&fmt::day_label(
                                    c.with_timezone(&pickers::zone()).date_naive(),
                                    now.date_naive(),
                                ))
                            })
                            .unwrap_or_default();
                        let row = task_row(&t, &q, &format!("{} · done {when}", t.list_name));
                        results.append(&row);
                        hits.borrow_mut().push((row, Hit::Task(t.href.clone())));
                    }
                    select_first(&results);
                },
            );
        })
    };
    fill(String::new());
    // `search-changed` waits a moment for more keys, and Enter can come
    // sooner. Filling twice for one text would lose the row chosen in it.
    let filled = Rc::new(RefCell::new(String::new()));
    let follow = move |e: &gtk::SearchEntry| {
        let text = e.text().to_string();
        if filled.replace(text.clone()) != text {
            fill(text);
        }
    };
    search.connect_search_changed(follow.clone());
    let activate = {
        let hits = hits.clone();
        let dialog = dialog.clone();
        let tx = tx.clone();
        Rc::new(move |row: &gtk::ListBoxRow| {
            let hits = hits.borrow();
            let Some((_, hit)) = hits.iter().find(|(r, _)| r == row) else {
                return;
            };
            match hit {
                Hit::Nav(n) => tx.emit(Msg::Navigate(n.clone())),
                Hit::Task(h) => tx.emit(Msg::Reveal(h.clone())),
            }
            dialog.close();
        })
    };
    {
        let activate = activate.clone();
        results.connect_row_activated(move |_, row| activate(row));
    }
    {
        let results = results.clone();
        let activate = activate.clone();
        let dialog = dialog.clone();
        search.connect_activate(move |e| {
            follow(e);
            match results.selected_row() {
                Some(row) => activate(&row),
                None => {
                    dialog.close();
                }
            }
        });
    }
    {
        // A SearchEntry takes Esc as stop-search, so the dialog never sees it.
        let dialog = dialog.clone();
        search.connect_stop_search(move |_| {
            dialog.close();
        });
    }
    {
        // Arrows move through results while typing.
        let keys = gtk::EventControllerKey::new();
        let results = results.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            let step = match key {
                gdk::Key::Down => 1,
                gdk::Key::Up => -1,
                _ => return glib::Propagation::Proceed,
            };
            let mut i = results.selected_row().map_or(-1, |r| r.index());
            loop {
                i += step;
                match results.row_at_index(i) {
                    Some(r) if r.is_selectable() => {
                        results.select_row(Some(&r));
                        r.grab_focus();
                        search_focus_back(&r);
                        break;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
            glib::Propagation::Stop
        });
        search.add_controller(keys);
    }
    search.set_text(text);
    dialog.present(Some(parent));
    search.grab_focus();
}

fn select_first(results: &gtk::ListBox) {
    let mut i = 0;
    while let Some(r) = results.row_at_index(i) {
        if r.is_selectable() {
            results.select_row(Some(&r));
            return;
        }
        i += 1;
    }
}

/// Keep typing in the search field after moving the selection.
fn search_focus_back(row: &gtk::ListBoxRow) {
    if let Some(entry) = row
        .root()
        .and_then(|r| find_search(&r.upcast::<gtk::Widget>()))
    {
        entry.grab_focus();
    }
}

fn find_search(w: &gtk::Widget) -> Option<gtk::SearchEntry> {
    if let Some(s) = w.downcast_ref::<gtk::SearchEntry>() {
        return Some(s.clone());
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        if let Some(s) = find_search(&c) {
            return Some(s);
        }
        child = c.next_sibling();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(href: &str, name: &str) -> ListView {
        ListView {
            href: href.into(),
            name: name.into(),
            color: None,
            writable: true,
            inbox: false,
            open: 0,
            done: 0,
        }
    }

    fn inbox(href: &str, name: &str) -> ListView {
        ListView {
            inbox: true,
            ..list(href, name)
        }
    }

    fn hits(lists: &[ListView], q: &str, prefs: &Prefs) -> Vec<(String, Option<&'static str>)> {
        list_hits(lists, q, prefs, &Nav::Day)
            .into_iter()
            .map(|(l, caption)| (l.name.clone(), caption))
            .collect()
    }

    fn hit(name: &str, caption: Option<&'static str>) -> (String, Option<&'static str>) {
        (name.into(), caption)
    }

    /// The Inbox tile hidden, so the inbox list has a row like the others.
    fn without_the_tile() -> Prefs {
        let mut prefs = Prefs::default();
        prefs.hide_view(&Nav::Inbox);
        prefs
    }

    #[test]
    fn a_match_is_bold_only_where_lowercasing_moves_no_character() {
        assert_eq!(bold("Call the 은행", "은행"), "Call the <b>은행</b>");
        // İ grows by a byte and ẞ shrinks by one.
        assert_eq!(bold("İẞ", "ß"), "İẞ");
    }

    #[test]
    fn an_empty_query_leaves_archived_lists_out() {
        let lists = [
            inbox("/i/", "Inbox"),
            list("/w/", "Work"),
            list("/m/", "mail-digest"),
            list("/b/", "Mailbox"),
        ];
        let mut prefs = without_the_tile();
        prefs.archived.push("/m/".into());
        // In the sidebar's order, which is by name until a drag says other.
        assert_eq!(
            hits(&lists, "", &prefs),
            [hit("Inbox", None), hit("Mailbox", None), hit("Work", None)]
        );
        // A typed query finds it after the lists that are not hidden.
        assert_eq!(
            hits(&lists, "mail", &prefs),
            [hit("Mailbox", None), hit("mail-digest", Some("Archived"))]
        );
        assert_eq!(
            hits(&lists, "dig", &prefs),
            [hit("mail-digest", Some("Archived"))]
        );
        assert_eq!(hits(&lists, "zzz", &prefs), []);
        assert_eq!(
            hits(&lists, "", &without_the_tile()).len(),
            4,
            "nothing archived: all of them"
        );
    }

    #[test]
    fn finished_lists_are_found_by_name_and_say_so() {
        let counted = |href: &str, name: &str, open, done| ListView {
            open,
            done,
            ..list(href, name)
        };
        let lists = [
            inbox("/i/", "Inbox"),
            counted("/b/", "battery-log", 0, 4),
            counted("/a/", "asst", 3, 1),
            counted("/m/", "mail-digest", 0, 3),
        ];
        let mut prefs = Prefs::default();
        prefs.archived.push("/m/".into());
        // The toggle off: a finished list is a list like the others.
        assert_eq!(
            hits(&lists, "", &prefs),
            [hit("asst", None), hit("battery-log", None)]
        );
        prefs.hide_finished_lists = true;
        assert_eq!(hits(&lists, "", &prefs), [hit("asst", None)]);
        assert_eq!(
            hits(&lists, "a", &prefs),
            [
                hit("asst", None),
                hit("battery-log", Some("All done")),
                hit("mail-digest", Some("Archived"))
            ]
        );
        // The one on screen is not put away, so it has no caption.
        let open = Nav::List("/b/".into());
        let got = list_hits(&lists, "batt", &prefs, &open);
        assert_eq!(
            got.iter()
                .map(|(l, c)| (l.name.as_str(), *c))
                .collect::<Vec<_>>(),
            [("battery-log", None)]
        );
    }

    #[test]
    fn the_inbox_is_offered_once() {
        let lists = [
            inbox("/i/", "Inbox"),
            list("/w/", "Work"),
            list("/b/", "Inbox backlog"),
        ];
        let tile = Prefs::default();
        let no_tile = without_the_tile();
        // The tile is the inbox: no row among the lists.
        assert_eq!(
            hits(&lists, "", &tile),
            [hit("Inbox backlog", None), hit("Work", None)]
        );
        // Without the tile the list has its row, as the sidebar does.
        assert_eq!(
            hits(&lists, "", &no_tile),
            [
                hit("Inbox", None),
                hit("Inbox backlog", None),
                hit("Work", None)
            ]
        );
        // Typing finds it as the Inbox view (the Views group), never
        // again as a list; a list that merely has "inbox" in its name stays.
        for prefs in [&tile, &no_tile] {
            assert_eq!(hits(&lists, "inbox", prefs), [hit("Inbox backlog", None)]);
        }
        // A list that is the inbox under another name is found by it.
        let renamed = [list("/w/", "Work"), inbox("/p/", "Personal")];
        assert_eq!(inbox_alias(&renamed, "pers"), Some("Personal"));
        assert_eq!(hits(&renamed, "pers", &tile), []);
        assert_eq!(inbox_alias(&renamed, ""), None);
        assert_eq!(inbox_alias(&renamed, "work"), None);
        // The Inbox view's own name already finds it.
        assert_eq!(inbox_alias(&lists, "inb"), None);
    }
}
