mod backend;
mod operation;
enum Change {
    Refresh,
    Add,
    Toggle(backend::Remote),
    Message(String),
}
use backend::{Item, Sources};
use gtk::{
    Button, Label,
    Orientation::{Horizontal, Vertical},
    gio, glib,
    prelude::*,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use tupai::{TupaiApplication, TupaiCard, TupaiWindow};

const PAGE: usize = 32;
const APP_ID: &str = "io.delima.DelimaLibrary";
const ICON_NAME: &str = "delima-library";

#[derive(Default)]
struct Results {
    rows: Vec<Item>,
    errors: Vec<String>,
    pending: usize,
}

struct Library {
    window: TupaiWindow,
    search: gtk::SearchEntry,
    filter: gtk::DropDown,
    installed: gtk::ToggleButton,
    updates: gtk::ToggleButton,
    status_filter: gtk::DropDown,
    clear: Button,
    system: RefCell<Option<String>>,
    checking: Cell<bool>,
    sources: gtk::ToggleButton,
    refresh: Button,
    add: Button,
    status: Label,
    notice: Label,
    scroll: gtk::ScrolledWindow,
    list: gtk::Box,
    previous: Button,
    next: Button,
    offset: Cell<usize>,
    inventory: RefCell<Sources>,
    results: [RefCell<Results>; 3],
    busy: Cell<bool>,
    generation: Cell<u64>,
}

fn label(text: &str) -> Label {
    let l = Label::builder()
        .label(text)
        .xalign(0.)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    l.set_tooltip_text(Some(text));
    l
}

impl Library {
    fn new(app: &gtk::Application) -> Rc<Self> {
        let window = TupaiWindow::new(app, "Library");
        window.window().set_default_size(860, 650);
        let browse = gtk::ToggleButton::with_label("Browse");
        let installed = gtk::ToggleButton::with_label("Installed");
        let updates = gtk::ToggleButton::with_label("Updates");
        updates.set_group(Some(&browse));
        let sources = gtk::ToggleButton::with_label("Sources");
        installed.set_group(Some(&browse));
        sources.set_group(Some(&browse));
        browse.set_active(true);
        let tabs = gtk::Box::new(Horizontal, 4);
        tabs.append(&browse);
        tabs.append(&installed);
        tabs.append(&updates);
        window.header().pack_start(&tabs);
        let refresh = Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("Refresh packages and sources"));
        window.header().pack_end(&sources);
        window.header().pack_end(&refresh);
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search apps and packages")
            .hexpand(true)
            .build();
        let filter = gtk::DropDown::from_strings(&["All sources"]);
        let add = Button::with_label("Add Flathub");
        add.add_css_class("suggested-action");
        let tools = gtk::Box::new(Horizontal, 8);
        tools.append(&search);
        tools.append(&filter);
        let status_filter = gtk::DropDown::from_strings(&["All", "Installed", "Available"]);
        let clear = Button::with_label("Clear");
        tools.append(&status_filter);
        tools.append(&clear);
        tools.append(&add);
        window.content().append(&tools);
        let notice = Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.)
            .build();
        window.content().append(&notice);
        let list = gtk::Box::new(Vertical, 6);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        window.content().append(&scroll);
        let footer = gtk::Box::new(Horizontal, 6);
        let previous = Button::with_label("Previous");
        let next = Button::with_label("Next");
        let status = label("");
        footer.append(&status);
        footer.append(&previous);
        footer.append(&next);
        window.content().append(&footer);
        let ui = Rc::new(Self {
            window,
            search,
            filter,
            installed,
            updates,
            status_filter,
            clear,
            system: Default::default(),
            checking: Cell::default(),
            sources,
            refresh,
            add,
            status,
            notice,
            scroll,
            list,
            previous,
            next,
            offset: Cell::default(),
            inventory: RefCell::default(),
            results: Default::default(),
            busy: Cell::default(),
            generation: Cell::default(),
        });
        ui.clear.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| {
                ui.search.set_text("");
                ui.filter.set_selected(0);
                ui.status_filter.set_selected(0);
                ui.reset()
            }
        ));
        ui.status_filter.connect_selected_notify(glib::clone!(
            #[weak]
            ui,
            move |_| ui.reset()
        ));
        for tab in [&browse, &ui.installed, &ui.sources, &ui.updates] {
            tab.connect_toggled(glib::clone!(
                #[weak]
                ui,
                move |t| if t.is_active() {
                    ui.selectors();
                    ui.check_updates();
                    ui.reset()
                }
            ));
        }
        ui.search.connect_search_changed(glib::clone!(
            #[weak]
            ui,
            move |_| ui.reset()
        ));
        ui.filter.connect_selected_notify(glib::clone!(
            #[weak]
            ui,
            move |_| ui.reset()
        ));
        ui.previous.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| {
                ui.scroll.vadjustment().set_value(0.);
                ui.offset.set(ui.offset.get().saturating_sub(PAGE));
                ui.draw()
            }
        ));
        ui.next.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| {
                ui.scroll.vadjustment().set_value(0.);
                ui.offset.set(ui.offset.get() + PAGE);
                ui.draw()
            }
        ));
        ui.refresh.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| ui.reload(Change::Refresh)
        ));
        ui.add.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| ui.confirm()
        ));
        ui.reload(Change::Refresh);
        ui
    }

    fn confirm(self: &Rc<Self>) {
        let detail = format!(
            "Only your Flatpak installation will change. System-wide sources stay unchanged.\n\n{}",
            backend::FLATHUB
        );
        let dialog = gtk::AlertDialog::builder()
            .message("Add Flathub for me?")
            .detail(detail)
            .buttons(["Cancel", "Add Flathub"])
            .cancel_button(0)
            .default_button(0)
            .build();
        dialog.choose(
            Some(self.window.window()),
            None::<&gio::Cancellable>,
            glib::clone!(
                #[weak(rename_to=ui)]
                self,
                move |answer| if matches!(answer, Ok(1)) {
                    ui.reload(Change::Add)
                }
            ),
        );
    }

    fn confirm_toggle(self: &Rc<Self>, target: backend::Remote, action: &'static str) {
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let text = format!(
                "{}\n{}\n\n{} this Flatpak source? Installed apps will remain installed.",
                target.label(),
                target.url,
                action
            );
            if operation::review(&ui, "Change source", &text, Some(action)).await {
                ui.reload(Change::Toggle(target))
            }
        });
    }

    fn reload(self: &Rc<Self>, change: Change) {
        if self.busy.replace(true) {
            return;
        }
        self.generation.set(self.generation.get() + 1);
        self.refresh.set_sensitive(false);
        self.list.set_sensitive(false);
        self.add.set_sensitive(false);
        self.notice.set_visible(true);
        self.notice.set_text("Refreshing sources…");
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let inventory = gio::spawn_blocking(move || {
                let message = match change {
                    Change::Refresh => None,
                    Change::Message(text) => Some(Ok(text)),
                    Change::Add => Some(backend::add_flathub()),
                    Change::Toggle(remote) => Some(backend::toggle(&remote)),
                };
                let mut inventory = backend::sources();
                if let Some(result) = message {
                    inventory.issues.insert(
                        0,
                        result.unwrap_or_else(|e| format!("Source change failed · {e}")),
                    )
                }
                inventory
            })
            .await
            .unwrap();
            for result in &ui.results {
                result.replace(Results::default());
            }
            ui.checking.set(false);
            ui.system.replace(None);
            if inventory.native {
                ui.query(&[0, 1], "Pacman".into(), || {
                    backend::native().map(Vec::from)
                })
            }
            for scope in &inventory.scopes {
                let scope = scope.clone();
                ui.query(&[1], backend::scope_name(&scope), move || {
                    backend::installed(&scope).map(|v| vec![v])
                });
            }
            for remote in inventory.remotes.iter().filter(|r| r.enabled) {
                let remote = remote.clone();
                ui.query(&[0], remote.label(), move || {
                    backend::browse(&remote, false).map(|v| vec![v])
                });
            }
            ui.inventory.replace(inventory);
            ui.selectors();
            ui.busy.set(false);
            ui.list.set_sensitive(true);
            ui.add.set_sensitive(true);
            ui.check_updates();
            ui.reset();
        });
    }

    fn selectors(&self) {
        if self.sources.is_active() || self.updates.is_active() {
            return;
        }
        let inventory = self.inventory.borrow();
        let old = self
            .filter
            .selected_item()
            .and_downcast::<gtk::StringObject>()
            .map(|s| s.string());
        let mut names = vec!["All sources".to_owned()];
        names.extend(inventory.repos.iter().cloned());
        if self.installed.is_active() && inventory.native {
            names.push(backend::FOREIGN.into())
        }
        for r in &inventory.remotes {
            if r.enabled || self.installed.is_active() {
                names.push(r.label())
            }
        }
        let selected = names
            .iter()
            .position(|s| Some(s.as_str()) == old.as_deref())
            .unwrap_or(0);
        let choices = gtk::StringList::new(&[]);
        for name in names {
            choices.append(&name)
        }
        self.filter.set_model(Some(&choices));
        self.filter.set_selected(selected as u32);
    }

    fn check_updates(self: &Rc<Self>) {
        if self.busy.get() || !self.updates.is_active() || self.checking.replace(true) {
            return;
        }
        let inventory = self.inventory.borrow();
        if inventory.native {
            let generation = self.generation.get();
            let ui = self.clone();
            glib::spawn_future_local(async move {
                let text = gio::spawn_blocking(backend::system_updates)
                    .await
                    .unwrap()
                    .unwrap_or_else(|e| e);
                if generation == ui.generation.get() {
                    ui.system.replace(Some(text));
                    ui.draw()
                }
            });
        } else {
            self.system
                .replace(Some("Native backend unavailable.".into()));
        }
        for r in inventory.remotes.iter().filter(|r| r.enabled) {
            let r = r.clone();
            self.query(&[2], r.label(), move || {
                backend::browse(&r, true).map(|v| vec![v])
            });
        }
    }

    fn query(
        self: &Rc<Self>,
        indices: &[usize],
        source: String,
        job: impl FnOnce() -> Result<Vec<Vec<Item>>, String> + Send + 'static,
    ) {
        let generation = self.generation.get();
        let ui = self.clone();
        for &i in indices {
            self.results[i].borrow_mut().pending += 1
        }
        let indices = indices.to_vec();
        glib::spawn_future_local(async move {
            let data = gio::spawn_blocking(job).await.unwrap();
            if generation != ui.generation.get() {
                return;
            }
            let failure = data.as_ref().err().map(|e| format!("{source} · {e}"));
            let mut rows = data.unwrap_or_default().into_iter();
            for i in indices {
                let mut result = ui.results[i].borrow_mut();
                result.pending -= 1;
                if let Some(error) = &failure {
                    result.errors.push(error.clone())
                }
                if let Some(batch) = rows.next() {
                    if batch.first().is_some_and(|row| row.native) {
                        result.rows.extend(batch)
                    } else {
                        result.rows.splice(0..0, batch);
                    }
                }
            }
            ui.draw();
        });
    }

    fn reset(self: &Rc<Self>) {
        self.scroll.vadjustment().set_value(0.);
        self.offset.set(0);
        self.draw()
    }

    fn draw(self: &Rc<Self>) {
        let sources = self.sources.is_active();
        let local = self.installed.is_active();
        let updates = self.updates.is_active();
        let inventory = self.inventory.borrow();
        let result = self.results[if updates { 2 } else { local as usize }].borrow();
        let busy = self.busy.get();
        let no_remote = !inventory.remotes.iter().any(|r| r.enabled);
        let existing = inventory.remotes.iter().find(|r| r.user_flathub());
        self.refresh.set_sensitive(!busy);
        let catalog = !sources && !updates;
        self.search.set_visible(catalog);
        self.filter.set_visible(catalog);
        self.clear.set_visible(catalog);
        self.status_filter.set_visible(catalog && !local);
        self.add
            .set_visible(inventory.user_read && existing.is_none() && (sources || no_remote));
        if busy {
            return;
        }
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row)
        }
        let mut messages = inventory.issues.clone();
        if inventory.flatpak && no_remote && !local {
            messages.push(
                if existing.is_some() {
                    "No enabled Flatpak sources. Enable Flathub in Sources."
                } else {
                    "No enabled Flatpak sources."
                }
                .into(),
            )
        }
        self.previous.set_visible(false);
        self.next.set_visible(false);
        if sources {
            for repo in &inventory.repos {
                self.card(repo, "Pacman · Read-only", "System-wide");
            }
            for remote in &inventory.remotes {
                let card = TupaiCard::new();
                let top = gtk::Box::new(Horizontal, 6);
                let title = label(&remote.label());
                title.add_css_class("heading");
                top.append(&title);
                let action = if remote.enabled { "Disable" } else { "Enable" };
                let toggle = Button::with_label(action);
                let target = remote.clone();
                toggle.connect_clicked(glib::clone!(
                    #[weak(rename_to = ui)]
                    self,
                    move |_| ui.confirm_toggle(target.clone(), action)
                ));
                top.append(&toggle);
                card.add(&top);
                let url = Label::builder()
                    .label(&remote.url)
                    .selectable(true)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::Char)
                    .xalign(0.)
                    .build();
                let details = gtk::Expander::builder()
                    .label(if remote.enabled {
                        "Enabled · URL"
                    } else {
                        "Disabled · URL"
                    })
                    .child(&url)
                    .build();
                card.add(&details);
                self.list.append(card.widget());
            }
            self.status
                .set_text(&format!("{} Flatpak sources", inventory.remotes.len()));
        } else {
            messages.extend(result.errors.iter().cloned());

            if updates {
                let system = TupaiCard::new();
                let title = label("System updates");
                title.add_css_class("heading");
                system.add(&title);
                let info = Label::builder()
                    .label(backend::READ_ONLY)
                    .wrap(true)
                    .xalign(0.)
                    .build();
                system.add(&info);
                let text = self.system.borrow();
                let details = Label::builder()
                    .label(
                        text.as_deref()
                            .unwrap_or("Checking isolated pacman databases…"),
                    )
                    .selectable(true)
                    .xalign(0.)
                    .wrap(true)
                    .build();
                let scroll = gtk::ScrolledWindow::builder()
                    .child(&details)
                    .max_content_height(140)
                    .propagate_natural_height(true)
                    .build();
                system.add(&scroll);
                self.list.append(system.widget());
                let title = label("Flatpak updates");
                title.add_css_class("heading");
                self.list.append(&title);
            }
            let term = if updates {
                String::new()
            } else {
                self.search.text().to_string()
            };
            let filter = self
                .filter
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .map(|s| s.string());
            let selected = if updates || self.filter.selected() == 0 {
                None
            } else {
                filter.as_deref()
            };
            let matches = backend::ranked(
                &result.rows,
                &term,
                selected,
                if local || updates {
                    0
                } else {
                    self.status_filter.selected()
                },
            );
            let count = matches.len();
            let start = self.offset.get().min(count.saturating_sub(1) / PAGE * PAGE);
            self.offset.set(start);
            for row in matches.iter().skip(start).take(PAGE) {
                let badge = format!(
                    "{} · {}",
                    row.source(),
                    if updates {
                        "Update"
                    } else if row.installed {
                        "Installed"
                    } else {
                        "Available"
                    }
                );
                let card = self.card(&row.title, &row.detail, &badge);
                let details = Button::with_label("Details");
                let item = (*row).clone();
                details.connect_clicked(glib::clone!(
                    #[weak(rename_to=ui)]
                    self,
                    move |_| ui.details(item.clone())
                ));
                card.append(&details);
            }
            let end = (start + PAGE).min(count);
            self.previous.set_visible(count > PAGE);
            self.next.set_visible(count > PAGE);
            self.previous.set_sensitive(start > 0);
            self.next.set_sensitive(end < count);
            let mut summary = if count == 0 {
                if result.pending > 0 {
                    "Loading packages…"
                } else if !result.errors.is_empty() {
                    "Could not load all packages"
                } else if !term.trim().is_empty() {
                    "No matches. Try another search."
                } else if updates {
                    "No Flatpak updates available"
                } else if local {
                    "No installed packages found"
                } else {
                    "No packages available"
                }
                .to_owned()
            } else {
                format!("{}–{end} of {count}", start + 1)
            };
            if count > 0 && result.pending > 0 {
                summary.push_str(" · Loading more…")
            }
            self.status.set_text(&summary);
            if count == 0 {
                let empty = label(&summary);
                empty.set_xalign(0.5);
                empty.set_margin_top(48);
                self.list.append(&empty)
            }
        }
        self.notice.set_visible(!messages.is_empty());
        let full = messages.join("\n");
        self.notice.set_tooltip_text(Some(&full));
        self.notice
            .set_text(&full.lines().take(3).collect::<Vec<_>>().join("\n"));
    }

    fn card(&self, title: &str, detail: &str, source: &str) -> gtk::Box {
        let card = TupaiCard::new();
        let top = gtk::Box::new(Horizontal, 8);
        let name = label(title);
        name.add_css_class("heading");
        top.append(&name);
        let badge = label(source);
        badge.set_xalign(1.);
        badge.add_css_class("dim-label");
        top.append(&badge);
        card.add(&top);
        card.add(&label(detail));
        self.list.append(card.widget());
        top
    }
}

