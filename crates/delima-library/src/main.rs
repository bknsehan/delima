mod backend;
use backend::{Item, NATIVE, Sources};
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
    results: [RefCell<Results>; 2],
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
        let sources = gtk::ToggleButton::with_label("Sources");
        installed.set_group(Some(&browse));
        sources.set_group(Some(&browse));
        browse.set_active(true);
        let tabs = gtk::Box::new(Horizontal, 4);
        tabs.append(&browse);
        tabs.append(&installed);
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
        for tab in [&browse, &ui.installed, &ui.sources] {
            tab.connect_toggled(glib::clone!(
                #[weak]
                ui,
                move |t| if t.is_active() {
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
            move |_| ui.reload(false)
        ));
        ui.add.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| ui.confirm()
        ));
        ui.reload(false);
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
                    ui.reload(true)
                }
            ),
        );
    }

    fn reload(self: &Rc<Self>, add: bool) {
        if self.busy.replace(true) {
            return;
        }
        self.generation.set(self.generation.get() + 1);
        self.refresh.set_sensitive(false);
        self.add.set_sensitive(false);
        self.notice.set_visible(true);
        self.notice.set_text(if add {
            "Adding Flathub for me…"
        } else {
            "Reading sources…"
        });
        self.reset();
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let (mut inventory, message) = gio::spawn_blocking(move || {
                let message = add.then(|| {
                    backend::add_flathub()
                        .unwrap_or_else(|e| format!("Could not add Flathub · {e}"))
                });
                (backend::sources(), message)
            })
            .await
            .unwrap();
            if let Some(message) = message {
                inventory.issues.insert(0, message)
            }
            let choices = gtk::StringList::new(&["All sources"]);
            for result in &ui.results {
                result.replace(Results::default());
            }
            if inventory.native {
                choices.append(NATIVE);
                for local in [false, true] {
                    ui.query(local, NATIVE.into(), move || backend::native(local))
                }
            }
            for scope in &inventory.scopes {
                let scope = scope.clone();
                ui.query(true, format!("Flatpak {scope}"), move || {
                    backend::installed(&scope)
                });
            }
            for remote in inventory.remotes.iter().filter(|r| r.enabled) {
                let remote = remote.clone();
                choices.append(&remote.label());
                ui.query(false, remote.label(), move || backend::browse(&remote));
            }
            ui.inventory.replace(inventory);
            ui.filter.set_model(Some(&choices));
            ui.filter.set_selected(0);
            ui.busy.set(false);
            ui.add.set_sensitive(true);
            ui.reset();
        });
    }

    fn query(
        self: &Rc<Self>,
        local: bool,
        source: String,
        job: impl FnOnce() -> Result<Vec<Item>, String> + Send + 'static,
    ) {
        let index = local as usize;
        let generation = self.generation.get();
        self.results[index].borrow_mut().pending += 1;
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let data = gio::spawn_blocking(job).await.unwrap();
            if generation != ui.generation.get() {
                return;
            }
            let mut result = ui.results[index].borrow_mut();
            result.pending -= 1;
            match data {
                Ok(rows) if source == NATIVE => result.rows.extend(rows),
                Ok(rows) => {
                    // Keep desktop apps ahead of the full native package catalog.
                    let pos = result.rows.partition_point(|row| row.source != NATIVE);
                    result.rows.splice(pos..pos, rows);
                }
                Err(e) => result.errors.push(format!("{source} · {e}")),
            }
            drop(result);
            ui.draw();
        });
    }

    fn reset(&self) {
        self.scroll.vadjustment().set_value(0.);
        self.offset.set(0);
        self.draw()
    }

    fn draw(&self) {
        let sources = self.sources.is_active();
        let local = self.installed.is_active();
        let inventory = self.inventory.borrow();
        let result = self.results[local as usize].borrow();
        let busy = self.busy.get();
        let no_remote = !inventory.remotes.iter().any(|r| r.enabled);
        let existing = inventory.remotes.iter().find(|r| r.user_flathub());
        self.refresh
            .set_sensitive(!busy && self.results.iter().all(|r| r.borrow().pending == 0));
        self.search.set_visible(!sources);
        self.filter.set_visible(!sources && !local);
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
                    "No enabled Flatpak sources. Your Flathub entry is disabled."
                } else {
                    "No enabled Flatpak sources."
                }
                .into(),
            )
        }
        self.previous.set_visible(false);
        self.next.set_visible(false);
        if sources {
            if inventory.native {
                self.card("Pacman", "Arch packages · Local databases", "Read-only")
            }
            for remote in &inventory.remotes {
                let card = TupaiCard::new();
                let title = label(&remote.label());
                title.add_css_class("heading");
                card.add(&title);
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
            let term = self.search.text().to_lowercase();
            let words = term.split_whitespace().collect::<Vec<_>>();
            let filter = self
                .filter
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .map(|s| s.string());
            let matches: Vec<_> = result
                .rows
                .iter()
                .filter(|r| {
                    (local || self.filter.selected() == 0 || filter.as_deref() == Some(&r.source))
                        && words.iter().all(|t| r.search.contains(*t))
                })
                .collect();
            let count = matches.len();
            let start = self.offset.get();
            for row in matches.iter().skip(start).take(PAGE) {
                self.card(&row.title, &row.detail, &row.source)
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

    fn card(&self, title: &str, detail: &str, source: &str) {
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
    }
}

fn main() -> glib::ExitCode {
    let app = TupaiApplication::new("io.delima.DelimaLibrary");
    gtk::Window::set_default_icon_name("delima-library");
    let current = RefCell::new(None::<Rc<Library>>);
    app.connect_activate(move |app, _| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        let ui = Library::new(app);
        ui.window.present();
        current.replace(Some(ui));
    });
    app.run()
}
