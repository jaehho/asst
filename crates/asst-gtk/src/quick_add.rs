//! `asst-gtk quick-add`: a layer-shell popup with the window's add card.
//! Type with quick-add syntax or use the buttons; Enter adds and closes,
//! Shift+Enter (or Keep adding, Ctrl+K) adds and stays, Esc closes. Run it
//! again while open to close it.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use asst_core::api::{Added, ListView, Settings};
use asst_core::config::APP_ID;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use relm4::gtk::prelude::*;
use relm4::gtk::{self, gdk, glib};
use relm4::{Component, ComponentParts, ComponentSender, RelmApp};
use tokio::time::{sleep, timeout};
use zbus::Variant;

use crate::addcard::{AddCard, Sent, Target};
use crate::client;
use crate::prefs::Prefs;
use crate::window::{LEAVE_WAIT, QUIT_WAIT};

pub fn run() {
    let app = RelmApp::new("dev.jaeho.Asst.QuickAdd")
        .with_args(Vec::new())
        .visible_on_activate(false);
    relm4::set_global_css(crate::CSS);
    app.run::<QuickAdd>(());
}

/// The list quick add added to last: a file of its own, since the window
/// writes `window.toml` whole and would lose it.
fn last_list_path() -> PathBuf {
    asst_core::config::state_dir().join("quick-add-list")
}

/// Tell him of a task refused once the popup is closed. A notification, since
/// the popup takes the keyboard from whatever he types in by then.
async fn tell_refused(title: &str, why: &str) -> zbus::Result<()> {
    let hints = HashMap::from([("desktop-entry", Variant::from(APP_ID))]);
    let summary = format!("Not added: {title}");
    let body = glib::markup_escape_text(why);
    let no_actions: &[&str] = &[];
    zbus::Connection::session()
        .await?
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "asst",
                0u32,
                APP_ID,
                summary,
                body.as_str(),
                no_actions,
                hints,
                -1i32,
            ),
        )
        .await
        .map(|_| ())
}

pub struct QuickAdd {
    /// The colors the lists wear, for the next one's.
    colors: Vec<String>,
    keep_open: Rc<Cell<bool>>,
    /// The text of each task refused once the popup was closed, and why.
    /// Not those still unanswered as it quits, which asstd may have taken.
    refused_late: Vec<(String, String)>,
}

pub struct Widgets {
    card: Rc<AddCard>,
    status: gtk::Label,
}

#[derive(Debug)]
pub enum Msg {
    Add(Box<Sent>),
    MakeList(String),
    Close,
}

#[derive(Debug)]
pub enum Cmd {
    Lists(client::Result<Vec<ListView>>),
    Settings(client::Result<Settings>),
    ListMade(client::Result<ListView>),
    Added(Box<Sent>, client::Result<Box<Added>>),
    /// Closed, and whether asstd answered all that was sent.
    Closed(bool),
}

impl Component for QuickAdd {
    type Init = ();
    type Input = Msg;
    type Output = ();
    type CommandOutput = Cmd;
    type Root = gtk::Window;
    type Widgets = Widgets;

    fn init_root() -> gtk::Window {
        crate::load_icons();
        let window = gtk::Window::builder()
            .title("Add a task")
            .default_width(680)
            .resizable(false)
            .build();
        window.add_css_class("asst-quick-add");
        window.init_layer_shell();
        window.set_namespace(Some("asst-quick-add"));
        if crate::devel::enabled() {
            // A scripted check must not take the keyboard from whoever is typing.
            window.set_layer(Layer::Top);
            window.set_keyboard_mode(KeyboardMode::None);
        } else {
            window.set_layer(Layer::Overlay);
            window.set_keyboard_mode(KeyboardMode::Exclusive);
        }
        window.set_anchor(Edge::Top, true);
        window.set_margin(Edge::Top, 160);
        window
    }

    fn init(_: (), root: gtk::Window, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let card = {
            let (add, close) = (sender.clone(), sender.clone());
            AddCard::new(
                move |sent| add.input(Msg::Add(Box::new(sent))),
                move || close.input(Msg::Close),
            )
        };
        {
            let sender = sender.clone();
            card.on_create_list(move |name| sender.input(Msg::MakeList(name)));
        }
        card.root.add_css_class("quick-add-card");
        card.open(Target::Anywhere);
        card.show_keep();
        let prefs = Prefs::load();
        crate::ui::set_list_icons(&prefs.list_icons);
        card.set_defaults(prefs.default_priority, prefs.read_dates);

        let status = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .margin_start(24)
            .margin_end(24)
            .build();
        status.add_css_class("quick-add-status");
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&card.root);
        content.append(&status);
        root.set_child(Some(&content));

