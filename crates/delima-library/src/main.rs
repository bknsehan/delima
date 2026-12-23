mod backend;
mod native;
mod operation;
enum Change {
    Refresh,
    Add,
    Toggle(backend::Remote),
    Message(String),
}
use backend::{Item, Sources, Target};
use gtk::{
    Align, Button, CheckButton, Label,
    Orientation::{Horizontal, Vertical},
    gio, glib,
    prelude::*,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
};
use tupai::{TupaiApplication, TupaiCard, TupaiWindow};

const PAGE: usize = 32;
const APP_ID: &str = "io.delima.DelimaLibrary";
const ICON_NAME: &str = "delima-library";
const HEADER_TITLE_MIN_WIDTH: i32 = 720;

#[derive(Default)]
struct Results {
    rows: Vec<Item>,
    errors: Vec<String>,
    pending: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(usize)]
enum Page {
    #[default]
    Browse,
    Installed,
    Sources,
    System,
    Flatpak,
}

impl Page {
    const ALL: [Self; 5] = [
        Self::Browse,
        Self::Installed,
        Self::Sources,
        Self::System,
        Self::Flatpak,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Browse => "browse",
            Self::Installed => "installed",
            Self::Sources => "sources",
            Self::System => "system",
            Self::Flatpak => "flatpak",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// One page's scroll container and remembered view state. The scroll
/// adjustment must never be shared between pages: a stale content height from
/// Browse is what used to leave a blank tail in Updates.
struct PageView {
    scroll: gtk::ScrolledWindow,
    list: gtk::Box,
    offset: Cell<usize>,
    position: Cell<f64>,
    dirty: Cell<bool>,
    status: RefCell<String>,
    bulk_targets: RefCell<Vec<Target>>,
    paginated: Cell<bool>,
    can_previous: Cell<bool>,
    can_next: Cell<bool>,
}

impl PageView {
    fn new() -> Self {
        let list = gtk::Box::new(Vertical, 6);
        list.set_valign(Align::Start);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .build();
        Self {
            scroll,
            list,
            offset: Cell::default(),
            position: Cell::default(),
            dirty: Cell::new(true),
            status: RefCell::default(),
            bulk_targets: RefCell::default(),
            paginated: Cell::default(),
            can_previous: Cell::default(),
            can_next: Cell::default(),
        }
    }
}

#[derive(Default)]
struct SystemUpdates {
    rows: Vec<backend::SystemUpdate>,
    error: Option<String>,
    loaded: bool,
}

#[derive(Default)]
struct Selection {
    targets: HashSet<Target>,
}

impl Selection {
    fn contains(&self, target: &Target) -> bool {
        self.targets.contains(target)
    }

    fn len(&self) -> usize {
        self.targets.len()
    }

    fn toggle(&mut self, target: Target, selected: bool) {
        if selected {
            self.targets.insert(target);
        } else {
            self.targets.remove(&target);
        }
    }

    fn clear(&mut self) {
        self.targets.clear();
    }

    fn remove_targets(&mut self, targets: &[Target]) {
        for target in targets {
            self.targets.remove(target);
        }
    }

    fn sorted(&self) -> Vec<Target> {
        let mut targets: Vec<Target> = self.targets.iter().cloned().collect();
        targets.sort();
        targets
    }

    fn summary(&self) -> String {
        if self.targets.is_empty() {
            return "0 selected".into();
        }
        let groups = backend::group_targets(&self.sorted());
        let parts = groups
            .iter()
            .map(|(scope, items)| format!("{}: {}", backend::scope_name(scope), items.len()))
            .collect::<Vec<_>>()
            .join(" · ");
        format!("{} selected · {parts}", self.targets.len())
    }

    /// Drops selections whose rows vanished or stopped being eligible after a
    /// refresh. A view that has never loaded cannot prove a selection stale.
    fn prune(&mut self, install_loaded: bool, update_loaded: bool, available: &HashSet<Target>) {
        self.targets.retain(|target| match target.action {
            "install" => !install_loaded || available.contains(target),
            "update" => !update_loaded || available.contains(target),
            _ => true,
        });
    }
}

struct Library {
    window: TupaiWindow,
    search: gtk::SearchEntry,
    filter: gtk::DropDown,
    installed: gtk::ToggleButton,
    updates: gtk::ToggleButton,
    status_filter: gtk::DropDown,
    clear: Button,
    system: RefCell<SystemUpdates>,
    checking: Cell<bool>,
    sources: gtk::ToggleButton,
    refresh: Button,
    add: Button,
    selection_bar: gtk::Box,
    selection_label: Label,
    clear_selection: Button,
    apply_selection: Button,
    status: Label,
    progress: Label,
    spinner: gtk::Spinner,
    select_all: Button,
    notice: Label,
    updates_tabs: gtk::Box,
    review_upgrade: Button,
    system_tab: gtk::ToggleButton,
    flatpak_tab: gtk::ToggleButton,
    stack: gtk::Stack,
    views: [PageView; 5],
    current_page: Cell<Page>,
    previous: Button,
    next: Button,
    inventory: RefCell<Sources>,
    results: [RefCell<Results>; 3],
    loaded: [Cell<bool>; 3],
    selection: RefCell<Selection>,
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

fn wrap_label(text: &str, selectable: bool) -> Label {
    // A selectable label takes focus automatically and GTK then selects all
    // of its text, which paints an accent block over the first row. Mouse
    // selection still works; keyboard focus belongs to real controls.
    Label::builder()
        .label(text)
        .selectable(selectable)
        .can_focus(false)
        .xalign(0.)
        .yalign(0.)
        .hexpand(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build()
}

fn progress_label() -> Label {
    Label::builder()
        .label(" ")
        .xalign(0.)
        .hexpand(true)
        .single_line_mode(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .lines(1)
        .build()
}

fn header_title_visible(width: i32) -> bool {
    width >= HEADER_TITLE_MIN_WIDTH
}

/// Applies one installation's result to the shared selection state. Only a
/// completed transaction clears its targets; cancellation and failure keep
/// them selected for retry, and other installations stay untouched.
fn record_outcome(
    selection: &RefCell<Selection>,
    items: &[Target],
    label: &str,
    result: Result<String, String>,
) -> String {
    match result {
        Ok(message) if message == "Cancelled" => format!("{label} · Cancelled"),
        Ok(message) => {
            selection.borrow_mut().remove_targets(items);
            format!("{label} · {message}")
        }
        Err(error) => format!("{label} · Flatpak failed · {error}"),
    }
}

/// Deduplicates selected native package names while preserving order so
/// selecting the same package from two repos only submits one target.
fn native_package_names(items: &[Target]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut packages = Vec::new();
    for target in items {
        if seen.insert(target.reference.clone()) {
            packages.push(target.reference.clone());
        }
    }
    packages
}

/// Applies a native system-package result to the shared selection. Only a
/// completed transaction clears its targets; cancellation and failure keep
/// them selected for retry.
fn record_native_outcome(
    selection: &RefCell<Selection>,
    items: &[Target],
    result: Result<native::Outcome, String>,
) -> String {
    let label = backend::scope_name(backend::NATIVE_SCOPE);
    let count = native_package_names(items).len();
    match result {
        Ok(native::Outcome::Applied) => {
            selection.borrow_mut().remove_targets(items);
            format!(
                "{label} · {count} selected package{} applied.",
                if count == 1 { "" } else { "s" }
            )
        }
        Ok(native::Outcome::Empty) => format!("{label} · No pending changes."),
        Ok(native::Outcome::Cancelled) => {
            format!("{label} · Cancelled. No package data was changed.")
        }
        Ok(native::Outcome::Changed) => {
            format!("{label} · The resolved plan kept changing. Review again.")
        }
        Err(error) => format!("{label} · Failed · {error}"),
    }
}

impl Library {
    fn new(app: &gtk::Application) -> Rc<Self> {
        let ui = Self::build(app);
        ui.reload(Change::Refresh);
        ui
    }

    fn build(app: &gtk::Application) -> Rc<Self> {
        let window = TupaiWindow::new(app, "Library");
        window.window().set_default_size(860, 650);
        let content = gtk::Box::new(Vertical, 10);
        window.content().append(&content);
        content.set_margin_start(16);
        content.set_margin_end(16);
        content.set_margin_top(12);
        content.set_margin_bottom(10);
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
        let status_filter = gtk::DropDown::from_strings(&["All", "Installed", "Available"]);
        let clear = Button::with_label("Clear");
        // A wrapping options row keeps the filters and actions reachable at
        // narrow widths instead of clipping them or pushing the window wider.
        let options = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .activate_on_single_click(false)
            .homogeneous(false)
            .column_spacing(8)
            .row_spacing(6)
            .min_children_per_line(1)
            .max_children_per_line(4)
            .build();
        options.insert(&filter, -1);
        options.insert(&status_filter, -1);
        options.insert(&clear, -1);
        options.insert(&add, -1);
        let tools = gtk::Box::new(Vertical, 8);
        tools.append(&search);
        tools.append(&options);
        content.append(&tools);

        let selection_bar = gtk::Box::new(Horizontal, 8);
        let selection_label = label("0 selected");
        selection_label.add_css_class("dim-label");
        selection_label.set_hexpand(true);
        selection_label.set_wrap(true);
        selection_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        let clear_selection = Button::with_label("Clear selection");
        let apply_selection = Button::with_label("Review selected…");
        apply_selection.add_css_class("suggested-action");
        selection_bar.append(&selection_label);
        selection_bar.append(&clear_selection);
        selection_bar.append(&apply_selection);
        selection_bar.set_visible(false);
        content.append(&selection_bar);

        let notice = Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .lines(3)
            .xalign(0.)
            .build();
        content.append(&notice);
        let updates_tabs = gtk::Box::new(Horizontal, 4);

        let system_tab = gtk::ToggleButton::with_label("System");
        let flatpak_tab = gtk::ToggleButton::with_label("Flatpak");
        system_tab.add_css_class("tupai-flat");
        flatpak_tab.add_css_class("tupai-flat");
        flatpak_tab.set_group(Some(&system_tab));
        system_tab.set_active(true);
        updates_tabs.append(&system_tab);
        updates_tabs.append(&flatpak_tab);
        let review_upgrade = Button::with_label("Review upgrade…");
        review_upgrade.set_hexpand(true);
        review_upgrade.set_halign(Align::End);
        review_upgrade.add_css_class(tupai::style::PRIMARY);
        review_upgrade.set_visible(false);
        review_upgrade.set_tooltip_text(Some(
            "Refresh sync databases and review the full system upgrade",
        ));
        updates_tabs.append(&review_upgrade);
        updates_tabs.set_visible(false);
        content.append(&updates_tabs);
        let views = std::array::from_fn(|_| PageView::new());
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::None)
            .vexpand(true)
            .hexpand(true)
            .build();
        for page in Page::ALL {
            stack.add_named(&views[page.index()].scroll, Some(page.id()));
        }
        content.append(&stack);
        let footer = gtk::Box::new(Horizontal, 6);
        let previous = Button::with_label("Previous");
        let next = Button::with_label("Next");
        let status = label("");
        let progress = progress_label();
        let spinner = gtk::Spinner::new();
        spinner.set_visible(false);
        spinner.set_size_request(20, 20);
        spinner.set_valign(Align::Center);
        spinner.update_property(&[gtk::accessible::Property::Label("Loading")]);
        let select_all = Button::with_label("Select all");
        select_all.set_visible(false);
        footer.append(&spinner);
        footer.append(&status);
        footer.append(&progress);
        footer.append(&select_all);
        footer.append(&previous);
        footer.append(&next);
        content.append(&footer);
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
            selection_bar,
            selection_label,
            clear_selection,
            apply_selection,
            status,
            progress,
            spinner,
            select_all,
            notice,
            updates_tabs,
            review_upgrade,
            system_tab,
            flatpak_tab,
            stack,
            views,
            current_page: Cell::default(),
            previous,
            next,
            inventory: RefCell::default(),
            results: Default::default(),
            loaded: Default::default(),
            selection: Default::default(),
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
                ui.reset_catalog()
            }
        ));
        ui.status_filter.connect_selected_notify(glib::clone!(
            #[weak]
            ui,
            move |_| ui.reset_catalog()
        ));
        for tab in [&browse, &ui.installed, &ui.sources, &ui.updates] {
            tab.connect_toggled(glib::clone!(
                #[weak]
                ui,
                move |t| if t.is_active() {
                    ui.selectors();
                    ui.check_updates();
                    ui.show_page()
                }
            ));
        }
        for tab in [&ui.system_tab, &ui.flatpak_tab] {
            tab.connect_toggled(glib::clone!(
                #[weak]
                ui,
                move |t| if t.is_active() {
                    ui.show_page()
                }
            ));
        }
        ui.search.connect_search_changed(glib::clone!(
            #[weak]
            ui,
            move |_| ui.reset_catalog()
        ));
        ui.filter.connect_selected_notify(glib::clone!(
            #[weak]
            ui,
            move |_| ui.reset_catalog()
        ));
        ui.previous.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| ui.change_page(-1)
        ));
        ui.next.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| ui.change_page(1)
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
        ui.select_all.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| ui.toggle_bulk()
        ));
        ui.clear_selection.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| {
                ui.selection.borrow_mut().clear();
                ui.redraw_selection();
            }
        ));
        ui.apply_selection.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| ui.apply_selected()
        ));
        ui.review_upgrade.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| ui.start_system_upgrade()
        ));
        // The centre title competes with the tab strip in a narrow header.
        // Keep it when there is room and reclaim that width otherwise.
        let header_window = ui.window.clone();
        ui.window.window().add_tick_callback(move |widget, _| {
            let show = header_title_visible(widget.width());
            if header_window.header().title_visible() != show {
                header_window.header().set_title_visible(show);
            }
            glib::ControlFlow::Continue
        });
        ui
    }

    fn set_progress(&self, text: &str) {
        let text = text.trim_end_matches('\n');
        if text.is_empty() {
            self.progress.set_text(" ");
            self.progress.set_tooltip_text(None);
        } else {
            self.progress.set_text(text);
            self.progress.set_tooltip_text(Some(text));
        }
    }

    fn active_page(&self) -> Page {
        if self.sources.is_active() {
            Page::Sources
        } else if self.updates.is_active() {
            if self.flatpak_tab.is_active() {
                Page::Flatpak
            } else {
                Page::System
            }
        } else if self.installed.is_active() {
            Page::Installed
        } else {
            Page::Browse
        }
    }

    fn view(&self, page: Page) -> &PageView {
        &self.views[page.index()]
    }

    fn show_page(self: &Rc<Self>) {
        let next = self.active_page();
        let old = self.current_page.replace(next);
        if old != next {
            let old_view = self.view(old);
            old_view.position.set(old_view.scroll.vadjustment().value());
        }
        self.stack.set_visible_child_name(next.id());
        self.draw();
        if old != next {
            self.restore_position(next);
        }
    }

    fn restore_position(&self, page: Page) {
        let value = self.view(page).position.get();
        if value <= 0.0 {
            return;
        }
        let scroll = self.view(page).scroll.clone();
        glib::idle_add_local_once(move || {
            let adjustment = scroll.vadjustment();
            let max = (adjustment.upper() - adjustment.page_size()).max(0.0);
            adjustment.set_value(value.min(max));
        });
    }

    fn reset_page(&self, page: Page) {
        let view = self.view(page);
        view.offset.set(0);
        view.position.set(0.0);
        view.scroll.vadjustment().set_value(0.0);
        view.dirty.set(true);
    }

    fn reset_catalog(self: &Rc<Self>) {
        self.reset_page(Page::Browse);
        self.reset_page(Page::Installed);
        self.draw();
    }

    fn reset_all_views(&self) {
        for page in Page::ALL {
            self.reset_page(page);
        }
    }

    fn change_page(self: &Rc<Self>, delta: isize) {
        let page = self.active_page();
        let view = self.view(page);
        let current = view.offset.get();
        let next = if delta < 0 {
            current.saturating_sub(PAGE)
        } else {
            current + PAGE
        };
        if next == current {
            return;
        }
        view.offset.set(next);
        view.position.set(0.0);
        view.scroll.vadjustment().set_value(0.0);
        view.dirty.set(true);
        self.draw();
    }

    fn apply_footer(&self, page: Page) {
        let view = self.view(page);
        self.status.set_text(&view.status.borrow());
        self.previous.set_visible(view.paginated.get());
        self.next.set_visible(view.paginated.get());
        self.previous.set_sensitive(view.can_previous.get());
        self.next.set_sensitive(view.can_next.get());
    }

    fn set_footer(
        &self,
        page: Page,
        status: String,
        paginated: bool,
        can_previous: bool,
        can_next: bool,
    ) {
        let view = self.view(page);
        view.status.replace(status);
        view.paginated.set(paginated);
        view.can_previous.set(can_previous);
        view.can_next.set(can_next);
        self.apply_footer(page);
    }

    fn redraw_selection(self: &Rc<Self>) {
        // Cached rows own their checkboxes, including on the inactive tab.
        for page in [Page::Browse, Page::Flatpak] {
            self.view(page).dirty.set(true);
        }
        self.draw();
    }

    fn toggle_bulk(self: &Rc<Self>) {
        if self.busy.get() || !self.select_all.is_sensitive() {
            return;
        }
        {
            let targets = self.view(self.active_page()).bulk_targets.borrow();
            let mut selection = self.selection.borrow_mut();
            let select = !targets.iter().all(|t| selection.contains(t));
            for target in targets.iter() {
                selection.toggle(target.clone(), select);
            }
        }
        self.redraw_selection();
    }

    fn update_selection_bar(&self) {
        let selection = self.selection.borrow();
        let count = selection.len();
        let page = self.active_page();
        let targets = self.view(page).bulk_targets.borrow();
        self.select_all
            .set_visible(!self.busy.get() && !targets.is_empty());
        let all = targets.iter().all(|t| selection.contains(t));
        self.select_all.set_label(match (page, all) {
            (Page::Browse, false) => "Select page",
            (Page::Browse, true) => "Deselect page",
            (_, false) => "Select all",
            (_, true) => "Deselect all",
        });
        self.selection_bar
            .set_visible(count > 0 && !self.busy.get() && page != Page::Sources);
        self.selection_label.set_text(&selection.summary());
        self.clear_selection.set_sensitive(!self.busy.get());
        self.apply_selection.set_sensitive(!self.busy.get());
    }

    fn toggle_selection(&self, target: Target, selected: bool) {
        self.selection.borrow_mut().toggle(target, selected);
        self.update_selection_bar();
    }

    fn confirm(self: &Rc<Self>) {
        let detail = format!(
            "Only your Flatpak installation will change. System-wide sources stay unchanged.\n\n{}",
            backend::FLATHUB
        );
        if operation::ask(self, "Add Flathub for me?", &detail, Some("Add Flathub")) {
            self.reload(Change::Add)
        }
    }

    fn confirm_toggle(self: &Rc<Self>, target: backend::Remote, action: &'static str) {
        let text = format!(
            "{}\n{}\n\n{} this Flatpak source? Installed apps will remain installed.",
            target.label(),
            target.url,
            action
        );
        if operation::ask(self, "Change source", &text, Some(action)) {
            self.reload(Change::Toggle(target))
        }
    }

    fn begin_work(&self) -> bool {
        if self.busy.replace(true) {
            return false;
        }
        self.refresh.set_sensitive(false);
        self.stack.set_sensitive(false);
        self.add.set_sensitive(false);
        self.selection_bar.set_visible(false);
        self.select_all.set_visible(false);
        self.review_upgrade.set_visible(false);
        self.spinner.set_visible(true);
        self.spinner.start();
        true
    }

    fn reload(self: &Rc<Self>, change: Change) {
        if !self.begin_work() {
            return;
        }
        self.generation.set(self.generation.get() + 1);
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
            for loaded in &ui.loaded {
                loaded.set(false);
            }
            ui.checking.set(false);
            ui.system.replace(SystemUpdates::default());
            ui.reset_all_views();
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
            ui.stack.set_sensitive(true);
            ui.add.set_sensitive(true);
            ui.refresh.set_sensitive(true);
            ui.check_updates();
            ui.show_page();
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
                let result = gio::spawn_blocking(backend::system_updates).await.unwrap();
                if generation == ui.generation.get() {
                    let state = match result {
                        Ok(rows) => SystemUpdates {
                            rows,
                            error: None,
                            loaded: true,
                        },
                        Err(error) => SystemUpdates {
                            rows: Vec::new(),
                            error: Some(error),
                            loaded: true,
                        },
                    };
                    ui.system.replace(state);
                    ui.view(Page::System).dirty.set(true);
                    ui.draw()
                }
            });
        } else {
            self.system.replace(SystemUpdates {
                rows: Vec::new(),
                error: Some("Native backend unavailable.".into()),
                loaded: true,
            });
            self.view(Page::System).dirty.set(true);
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
            for &i in &indices {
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
                if result.pending == 0 {
                    ui.loaded[i].set(true);
                }
            }
            for i in indices {
                let page = match i {
                    0 => Page::Browse,
                    1 => Page::Installed,
                    2 => Page::Flatpak,
                    _ => continue,
                };
                ui.view(page).dirty.set(true);
            }
            ui.draw();
        });
    }

    fn prune_selection(&self) {
        let install_loaded = self.loaded[0].get();
        let update_loaded = self.loaded[2].get();
        if !install_loaded && !update_loaded {
            return;
        }
        let mut available = HashSet::new();
        for result in &self.results {
            for row in &result.borrow().rows {
                if let Some(target) = &row.target {
                    available.insert(target.clone());
                }
            }
        }
        self.selection
            .borrow_mut()
            .prune(install_loaded, update_loaded, &available);
    }

    fn apply_selected(self: &Rc<Self>) {
        let targets = self.selection.borrow().sorted();
        if targets.is_empty() {
            return;
        }
        self.apply_targets(targets, true);
    }

    fn apply_targets(self: &Rc<Self>, targets: Vec<Target>, confirm_summary: bool) {
        if targets.is_empty() || self.busy.get() {
            return;
        }
        if targets.len() > 1 && targets.iter().any(|t| t.action == "remove") {
            return;
        }
        let groups = backend::group_targets(&targets);
        if confirm_summary {
            let mut lines = vec![format!(
                "{} selected change{}",
                targets.len(),
                if targets.len() == 1 { "" } else { "s" }
            )];
            for (scope, items) in &groups {
                lines.push(backend::group_summary(scope, items));
            }
            lines.push(String::new());
            lines.push(
                "System packages and each Flatpak installation are reviewed and applied separately. System packages resolve in one full system upgrade and ask for administrator authorization; resolved additions, upgrades, replacements and removals are shown before anything is applied."
                    .into(),
            );
            if !operation::ask(
                self,
                "Apply selected changes",
                &lines.join("\n"),
                Some("Continue"),
            ) {
                return;
            }
        }
        if !self.begin_work() {
            return;
        }
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let mut messages = Vec::new();
            for (scope, items) in groups {
                let label = backend::scope_name(&scope);
                ui.set_progress(&format!(
                    "{label} · resolving {} selected change{}…",
                    items.len(),
                    if items.len() == 1 { "" } else { "s" }
                ));
                if scope == backend::NATIVE_SCOPE {
                    let packages = native_package_names(&items);
                    let mode = if items.len() == 1 && items[0].action == "remove" {
                        "remove"
                    } else {
                        "install"
                    };
                    let result = native::run(&ui, mode, packages).await;
                    if let Err(error) = &result {
                        operation::ask(&ui, "System package change failed", error, None);
                    }
                    messages.push(record_native_outcome(&ui.selection, &items, result));
                    continue;
                }
                let result = operation::transaction(&ui, &scope, &items).await;
                if let Err(error) = &result {
                    operation::ask(&ui, "Flatpak change failed", error, None);
                }
                messages.push(record_outcome(&ui.selection, &items, &label, result));
            }
            ui.set_progress("");
            ui.busy.set(false);
            ui.reload(Change::Message(messages.join("\n")));
        });
    }

    fn upgrade_available(&self) -> bool {
        let system = self.system.borrow();
        system.loaded && system.error.is_none() && !system.rows.is_empty()
    }

    fn start_system_upgrade(self: &Rc<Self>) {
        if !self.upgrade_available() || !self.begin_work() {
            return;
        }
        let ui = self.clone();
        glib::spawn_future_local(async move {
            ui.set_progress("System packages · authenticating and refreshing sync databases…");
            let result = native::run(&ui, "upgrade", Vec::new()).await;
            if let Err(error) = &result {
                operation::ask(&ui, "System upgrade failed", error, None);
            }
            let message = match result {
                Ok(native::Outcome::Applied) => "System packages · System upgrade applied.".into(),
                Ok(native::Outcome::Empty) => {
                    "System packages · System is up to date. No changes were needed.".into()
                }
                Ok(native::Outcome::Cancelled) => {
                    "System packages · Cancelled. No package data was changed.".into()
                }
                Ok(native::Outcome::Changed) => {
                    "System packages · The resolved plan kept changing. Review again.".into()
                }
                Err(error) => format!("System packages · Failed · {error}"),
            };
            ui.set_progress("");
            ui.busy.set(false);
            ui.reload(Change::Message(message));
        });
    }

    fn draw(self: &Rc<Self>) {
        let page = self.active_page();
        let sources = page == Page::Sources;
        let local = page == Page::Installed;
        let updates = matches!(page, Page::System | Page::Flatpak);
        let inventory = self.inventory.borrow();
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
        self.updates_tabs.set_visible(updates);
        self.review_upgrade
            .set_visible(!busy && page == Page::System && self.upgrade_available());
        let loading = busy
            || match page {
                Page::Browse => self.results[0].borrow().pending > 0,
                Page::Installed => self.results[1].borrow().pending > 0,
                Page::Flatpak => self.results[2].borrow().pending > 0,
                Page::System => !self.system.borrow().loaded,
                Page::Sources => false,
            };
        self.spinner.set_visible(loading);
        self.spinner.set_spinning(loading);
        self.select_all.set_sensitive(!loading);
        self.stack.set_visible_child_name(page.id());
        if busy {
            return;
        }
        self.prune_selection();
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
        if matches!(page, Page::Browse | Page::Installed) {
            let index = if page == Page::Installed { 1 } else { 0 };
            messages.extend(self.results[index].borrow().errors.iter().cloned());
        } else if page == Page::Flatpak {
            messages.extend(self.results[2].borrow().errors.iter().cloned());
        } else if page == Page::System
            && let Some(error) = self.system.borrow().error.as_ref()
        {
            messages.push(error.clone());
        }
        self.notice.set_visible(!messages.is_empty());
        let full = messages.join("\n");
        self.notice.set_tooltip_text(Some(&full));
        self.notice.set_text(&full);
        self.apply_footer(page);
        if !self.view(page).dirty.get() {
            self.update_selection_bar();
            return;
        }
        let list = self.view(page).list.clone();
        while let Some(row) = list.first_child() {
            list.remove(&row)
        }
        match page {
            Page::Sources => self.draw_sources(&list, &inventory),
            Page::System => self.draw_system(&list),
            Page::Flatpak => self.draw_flatpak(&list),
            Page::Browse | Page::Installed => {
                self.draw_catalog(&list, page == Page::Installed, &inventory)
            }
        }
        self.view(page).dirty.set(false);
        self.update_selection_bar();
    }

    fn page_bounds(&self, page: Page, count: usize) -> (usize, usize) {
        let view = self.view(page);
        let start = view.offset.get().min(count.saturating_sub(1) / PAGE * PAGE);
        view.offset.set(start);
        (start, (start + PAGE).min(count))
    }

    fn render_empty(&self, list: &gtk::Box, text: &str) {
        let empty = label(text);
        empty.set_xalign(0.5);
        empty.set_wrap(true);
        empty.set_margin_top(48);
        list.append(&empty)
    }

    fn draw_sources(self: &Rc<Self>, list: &gtk::Box, inventory: &Sources) {
        for repo in &inventory.repos {
            self.card(list, repo, "Pacman · System packages", "System-wide", None);
        }
        for remote in &inventory.remotes {
            let card = TupaiCard::new();
            let top = gtk::Box::new(Horizontal, 6);
            let title = wrap_label(&remote.label(), false);
            title.add_css_class("heading");
            top.append(&title);
            let action = if remote.enabled { "Disable" } else { "Enable" };
            let toggle = Button::with_label(action);
            toggle.set_valign(Align::Start);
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
            list.append(card.widget());
        }
        self.set_footer(
            Page::Sources,
            format!("{} Flatpak sources", inventory.remotes.len()),
            false,
            false,
            false,
        );
    }

    fn draw_system(&self, list: &gtk::Box) {
        let note = wrap_label(backend::NATIVE_NOTE, false);
        note.add_css_class("dim-label");
        note.set_margin_bottom(4);
        list.append(&note);
        let state = self.system.borrow();
        if !state.loaded {
            self.render_empty(list, "Checking isolated pacman databases…");
            self.set_footer(
                Page::System,
                "Checking system updates…".into(),
                false,
                false,
                false,
            );
            return;
        }
        if let Some(error) = &state.error {
            let title = wrap_label("System update check failed", false);
            title.add_css_class("heading");
            list.append(&title);
            list.append(&wrap_label(error, true));
            self.set_footer(
                Page::System,
                "Could not check for system updates".into(),
                false,
                false,
                false,
            );
            return;
        }
        let count = state.rows.len();
        if count == 0 {
            self.render_empty(list, "System is up to date.");
            self.set_footer(
                Page::System,
                "System is up to date".into(),
                false,
                false,
                false,
            );
            return;
        }
        let (start, end) = self.page_bounds(Page::System, count);
        for update in state.rows.iter().skip(start).take(PAGE) {
            self.card(
                list,
                &update.name,
                &format!("{} → {}", update.old_version, update.new_version),
                "",
                None,
            );
        }
        self.set_footer(
            Page::System,
            format!("{}–{end} of {count}", start + 1),
            count > PAGE,
            start > 0,
            end < count,
        );
    }

    fn draw_flatpak(self: &Rc<Self>, list: &gtk::Box) {
        let result = self.results[2].borrow();
        let matches = backend::ranked(&result.rows, "", None, 0);
        let count = matches.len();
        self.view(Page::Flatpak).bulk_targets.replace(
            matches
                .iter()
                .filter_map(|row| row.target.clone())
                .collect(),
        );
        let (start, end) = self.page_bounds(Page::Flatpak, count);
        for row in matches.iter().skip(start).take(PAGE) {
            self.package_card(list, row, "Update");
        }
        let mut summary = if count == 0 {
            if result.pending > 0 {
                "Loading packages…"
            } else if !result.errors.is_empty() {
                "Could not load Flatpak updates"
            } else {
                "No Flatpak updates available"
            }
            .to_owned()
        } else {
            format!("{}–{end} of {count}", start + 1)
        };
        if count > 0 && result.pending > 0 {
            summary.push_str(" · Loading more…")
        }
        if count == 0 {
            self.render_empty(list, &summary);
        }
        self.set_footer(Page::Flatpak, summary, count > PAGE, start > 0, end < count);
    }

    fn draw_catalog(self: &Rc<Self>, list: &gtk::Box, local: bool, inventory: &Sources) {
        let page = if local { Page::Installed } else { Page::Browse };
        let result = self.results[local as usize].borrow();
        let term = self.search.text().to_string();
        let filter = self
            .filter
            .selected_item()
            .and_downcast::<gtk::StringObject>()
            .map(|s| s.string());
        let selected = if self.filter.selected() == 0 {
            None
        } else {
            filter.as_deref()
        };
        let matches = backend::ranked(
            &result.rows,
            &term,
            selected,
            if local {
                0
            } else {
                self.status_filter.selected()
            },
        );
        let count = matches.len();
        let (start, end) = self.page_bounds(page, count);
        // Limit bulk installs to the visible page, never the entire repository.
        self.view(page).bulk_targets.replace(
            matches[start..end]
                .iter()
                .filter_map(|row| row.target.clone())
                .collect(),
        );
        for row in matches.iter().skip(start).take(PAGE) {
            let badge = if row.installed {
                "Installed"
            } else {
                "Available"
            };
            self.package_card(list, row, badge);
        }
        let mut summary = if count == 0 {
            if result.pending > 0 {
                "Loading packages…"
            } else if !result.errors.is_empty() {
                "Could not load all packages"
            } else if !term.trim().is_empty() {
                "No matches. Try another search."
            } else if local {
                "No installed packages found"
            } else if !inventory.native && inventory.remotes.is_empty() && !inventory.flatpak {
                "No package sources configured"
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
        if count == 0 {
            self.render_empty(list, &summary);
        }
        self.set_footer(page, summary, count > PAGE, start > 0, end < count);
    }

    fn package_card(self: &Rc<Self>, list: &gtk::Box, row: &Item, action: &str) {
        let badge = format!("{} · {action}", row.source());
        let detail = row.summary.as_deref().unwrap_or(&row.detail);
        let card = self.card(list, &row.title, detail, &badge, Some(row));
        let actions = gtk::Box::new(Horizontal, 6);
        actions.set_valign(Align::Center);
        let details = Button::with_label("Details");
        details.set_valign(Align::Start);
        let item = row.clone();
        details.connect_clicked(glib::clone!(
            #[weak(rename_to=ui)]
            self,
            move |_| ui.details(item.clone())
        ));
        actions.append(&details);
        if let Some(target) = row.removal.clone() {
            let remove = Button::with_label("Remove…");
            remove.set_valign(Align::Start);
            remove.set_tooltip_text(Some(&format!("Review removal of {}", row.title)));
            remove.connect_clicked(glib::clone!(
                #[weak(rename_to=ui)]
                self,
                move |_| ui.apply_targets(vec![target.clone()], false)
            ));
            actions.append(&remove);
        }
        if let Some(target) = row.target.clone() {
            let check = CheckButton::new();
            check.set_valign(Align::Center);
            check.set_active(self.selection.borrow().contains(&target));
            let tip = format!(
                "Select {} for {}",
                row.title,
                target.action_label().to_lowercase()
            );
            check.set_tooltip_text(Some(&tip));
            check.update_property(&[gtk::accessible::Property::Label(&tip)]);
            check.connect_toggled(glib::clone!(
                #[weak(rename_to=ui)]
                self,
                #[strong]
                target,
                move |button| ui.toggle_selection(target.clone(), button.is_active())
            ));
            card.prepend(&check);

            let verb = if target.action == "install" {
                "Install"
            } else {
                "Update"
            };
            let primary = Button::with_label(verb);
            primary.add_css_class(tupai::style::PRIMARY);
            primary.set_valign(Align::Start);
            primary.set_tooltip_text(Some(&format!("{verb} {}", row.title)));
            primary.connect_clicked(glib::clone!(
                #[weak(rename_to=ui)]
                self,
                #[strong]
                target,
                move |_| ui.apply_targets(vec![target.clone()], false)
            ));
            actions.append(&primary);
        }
        card.append(&actions);
    }

    fn card(
        &self,
        list: &gtk::Box,
        title: &str,
        detail: &str,
        source: &str,
        row: Option<&Item>,
    ) -> gtk::Box {
        let card = TupaiCard::new();
        let top = gtk::Box::new(Horizontal, 12);
        let icon = package_icon(row);
        icon.set_pixel_size(if source.is_empty() { 28 } else { 36 });
        icon.set_valign(Align::Center);
        top.append(&icon);
        let text = gtk::Box::new(Vertical, 2);
        text.set_hexpand(true);
        let name = wrap_label(title, false);
        name.add_css_class("heading");
        text.append(&name);
        if !source.is_empty() {
            let badge = wrap_label(source, false);
            badge.add_css_class("dim-label");
            badge.add_css_class("tupai-caption");
            text.append(&badge);
        }
        if !detail.is_empty() {
            let description = wrap_label(detail, true);
            description.add_css_class("dim-label");
            text.append(&description);
        }
        top.append(&text);
        card.add(&top);
        list.append(card.widget());
        top
    }
}

fn package_icon(row: Option<&Item>) -> gtk::Image {
    let Some(app) = row.filter(|row| !row.native) else {
        let icon = gtk::Image::from_icon_name("package-x-generic-symbolic");
        icon.add_css_class("dim-label");
        return icon;
    };
    if let Some(path) = &app.icon_path
        && path.is_file()
        && let Ok(texture) = gtk::gdk::Texture::from_filename(path)
    {
        return gtk::Image::from_paintable(Some(&texture));
    }
    if !app.id.is_empty()
        && let Some(display) = gtk::gdk::Display::default()
        && gtk::IconTheme::for_display(&display).has_icon(&app.id)
    {
        return gtk::Image::from_icon_name(&app.id);
    }
    gtk::Image::from_icon_name("view-app-grid-symbolic")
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
    use super::*;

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

    fn target(scope: &str, reference: &str, action: &'static str) -> Target {
        Target {
            scope: scope.into(),
            remote: "flathub".into(),
            reference: reference.into(),
            action,
        }
    }

    fn item(target: Target) -> Item {
        Item {
            title: target.reference.clone(),
            target: Some(target),
            ..Default::default()
        }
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

    #[test]
    fn selection_keeps_user_and_system_targets_distinct() {
        let mut selection = Selection::default();
        let user = target("--user", "app/org.example.Probe/x86_64/stable", "install");
        let system = target("--system", "app/org.example.Probe/x86_64/stable", "install");
        selection.toggle(user.clone(), true);
        selection.toggle(system.clone(), true);
        assert_eq!(selection.len(), 2);
        assert!(selection.contains(&user));
        assert!(selection.contains(&system));
        assert_eq!(
            selection.summary(),
            "2 selected · For me: 1 · System-wide: 1"
        );
        let groups = backend::group_targets(&selection.sorted());
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "--user");
        assert_eq!(groups[1].0, "--system");
        selection.toggle(user.clone(), false);
        assert!(!selection.contains(&user));
        assert!(selection.contains(&system));
        selection.remove_targets(&[system]);
        assert_eq!(selection.len(), 0);
    }

    #[test]
    fn refresh_preserves_still_eligible_selections_and_prunes_stale_ones() {
        let keep = target("--user", "app/org.example.Keep/x86_64/stable", "install");
        let gone = target("--system", "app/org.example.Gone/x86_64/stable", "install");
        let update = target(
            "--system",
            "runtime/org.example.Platform/x86_64/stable",
            "update",
        );
        let mut selection = Selection::default();
        for target in [&keep, &gone, &update] {
            selection.toggle(target.clone(), true);
        }
        // Refresh reloads install rows and finds only `keep`; update rows have
        // not loaded yet, so the update selection must survive.
        let mut available = HashSet::new();
        available.insert(keep.clone());
        selection.prune(true, false, &available);
        assert!(selection.contains(&keep));
        assert!(!selection.contains(&gone));
        assert!(selection.contains(&update));
        // Once updates load too, a disappeared update is pruned as well.
        selection.prune(true, true, &available);
        assert!(selection.contains(&keep));
        assert!(!selection.contains(&update));
        // A stale selection from the opposite view cannot leak across a refresh.
        let mut selection = Selection::default();
        selection.toggle(keep.clone(), true);
        let loaded = item(keep.clone());
        let mut available = HashSet::new();
        available.extend(loaded.target.clone());
        selection.prune(true, true, &available);
        assert_eq!(selection.len(), 1);
    }

    fn native_target(reference: &str) -> Target {
        Target {
            scope: backend::NATIVE_SCOPE.into(),
            remote: "extra".into(),
            reference: reference.into(),
            action: "install",
        }
    }

    #[test]
    fn native_selection_is_one_system_group_before_flatpak_installations() {
        let native = native_target("gtk4");
        let flatpak = target("--user", "app/org.example.Probe/x86_64/stable", "install");
        let mut selection = Selection::default();
        selection.toggle(native.clone(), true);
        selection.toggle(flatpak.clone(), true);
        let groups = backend::group_targets(&selection.sorted());
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, backend::NATIVE_SCOPE);
        assert_eq!(groups[0].1, vec![native]);
        assert_eq!(
            backend::group_summary(backend::NATIVE_SCOPE, &groups[0].1),
            "System packages: 1 install"
        );
        assert_eq!(
            selection.summary(),
            "2 selected · System packages: 1 · For me: 1"
        );
    }

    #[test]
    fn native_package_names_deduplicate_across_repos() {
        let first = Target {
            scope: backend::NATIVE_SCOPE.into(),
            remote: "cachyos-extra-v3".into(),
            reference: "htop".into(),
            action: "install",
        };
        let second = Target {
            scope: backend::NATIVE_SCOPE.into(),
            remote: "extra".into(),
            reference: "htop".into(),
            action: "install",
        };
        let third = native_target("ripgrep");
        assert_eq!(
            native_package_names(&[first, second, third]),
            vec!["htop".to_owned(), "ripgrep".to_owned()]
        );
    }

    #[test]
    fn native_outcome_clears_only_after_a_completed_transaction() {
        let native = native_target("gtk4");
        let selection = RefCell::new(Selection::default());
        selection.borrow_mut().toggle(native.clone(), true);
        let cancelled = record_native_outcome(
            &selection,
            &[native.clone()],
            Ok(native::Outcome::Cancelled),
        );
        assert!(cancelled.contains("Cancelled"));
        assert_eq!(selection.borrow().len(), 1);
        let failed = record_native_outcome(
            &selection,
            &[native.clone()],
            Err("authorization was cancelled".into()),
        );
        assert!(failed.contains("Failed"));
        assert_eq!(selection.borrow().len(), 1);
        let applied =
            record_native_outcome(&selection, &[native.clone()], Ok(native::Outcome::Applied));
        assert!(applied.contains("1 selected package applied"));
        assert_eq!(selection.borrow().len(), 0);
    }

    #[test]
    fn header_title_reclaims_width_on_narrow_windows() {
        assert!(header_title_visible(860));
        assert!(header_title_visible(720));
        assert!(!header_title_visible(719));
        assert!(!header_title_visible(480));
    }

    #[test]
    fn cancellation_and_failure_keep_only_their_installation_selected() {
        let user = target("--user", "app/org.example.One/x86_64/stable", "install");
        let system = target("--system", "app/org.example.Two/x86_64/stable", "update");
        let selection = RefCell::new(Selection::default());
        selection.borrow_mut().toggle(user.clone(), true);
        selection.borrow_mut().toggle(system.clone(), true);

        let cancelled = record_outcome(
            &selection,
            std::slice::from_ref(&user),
            "For me",
            Ok("Cancelled".into()),
        );
        assert_eq!(cancelled, "For me · Cancelled");
        assert!(selection.borrow().contains(&user));
        assert!(selection.borrow().contains(&system));

        let failed = record_outcome(
            &selection,
            std::slice::from_ref(&system),
            "System-wide",
            Err("boom".into()),
        );
        assert_eq!(failed, "System-wide · Flatpak failed · boom");
        assert!(selection.borrow().contains(&system));

        let done = record_outcome(
            &selection,
            &[user.clone()],
            "For me",
            Ok("Flatpak transaction completed.".into()),
        );
        assert_eq!(done, "For me · Flatpak transaction completed.");
        assert!(!selection.borrow().contains(&user));
        assert!(
            selection.borrow().contains(&system),
            "other scope stays selected"
        );
    }

    #[gtk::test]
    #[ignore = "requires installed Flatpak apps with local AppStream icons"]
    fn installed_flatpak_loads_cached_artwork() {
        let rows = backend::installed("--system").unwrap();
        let app = rows
            .iter()
            .find(|row| row.icon_path.as_ref().is_some_and(|path| path.is_file()))
            .unwrap();
        assert!(package_icon(Some(app)).paintable().is_some());
        let native = Item {
            native: true,
            ..Default::default()
        };
        assert_eq!(
            package_icon(Some(&native)).icon_name().as_deref(),
            Some("package-x-generic-symbolic")
        );
    }

    #[gtk::test]
    fn progress_label_keeps_minimum_geometry_for_long_messages() {
        let progress = progress_label();
        assert_eq!(progress.ellipsize(), gtk::pango::EllipsizeMode::End);
        assert!(!progress.wraps());
        progress.set_text("short");
        let short_min = progress.measure(gtk::Orientation::Horizontal, -1).0;
        let short_height = progress.measure(gtk::Orientation::Vertical, -1).1;
        progress.set_text(&"very long Flatpak progress message ".repeat(200));
        let long_min = progress.measure(gtk::Orientation::Horizontal, -1).0;
        let long_height = progress.measure(gtk::Orientation::Vertical, -1).1;
        assert_eq!(short_min, long_min);
        assert_eq!(short_height, long_height);
        let footer = gtk::Box::new(Horizontal, 6);
        footer.append(&label("1–5 of 5"));
        footer.append(&progress);
        footer.append(&Button::with_label("Previous"));
        footer.append(&Button::with_label("Next"));
        progress.set_text("short");
        let short_box = footer.measure(gtk::Orientation::Vertical, 480);
        progress.set_text(&"very long Flatpak progress message ".repeat(200));
        let long_box = footer.measure(gtk::Orientation::Vertical, 480);
        assert_eq!(short_box, long_box);
    }

    #[cfg(test)]
    mod live_ui {
        use super::*;
        use std::{
            path::{Path, PathBuf},
            time::{Duration, Instant},
        };

        fn settle() {
            let context = glib::MainContext::default();
            for _ in 0..5 {
                while context.pending() {
                    let _ = context.iteration(false);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn pump_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
            let context = glib::MainContext::default();
            let deadline = Instant::now() + timeout;
            while !predicate() {
                while context.pending() {
                    let _ = context.iteration(false);
                }
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            true
        }

        fn snapshot_to_png(widget: &gtk::Widget, path: &Path) {
            assert!(
                widget.width() > 0 && widget.height() > 0,
                "widget not laid out"
            );
            let paintable = gtk::WidgetPaintable::new(Some(widget));
            let snapshot = gtk::Snapshot::new();
            paintable.snapshot(&snapshot, widget.width() as f64, widget.height() as f64);
            let node = snapshot.to_node().expect("snapshot node");
            let renderer = gtk::gsk::CairoRenderer::new();
            renderer.realize(None).expect("Cairo renderer");
            let texture = renderer.render_texture(&node, None);
            renderer.unrealize();
            texture.save_to_png(path).expect("PNG written");
        }

        /// Captures the whole live desktop through DELIMA's non-interactive
        /// screenshot portal, then copies the new `<Pictures>/Screenshots`
        /// file to `path`. This preserves the real window placement, panel and
        /// wallpaper instead of only the GTK surface.
        fn portal_capture(path: &Path) {
            let dir = glib::user_special_dir(glib::UserDirectory::Pictures)
                .unwrap_or_else(|| glib::home_dir().join("Pictures"))
                .join("Screenshots");
            let before: std::collections::HashSet<_> = std::fs::read_dir(&dir)
                .expect("Pictures/Screenshots")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect();
            let output = std::process::Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.freedesktop.portal.Desktop",
                    "--object-path",
                    "/org/freedesktop/portal/desktop",
                    "--method",
                    "org.freedesktop.portal.Screenshot.Screenshot",
                    "io.delima.DelimaLibrary",
                    "{}",
                ])
                .output()
                .expect("portal Screenshot call");
            assert!(
                output.status.success(),
                "portal screenshot failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                let newest = std::fs::read_dir(&dir)
                    .expect("Pictures/Screenshots")
                    .filter_map(Result::ok)
                    .filter(|entry| !before.contains(&entry.file_name()))
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "png"))
                    .max_by_key(|entry| entry.metadata().and_then(|m| m.modified()).ok());
                if let Some(entry) = newest {
                    std::fs::copy(entry.path(), path).expect("copy portal screenshot");
                    eprintln!("portal screenshot: {}", entry.path().display());
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("portal screenshot was not written");
        }

        fn visible_buttons(root: &gtk::Widget) -> Vec<(String, gtk::graphene::Rect)> {
            let mut found = Vec::new();
            fn walk(
                root: &gtk::Widget,
                widget: &gtk::Widget,
                found: &mut Vec<(String, gtk::graphene::Rect)>,
            ) {
                if widget.is_visible() && widget.is_mapped() && widget.is::<Button>() {
                    if let Some(bounds) = widget.compute_bounds(root) {
                        if bounds.width() > 1.0 && bounds.height() > 1.0 {
                            let name = widget
                                .tooltip_text()
                                .or_else(|| widget.first_child().and_then(|c| c.tooltip_text()))
                                .map(|text| text.to_string())
                                .unwrap_or_else(|| {
                                    format!("button@{:.0},{:.0}", bounds.x(), bounds.y())
                                });
                            found.push((name, bounds));
                        }
                    }
                }
                let mut child = widget.first_child();
                while let Some(current) = child {
                    walk(root, &current, found);
                    child = current.next_sibling();
                }
            }
            walk(root, root, &mut found);
            found
        }

        fn assert_header_controls_do_not_overlap(ui: &Library, label: &str) {
            let header: gtk::Widget = ui.window.header().widget().clone().upcast();
            let buttons = visible_buttons(&header);
            for (i, (left_name, left)) in buttons.iter().enumerate() {
                for (right_name, right) in buttons.iter().skip(i + 1) {
                    let overlap_w = (left.x() + left.width()).min(right.x() + right.width())
                        - left.x().max(right.x());
                    let overlap_h = (left.y() + left.height()).min(right.y() + right.height())
                        - left.y().max(right.y());
                    assert!(
                        overlap_w <= 1.0 || overlap_h <= 1.0,
                        "{label}: header controls overlap: {left_name} {left:?} and {right_name} {right:?}"
                    );
                }
            }
        }

        fn current_view(ui: &Library) -> &PageView {
            ui.view(ui.active_page())
        }

        fn assert_list_not_clipped(ui: &Library, label: &str) {
            let view = current_view(ui);
            let width = view.list.width();
            let natural = view.list.measure(gtk::Orientation::Vertical, width).1;
            assert!(
                view.list.height() + 2 >= natural,
                "{label}: window {}x{} scroll {}x{} list {}x{} natural {natural}",
                ui.window.window().width(),
                ui.window.window().height(),
                view.scroll.width(),
                view.scroll.height(),
                view.list.width(),
                view.list.height()
            );
        }

        fn content_bottom(list: &gtk::Box) -> i32 {
            let mut bottom = 0;
            let mut child = list.first_child();
            while let Some(widget) = child {
                if widget.is_visible() && widget.height() > 0 {
                    bottom = bottom.max(
                        widget
                            .compute_bounds(list)
                            .map(|b| (b.y() + b.height()).round() as i32)
                            .unwrap_or(0),
                    );
                }
                child = widget.next_sibling();
            }
            bottom
        }

        fn assert_no_blank_tail(ui: &Library, label: &str) {
            let view = current_view(ui);
            let bottom = content_bottom(&view.list);
            assert!(
                view.list.height() <= bottom + 2,
                "{label}: blank scroll region: list is {} high but content ends at {bottom}",
                view.list.height()
            );
        }

        fn assert_page_layout(ui: &Library, label: &str) {
            assert_header_controls_do_not_overlap(ui, label);
            assert_list_not_clipped(ui, label);
            assert_no_blank_tail(ui, label);
            assert_list_children_do_not_overlap(ui, label);
        }

        fn assert_list_children_do_not_overlap(ui: &Library, label: &str) {
            let view = current_view(ui);
            let mut previous: Option<(i32, i32, i32)> = None;
            let mut child = view.list.first_child();
            while let Some(widget) = child {
                if widget.is_visible() && widget.height() > 0 {
                    let top = widget
                        .compute_bounds(&view.list)
                        .map(|b| b.y().round() as i32)
                        .unwrap_or(0);
                    let bottom = top + widget.height();
                    if let Some((prev_top, prev_bottom, _)) = previous {
                        assert!(
                            top >= prev_bottom - 1,
                            "{label}: list child at {top} overlaps previous ending at {prev_bottom}"
                        );
                        let _ = prev_top;
                    }
                    previous = Some((top, bottom, widget.height()));
                }
                child = widget.next_sibling();
            }
        }

        #[gtk::test]
        #[ignore = "manual UI verification; needs a display and read-only host Flatpak data"]
        fn blank_scroll_region_after_browse_refresh() {
            let app = TupaiApplication::new("io.delima.DelimaLibraryRepro");
            app.application()
                .register(None::<&gio::Cancellable>)
                .expect("register test application");
            let ui = Library::new(app.application());
            ui.window.window().set_size_request(860, 650);
            ui.window.present();
            assert!(
                pump_until(
                    || !ui.busy.get() && ui.loaded[0].get() && ui.results[0].borrow().pending == 0,
                    Duration::from_secs(20)
                ),
                "initial catalog did not load"
            );
            settle();
            let browse = ui.view(Page::Browse);
            let browse_content = content_bottom(&browse.list);
            browse.scroll.vadjustment().set_value(f64::MAX);
            settle();
            assert!(
                browse.scroll.vadjustment().value() > 0.0,
                "Browse did not scroll"
            );

            ui.updates.set_active(true);
            assert!(
                pump_until(
                    || ui.loaded[2].get()
                        && ui.results[2].borrow().pending == 0
                        && ui.system.borrow().loaded,
                    Duration::from_secs(40)
                ),
                "updates did not load"
            );
            ui.flatpak_tab.set_active(true);
            assert!(
                pump_until(
                    || ui.active_page() == Page::Flatpak && !ui.view(Page::Flatpak).dirty.get(),
                    Duration::from_secs(5)
                ),
                "Flatpak updates tab did not render"
            );
            settle();
            ui.reload(Change::Refresh);
            assert!(
                pump_until(
                    || !ui.busy.get()
                        && ui.loaded[2].get()
                        && ui.results[2].borrow().pending == 0
                        && ui.system.borrow().loaded,
                    Duration::from_secs(40)
                ),
                "refresh did not finish"
            );
            settle();
            let flatpak = ui.view(Page::Flatpak);
            flatpak.scroll.vadjustment().set_value(f64::MAX);
            settle();
            eprintln!(
                "browse_content={browse_content} flatpak_content={} flatpak_list={} adj_upper={} page={}",
                content_bottom(&flatpak.list),
                flatpak.list.height(),
                flatpak.scroll.vadjustment().upper(),
                flatpak.scroll.vadjustment().page_size()
            );
            assert_no_blank_tail(&ui, "flatpak after refresh");
            ui.system_tab.set_active(true);
            settle();
            assert_no_blank_tail(&ui, "system after refresh");
            ui.window.window().close();
        }

        #[gtk::test]
        #[ignore = "manual UI verification; needs a display and read-only host Flatpak data"]
        fn capture_followup_views_and_verify_layout() {
            let out = PathBuf::from(
                std::env::var_os("DELIMA_LIBRARY_CAPTURE_DIR")
                    .expect("set DELIMA_LIBRARY_CAPTURE_DIR"),
            );
            std::fs::create_dir_all(&out).unwrap();
            let app = TupaiApplication::new("io.delima.DelimaLibraryVerify");
            app.application()
                .register(None::<&gio::Cancellable>)
                .expect("register test application");
            if let Some(display) = gtk::gdk::Display::default()
                && let Some(monitor) = display.monitors().item(0)
                && let Ok(monitor) = monitor.downcast::<gtk::gdk::Monitor>()
            {
                let geometry = monitor.geometry();
                eprintln!(
                    "monitor geometry {}x{}",
                    geometry.width(),
                    geometry.height()
                );
            }
            let ui = Library::new(app.application());
            ui.window.window().set_size_request(1360, 720);
            ui.window.present();
            assert!(
                pump_until(
                    || !ui.busy.get() && ui.loaded[0].get() && ui.results[0].borrow().pending == 0,
                    Duration::from_secs(20)
                ),
                "initial catalog did not load"
            );
            ui.updates.set_active(true);
            assert!(
                pump_until(
                    || ui.loaded[2].get()
                        && ui.results[2].borrow().pending == 0
                        && ui.system.borrow().loaded,
                    Duration::from_secs(40)
                ),
                "updates did not load"
            );
            settle();
            eprintln!(
                "window size {}x{} default {:?} mapped {} maximized {}",
                ui.window.window().width(),
                ui.window.window().height(),
                ui.window.window().default_size(),
                ui.window.window().is_mapped(),
                ui.window.window().is_maximized()
            );
            settle();
            assert_page_layout(&ui, "wide system updates");
            snapshot_to_png(
                &ui.window.window().child().expect("window shell"),
                &out.join("updates-system-wide.png"),
            );
            portal_capture(&out.join("updates-system-wide-desktop.png"));

            ui.flatpak_tab.set_active(true);
            assert!(
                pump_until(
                    || ui.active_page() == Page::Flatpak && !ui.view(Page::Flatpak).dirty.get(),
                    Duration::from_secs(5)
                ),
                "Flatpak updates tab did not render"
            );
            settle();
            assert_page_layout(&ui, "wide flatpak updates");
            snapshot_to_png(
                &ui.window.window().child().expect("window shell"),
                &out.join("updates-flatpak-wide.png"),
            );
            portal_capture(&out.join("updates-flatpak-wide-desktop.png"));

            // Progress updates must not move the window or the list.
            let flatpak = ui.view(Page::Flatpak);
            let window_size = (ui.window.window().width(), ui.window.window().height());
            let list_allocation = (
                flatpak.list.width(),
                flatpak.list.height(),
                flatpak.list.compute_bounds(&flatpak.list).map(|b| b.y()),
            );
            let long =
                "runtime/org.freedesktop.Platform/x86_64/25.08 · Downloading 120% · ".repeat(80);
            ui.set_progress(&long);
            settle();
            assert_eq!(
                (ui.window.window().width(), ui.window.window().height()),
                window_size,
                "long progress message resized the window"
            );
            let flatpak = ui.view(Page::Flatpak);
            assert_eq!(
                (
                    flatpak.list.width(),
                    flatpak.list.height(),
                    flatpak.list.compute_bounds(&flatpak.list).map(|b| b.y())
                ),
                list_allocation,
                "long progress message moved or resized the list"
            );
            ui.set_progress("");
            settle();

            // Selection count and checkboxes are shown before applying.
            let selection_target = {
                let rows = ui.results[2].borrow();
                rows.rows.iter().filter_map(|row| row.target.clone()).next()
            };
            if let Some(target) = selection_target {
                ui.toggle_selection(target.clone(), true);
                ui.draw();
                settle();
                assert!(ui.selection_bar.get_visible());
                assert!(ui.selection_label.text().contains("1 selected"));
                snapshot_to_png(
                    &ui.window.window().child().expect("window shell"),
                    &out.join("updates-selected.png"),
                );
                // Refreshing must keep the still-eligible selection.
                ui.reload(Change::Refresh);
                assert!(
                    pump_until(
                        || !ui.busy.get()
                            && ui.loaded[2].get()
                            && ui.results[2].borrow().pending == 0
                            && ui.system.borrow().loaded,
                        Duration::from_secs(40)
                    ),
                    "refresh did not finish"
                );
                settle();
                assert_eq!(
                    ui.selection.borrow().len(),
                    1,
                    "selection lost after refresh"
                );
                assert!(ui.selection_bar.get_visible());
                ui.selection.borrow_mut().clear();
                ui.redraw_selection();
                settle();
            }

            // Maximized and fullscreen modes keep the same non-overlapping
            // header and unclipped list.
            ui.window.window().maximize();
            assert!(
                pump_until(|| ui.window.window().is_maximized(), Duration::from_secs(5)),
                "window did not maximize"
            );
            settle();
            assert_page_layout(&ui, "maximized flatpak updates");
            snapshot_to_png(
                &ui.window.window().child().expect("window shell"),
                &out.join("updates-flatpak-maximized.png"),
            );
            ui.system_tab.set_active(true);
            settle();
            assert_page_layout(&ui, "maximized system updates");
            snapshot_to_png(
                &ui.window.window().child().expect("window shell"),
                &out.join("updates-system-maximized.png"),
            );
            ui.flatpak_tab.set_active(true);
            settle();
            ui.window.window().unmaximize();
            settle();
            ui.window.window().fullscreen();
            assert!(
                pump_until(
                    || ui.window.window().is_fullscreen(),
                    Duration::from_secs(5)
                ),
                "window did not fullscreen"
            );
            settle();
            assert_page_layout(&ui, "fullscreen flatpak updates");
            snapshot_to_png(
                &ui.window.window().child().expect("window shell"),
                &out.join("updates-flatpak-fullscreen.png"),
            );
            ui.window.window().unfullscreen();
            assert!(
                pump_until(
                    || !ui.window.window().is_fullscreen(),
                    Duration::from_secs(5)
                ),
                "window did not leave fullscreen"
            );
            settle();

            // Narrow window: title recedes and header controls stay separate.
            ui.window.window().set_size_request(-1, -1);
            ui.window.window().set_default_size(500, 420);
            settle();
            ui.window.window().set_size_request(500, 420);
            assert!(
                pump_until(
                    || ui.window.window().width() <= 520 && ui.window.window().height() <= 460,
                    Duration::from_secs(5)
                ),
                "window did not narrow: {}x{}",
                ui.window.window().width(),
                ui.window.window().height()
            );
            settle();
            assert!(
                !ui.window.header().title_visible(),
                "title must recede at narrow width"
            );
            assert_page_layout(&ui, "narrow flatpak updates");
            let narrow_shell = ui.window.window().child().expect("window shell");
            snapshot_to_png(&narrow_shell, &out.join("updates-flatpak-narrow.png"));
            ui.system_tab.set_active(true);
            settle();
            assert_page_layout(&ui, "narrow system updates");
            snapshot_to_png(&narrow_shell, &out.join("updates-system-narrow.png"));
            ui.flatpak_tab.set_active(true);
            settle();

            // Details/review dialog: opaque themed Tupai dialog with scrollable body.
            let item = {
                let rows = ui.results[2].borrow();
                rows.rows
                    .iter()
                    .find(|row| row.title == "osu!")
                    .or_else(|| rows.rows.first())
                    .cloned()
            }
            .expect("an update row");
            let dialog_path = out.join("details-dialog.png");
            let desktop_path = out.join("details-desktop.png");
            let found = Rc::new(Cell::new(false));
            let found_timer = found.clone();
            glib::timeout_add_local(Duration::from_millis(900), move || {
                let windows = gtk::Window::list_toplevels();
                if let Some(dialog) = windows
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                    .find(|window| window.title().as_deref() == Some("Package details"))
                {
                    assert!(dialog.has_css_class("tupai-dialog"));
                    if let Some(shell) = dialog.child() {
                        snapshot_to_png(&shell, &dialog_path);
                    }
                    portal_capture(&desktop_path);
                    found_timer.set(true);
                    dialog.close();
                }
                glib::ControlFlow::Break
            });
            ui.details(item);
            assert!(found.get(), "details dialog was not found");
            settle();
            assert!(
                ui.results[2]
                    .borrow()
                    .rows
                    .iter()
                    .filter_map(|row| row.target.clone())
                    .next()
                    .is_some(),
                "updates remain selectable after closing details"
            );
            snapshot_to_png(&narrow_shell, &out.join("updates-narrow-dialog-closed.png"));

            // Review dialog: the same opaque scrollable body, with enough
            // resolved operations to require scrolling.
            let mut review_text = String::from("System-wide · 3 selected changes\n\n");
            for index in 0..24 {
                review_text.push_str(&format!(
                    "UPDATE · flathub · System-wide\nruntime/org.example.Runtime{index}/x86_64/stable\nFrom  1.0 {index:02}\nTo      1.1 {:02}\nDownload  cached or unknown\n\n",
                    index + 1
                ));
            }
            let review_path = out.join("review-dialog.png");
            let review_seen = Rc::new(Cell::new(false));
            let review_seen_timer = review_seen.clone();
            glib::timeout_add_local(Duration::from_millis(600), move || {
                let windows = gtk::Window::list_toplevels();
                if let Some(dialog) = windows
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                    .find(|window| {
                        window.title().as_deref() == Some("Review Flatpak changes · System-wide")
                    })
                {
                    assert!(dialog.has_css_class("tupai-dialog"));
                    assert!(dialog.is_modal());
                    if let Some(shell) = dialog.child() {
                        snapshot_to_png(&shell, &review_path);
                    }
                    review_seen_timer.set(true);
                    dialog.close();
                }
                glib::ControlFlow::Break
            });
            let approved = operation::ask(
                &ui,
                "Review Flatpak changes · System-wide",
                &review_text,
                Some("Apply"),
            );
            assert!(review_seen.get(), "review dialog was not found");
            assert!(!approved, "closing a review must not approve it");
            settle();
            ui.window.window().close();
        }

        fn system_rows(count: usize) -> Vec<backend::SystemUpdate> {
            (0..count)
                .map(|index| backend::SystemUpdate {
                    name: format!("package-{index:02}"),
                    old_version: format!("1.{index}.0-1"),
                    new_version: format!("1.{}.0-1", index + 1),
                })
                .collect()
        }

        fn flatpak_rows(count: usize) -> Vec<Item> {
            (0..count)
                .map(|index| {
                    let reference = format!("app/org.example.App{index:02}/x86_64/stable");
                    Item {
                        title: format!("Example App {index:02}"),
                        summary: Some(format!("1.{index}.0 → 1.{}.0", index + 1)),
                        detail: format!(
                            "{reference}  1.{index}.0 → 1.{}.0  Wrapped update detail text",
                            index + 1
                        ),
                        sources: vec!["flathub · System-wide".into()],
                        installed: true,
                        target: Some(Target {
                            scope: "--system".into(),
                            remote: "flathub".into(),
                            reference,
                            action: "update",
                        }),
                        ..Default::default()
                    }
                })
                .collect()
        }

        fn seed_updates(ui: &Rc<Library>, system_count: usize, flatpak_count: usize) {
            ui.checking.set(true);
            {
                let mut inventory = ui.inventory.borrow_mut();
                inventory.native = true;
                inventory.flatpak = true;
                inventory.user_read = true;
                inventory.remotes = vec![backend::Remote {
                    name: "flathub".into(),
                    scope: "--system".into(),
                    url: backend::FLATHUB.into(),
                    enabled: true,
                }];
            }
            ui.system.replace(SystemUpdates {
                rows: system_rows(system_count),
                error: None,
                loaded: true,
            });
            ui.results[2].replace(Results {
                rows: flatpak_rows(flatpak_count),
                errors: Vec::new(),
                pending: 0,
            });
            ui.loaded[2].set(true);
            ui.selection.borrow_mut().clear();
            ui.reset_all_views();
            ui.system_tab.set_active(true);
            if !ui.updates.is_active() {
                ui.updates.set_active(true);
            }
            ui.show_page();
            settle();
        }

        #[gtk::test]
        fn loading_upgrade_and_bulk_actions_follow_the_current_view() {
            let app = TupaiApplication::new("io.delima.LibraryActionTest");
            app.application()
                .register(None::<&gio::Cancellable>)
                .unwrap();
            let ui = Library::build(app.application());
            let install = native_target("package-00");
            ui.results[0].borrow_mut().rows = (0..PAGE + 1)
                .map(|n| item(native_target(&format!("package-{n:02}"))))
                .collect();
            ui.results[0].borrow_mut().pending = 1;
            ui.draw();
            assert!(ui.spinner.is_spinning());
            assert!(!ui.select_all.is_sensitive());
            ui.results[0].borrow_mut().pending = 0;
            ui.draw();
            assert!(!ui.spinner.is_spinning());
            ui.select_all.emit_clicked();
            assert_eq!(ui.selection.borrow().len(), PAGE);
            ui.clear_selection.emit_clicked();
            assert_eq!(ui.selection.borrow().len(), 0);

            seed_updates(&ui, 0, 0);
            assert!(!ui.review_upgrade.get_visible());
            ui.start_system_upgrade();
            assert!(!ui.busy.get());
            ui.system.replace(SystemUpdates::default());
            ui.draw();
            assert!(ui.spinner.is_spinning());
            assert!(!ui.review_upgrade.get_visible());
            seed_updates(&ui, 1, PAGE + 3);
            assert!(ui.review_upgrade.get_visible());
            assert!(!ui.spinner.is_spinning());
            ui.system.borrow_mut().error = Some("check failed".into());
            ui.draw();
            assert!(!ui.review_upgrade.get_visible());

            ui.toggle_selection(install.clone(), true);
            ui.flatpak_tab.set_active(true);
            assert!(ui.select_all.get_visible());
            ui.select_all.emit_clicked();
            assert_eq!(ui.selection.borrow().len(), PAGE + 4);
            ui.change_page(1);
            assert_eq!(ui.select_all.label().as_deref(), Some("Deselect all"));
            ui.select_all.emit_clicked();
            assert_eq!(ui.selection.borrow().sorted(), vec![install]);
            assert!(ui.begin_work());
            assert!(ui.spinner.is_spinning());
            assert!(!ui.select_all.get_visible());
            ui.window.window().close();
        }

        fn set_narrow(ui: &Rc<Library>) {
            ui.window.window().set_size_request(-1, -1);
            ui.window.window().set_default_size(500, 420);
            settle();
            ui.window.window().set_size_request(500, 420);
            assert!(
                pump_until(
                    || ui.window.window().width() <= 520 && ui.window.window().height() <= 460,
                    Duration::from_secs(5)
                ),
                "window did not narrow: {}x{}",
                ui.window.window().width(),
                ui.window.window().height()
            );
            settle();
        }

        #[gtk::test]
        #[ignore = "manual UI verification; needs a display"]
        fn verify_zero_few_many_updates_at_narrow_and_maximized() {
            let out = PathBuf::from(
                std::env::var_os("DELIMA_LIBRARY_CAPTURE_DIR")
                    .expect("set DELIMA_LIBRARY_CAPTURE_DIR"),
            );
            std::fs::create_dir_all(&out).unwrap();
            let app = TupaiApplication::new("io.delima.DelimaLibraryUpdates");
            app.application()
                .register(None::<&gio::Cancellable>)
                .expect("register test application");
            let ui = Library::new(app.application());
            ui.window.window().set_size_request(860, 650);
            ui.window.present();
            assert!(
                pump_until(
                    || !ui.busy.get() && ui.loaded[0].get() && ui.results[0].borrow().pending == 0,
                    Duration::from_secs(20)
                ),
                "initial catalog did not load"
            );
            settle();

            for (count, few_or_many) in [(0usize, "zero"), (3, "few"), (80, "many")] {
                seed_updates(&ui, count, count);
                set_narrow(&ui);
                assert!(
                    !ui.window.header().title_visible(),
                    "title must recede at narrow width"
                );
                assert_eq!(ui.active_page(), Page::System);
                match count {
                    0 => assert!(ui.status.text().contains("System is up to date")),
                    3 => assert!(ui.status.text().contains("1–3 of 3")),
                    80 => assert!(ui.status.text().contains("1–32 of 80")),
                    _ => unreachable!(),
                }
                assert_page_layout(&ui, &format!("narrow {few_or_many} system updates"));
                snapshot_to_png(
                    &ui.window.window().child().expect("window shell"),
                    &out.join(format!("system-{few_or_many}-narrow.png")),
                );

                ui.flatpak_tab.set_active(true);
                settle();
                assert_eq!(ui.active_page(), Page::Flatpak);
                match count {
                    0 => assert!(ui.status.text().contains("No Flatpak updates available")),
                    3 => assert!(ui.status.text().contains("1–3 of 3")),
                    80 => assert!(ui.status.text().contains("1–32 of 80")),
                    _ => unreachable!(),
                }
                assert_page_layout(&ui, &format!("narrow {few_or_many} Flatpak updates"));
                snapshot_to_png(
                    &ui.window.window().child().expect("window shell"),
                    &out.join(format!("flatpak-{few_or_many}-narrow.png")),
                );

                ui.window.window().maximize();
                assert!(
                    pump_until(|| ui.window.window().is_maximized(), Duration::from_secs(5)),
                    "window did not maximize"
                );
                settle();
                assert_page_layout(&ui, &format!("maximized {few_or_many} Flatpak updates"));
                snapshot_to_png(
                    &ui.window.window().child().expect("window shell"),
                    &out.join(format!("flatpak-{few_or_many}-maximized.png")),
                );
                ui.system_tab.set_active(true);
                settle();
                assert_eq!(ui.active_page(), Page::System);
                assert_page_layout(&ui, &format!("maximized {few_or_many} system updates"));
                snapshot_to_png(
                    &ui.window.window().child().expect("window shell"),
                    &out.join(format!("system-{few_or_many}-maximized.png")),
                );
                ui.flatpak_tab.set_active(true);
                settle();
                ui.window.window().unmaximize();
                assert!(
                    pump_until(
                        || !ui.window.window().is_maximized(),
                        Duration::from_secs(5)
                    ),
                    "window did not unmaximize"
                );
                settle();
            }

            // Scroll positions belong to their own tabs and survive switching.
            seed_updates(&ui, 80, 80);
            ui.window.window().set_size_request(860, 650);
            settle();
            ui.system_tab.set_active(true);
            settle();
            let system_scroll = ui.view(Page::System).scroll.clone();
            system_scroll.vadjustment().set_value(200.0);
            settle();
            ui.flatpak_tab.set_active(true);
            settle();
            let flatpak_scroll = ui.view(Page::Flatpak).scroll.clone();
            flatpak_scroll.vadjustment().set_value(500.0);
            settle();
            ui.system_tab.set_active(true);
            settle();
            assert!(
                (system_scroll.vadjustment().value() - 200.0).abs() < 1.0,
                "system scroll state was replaced by Flatpak: {}",
                system_scroll.vadjustment().value()
            );
            ui.flatpak_tab.set_active(true);
            settle();
            assert!(
                (flatpak_scroll.vadjustment().value() - 500.0).abs() < 1.0,
                "Flatpak scroll state was replaced by system: {}",
                flatpak_scroll.vadjustment().value()
            );
            ui.window.window().close();
        }
    }
}