fn main() -> glib::ExitCode {
    let app = TupaiApplication::new(APP_ID);
    gtk::Window::set_default_icon_name(ICON_NAME);
    let current = RefCell::new(None::<Rc<Library>>);
    app.connect_activate(move |app, _| {
        // GtkApplication forwards a second launch to this instance. Keep the
        // original window and present it instead of relying on active_window,
        // which is None while the window is unfocused.
        if let Some(ui) = current.borrow().clone() {
            ui.window.present();
            return;
        }
        let ui = Library::new(app);
        ui.window.present();
        current.replace(Some(ui));
    });
    app.run()
}

#[cfg(test)]
mod tests {
    use super::{APP_ID, ICON_NAME};

    fn normalize_id(value: &str) -> String {
        value
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .map(|ch| ch.to_ascii_lowercase())
            .collect()
    }

    fn last_segment(value: &str) -> String {
        normalize_id(value.rsplit('.').next().unwrap_or(value))
    }

    fn app_ids_match(left: &str, right: &str) -> bool {
        normalize_id(left) == normalize_id(right) || last_segment(left) == last_segment(right)
    }

    #[test]
    fn application_identity_matches_desktop_entry_and_window_class() {
        let desktop = include_str!("../delima-library.desktop");
        assert!(desktop.contains("Name=Library"));
        assert!(desktop.contains("Exec=delima-library"));
        assert!(desktop.contains("TryExec=delima-library"));
        assert!(desktop.contains("Icon=delima-library"));
        assert_eq!(ICON_NAME, "delima-library");
        assert!(app_ids_match(APP_ID, "delima-library"));
        let wm_class = desktop
            .lines()
            .find_map(|line| line.strip_prefix("StartupWMClass="))
            .expect("StartupWMClass in desktop entry");
        assert_eq!(wm_class, APP_ID);
        assert!(app_ids_match(APP_ID, wm_class));
    }
}