        let keep_open = Rc::new(Cell::new(false));
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let sender = sender.clone();
            let card = card.clone();
            let keep_open = keep_open.clone();
            let root = root.clone();
            keys.connect_key_pressed(move |_, key, _, state| {
                let in_popover = gtk::prelude::GtkWindowExt::focus(&root)
                    .is_some_and(|f| f.ancestor(gtk::Popover::static_type()).is_some());
                // The list suggestions under the title take their own keys.
                let in_popover = in_popover || card.suggesting();
                match key {
                    gdk::Key::Escape if !in_popover => {
                        sender.input(Msg::Close);
                        glib::Propagation::Stop
                    }
                    gdk::Key::Return | gdk::Key::KP_Enter
                        if !in_popover
                            && gtk::prelude::GtkWindowExt::focus(&root)
                                .is_some_and(|f| f.is::<gtk::Text>()) =>
                    {
                        // Only for an add that goes: a refused one has no
                        // answer to reset it.
                        if card.submit() {
                            keep_open.set(
                                state.contains(gdk::ModifierType::SHIFT_MASK)
                                    || card.keeps_adding(),
                            );
                        }
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
        }
        root.add_controller(keys);

        // Launched again while open: close (the bind toggles).
        let activations = Cell::new(0u32);
        {
            let sender = sender.clone();
            relm4::main_application().connect_activate(move |_| {
                activations.set(activations.get() + 1);
                if activations.get() > 1 {
                    sender.input(Msg::Close);
                }
            });
        }
        root.present();
        card.focus();
        sender.oneshot_command(async { Cmd::Lists(client::lists().await) });
        sender.oneshot_command(async { Cmd::Settings(client::settings().await) });

        ComponentParts {
            model: QuickAdd {
                colors: Vec::new(),
                keep_open,
                refused_late: Vec::new(),
            },
            widgets: Widgets { card, status },
        }
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Widgets,
        msg: Msg,
        sender: ComponentSender<Self>,
        root: &gtk::Window,
    ) {
        match msg {
            Msg::Add(sent) => {
                let added = client::add(&sent.spec);
                sender.oneshot_command(async move { Cmd::Added(sent, added.await.map(Box::new)) });
            }
            Msg::MakeList(name) => {
                let color = crate::ui::unused_color(self.colors.iter().map(|c| Some(c.as_str())));
                sender.oneshot_command(async move {
                    Cmd::ListMade(
                        client::create_list(&asst_core::api::ListSpec {
                            name,
                            color: Some(color.to_string()),
                        })
                        .await,
                    )
                });
            }
            Msg::Close if widgets.card.awaits_answer() => {
                root.set_visible(false);
                // What waits in line behind a slow answer still goes, as it
                // does when the window quits.
                let settled = client::settled();
                sender.oneshot_command(async move {
                    let mut settled = pin!(settled);
                    let answered = timeout(QUIT_WAIT, &mut settled).await.is_ok();
                    if !answered {
                        client::leave();
                        let _ = timeout(LEAVE_WAIT, settled).await;
                    }
                    Cmd::Closed(answered)
                });
            }
            Msg::Close => relm4::main_application().quit(),
        }
    }

    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Widgets,
        cmd: Cmd,
        sender: ComponentSender<Self>,
        root: &gtk::Window,
    ) {
        let say = |text: &str, error: bool| {
            widgets.status.set_text(text);
            widgets.status.set_visible(true);
            if error {
                widgets.status.add_css_class("error");
            } else {
                widgets.status.remove_css_class("error");
            }
        };
        match cmd {
            Cmd::ListMade(Ok(list)) => {
                self.colors.extend(list.color.clone());
                widgets.card.list_made(&list);
            }
            Cmd::ListMade(Err(e)) => {
                widgets.card.list_failed();
                say(&e, true);
            }
            Cmd::Lists(Ok(lists)) => {
                self.colors = lists.iter().filter_map(|l| l.color.clone()).collect();
                let prefs = Prefs::load();
                widgets
                    .card
                    .set_lists(&lists, &prefs.archived, prefs.sunday_first);
                let last = std::fs::read_to_string(last_list_path()).unwrap_or_default();
                if prefs.remember_list && lists.iter().any(|l| l.href == last.trim() && l.writable)
                {
                    widgets
                        .card
                        .set_target(Target::List(last.trim().to_string()));
                }
            }
            Cmd::Lists(Err(e)) => say(&e, true),
            // An asstd that doesn't answer is said by the lists.
            Cmd::Settings(settings) => {
                if let Ok(s) = settings {
                    widgets.card.set_default_reminder(s.default_reminder());
                }
            }
            Cmd::Closed(true) if widgets.card.awaits_answer() => {
                // The answer is there, and its message comes after this one.
                sender.oneshot_command(async {
                    sleep(Duration::from_millis(20)).await;
                    Cmd::Closed(true)
                });
            }
            Cmd::Closed(answered) if !self.refused_late.is_empty() => {
                let refused = std::mem::take(&mut self.refused_late);
                sender.oneshot_command(async move {
                    for (title, why) in refused {
                        let told = timeout(LEAVE_WAIT, tell_refused(&title, &why)).await;
                        if !matches!(told, Ok(Ok(()))) {
                            eprintln!("asst-gtk: not added, nor told: {title}: {why}: {told:?}");
                        }
                    }
                    Cmd::Closed(answered)
                });
            }
            Cmd::Closed(_) => relm4::main_application().quit(),
            Cmd::Added(sent, result) => {
                if result.is_ok() {
                    widgets.card.taken(&sent);
                }
                if let Ok(added) = &result
                    && Prefs::load().remember_list
                {
                    let path = last_list_path();
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let _ = std::fs::write(&path, &added.task.list);
                }
                match result {
                    Ok(_) if !self.keep_open.get() && widgets.card.finished() => {
                        relm4::main_application().quit();
                    }
                    Ok(added) if added.existed => say(
                        &format!("Already there: “{}”", added.task.task.summary),
                        false,
                    ),
                    Ok(added) => say(
                        &format!(
                            "Added “{}” to {}",
                            added.task.task.summary, added.task.list_name
                        ),
                        false,
                    ),
                    Err(e) => {
                        if !root.is_visible() && e != client::LEFT {
                            let title = sent.spec.text.clone();
                            self.refused_late.push((title, e.clone()));
                        }
                        widgets.card.put_back(*sent);
                        say(&e, true);
                    }
                }
                if !widgets.card.awaits_answer() {
                    self.keep_open.set(false);
                }
            }
        }
    }
}
