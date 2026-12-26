//! Tupai GTK4 interface for `delima-win`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use delima_system::mock;
use delima_system::win::{self, WinPaths, WinProbe, WinetricksVerb};
use gtk::glib::{self, Propagation};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, DropDown, Entry, Label, Orientation, PolicyType,
    ScrolledWindow, Stack, StringList, TextView, WrapMode,
};
use tupai::{
    SidebarItem, TupaiCard, TupaiDialog, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode,
    TupaiSidebar, TupaiWindow, dialog_scrolled, style,
};

use crate::runner::{
    self, LaunchOutcome, LaunchProfile, LaunchToggles, TOGGLE_SPECS, WinConfig,
};
use crate::runners_mgr::{self, ReleaseAsset, RunnerSource};
use crate::tricks::{self, ProcessOutcome, StreamProcess, TricksTool};
use crate::{APP_NAME, LaunchRequest};

struct AppState {
    paths: WinPaths,
    home: PathBuf,
    probe: RefCell<WinProbe>,
    mocked: bool,
    config: RefCell<WinConfig>,
}

impl AppState {
    fn effective_mocked(&self) -> bool {
        self.mocked || mock()
    }
}

struct TricksWidgets {
    tool: TricksTool,
    prefix_dropdown: Option<DropDown>,
    prefix_names: RefCell<Vec<String>>,
    app_id_entry: Option<Entry>,
    checks: Vec<(WinetricksVerb, CheckButton)>,
    custom_entry: Entry,
    install_button: Button,
    cancel_button: Button,
    status_label: Label,
    log_buffer: gtk::TextBuffer,
    log_view: TextView,
}

enum TricksPanel {
    Unavailable {
        #[cfg_attr(not(test), allow(dead_code))]
        info_label: Label,
    },
    Available(TricksWidgets),
}

struct RunnersWidgets {
    default_dropdown: DropDown,
    default_ids: RefCell<Vec<String>>,
    installed_box: GtkBox,
    umu_status_label: Label,
    umu_update_button: Button,
    umu_import_button: Button,
    umu_import_source: RefCell<Option<(&'static str, PathBuf)>>,
    source_dropdown: DropDown,
    fetch_button: Button,
    release_dropdown: DropDown,
    releases: RefCell<Vec<ReleaseAsset>>,
    install_button: Button,
    cancel_button: Button,
    refresh_button: Button,
    status_label: Label,
    log_buffer: gtk::TextBuffer,
    log_view: TextView,
    suppress_default_notify: Cell<bool>,
}

pub struct WinWindow {
    window: TupaiWindow,
    state: Rc<AppState>,
    stack: Stack,
    profiles_box: GtkBox,
    prefixes_box: GtkBox,
    prefix_entry: Entry,
    create_prefix_button: Button,
    prefix_status_label: Label,
    status_label: Label,
    runners: RunnersWidgets,
    runner_process: RefCell<Option<StreamProcess>>,
    runner_busy: Cell<bool>,
    tricks: TricksPanel,
    pending_commands: RefCell<VecDeque<delima_system::Command>>,
    running_process: RefCell<Option<StreamProcess>>,
    install_running: Cell<bool>,
    self_weak: RefCell<Weak<Self>>,
}

fn load_image_from_path(image: &gtk::Image, path: &Path, size: i32) {
    // GTK 4.24's Image::from_file misroutes `.ico` files through GtkSvg, producing
    // a blank paintable. Decoding via GdkTexture handles `.ico`/`.png`/`.jpg`
    // cleanly; fall back to set_from_file for SVG/other formats.
    if let Ok(texture) = gtk::gdk::Texture::from_filename(path) {
        image.set_paintable(Some(&texture));
    } else {
        image.set_from_file(Some(path));
    }
    image.set_pixel_size(size);
}

fn image_from_path(path: &Path, size: i32) -> gtk::Image {
    let image = gtk::Image::new();
    load_image_from_path(&image, path, size);
    image
}

fn clear_container(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn page_box() -> GtkBox {
    let page = GtkBox::new(Orientation::Vertical, 10);
    page.set_hexpand(true);
    page.set_vexpand(true);
    page
}

fn page_title(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("tupai-h2");
    label.set_halign(Align::Start);
    label
}

fn card_title(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("tupai-card-title");
    label.set_halign(Align::Start);
    label
}

fn caption_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("tupai-caption");
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label
}

fn form_row(label_text: &str, widget: &impl IsA<gtk::Widget>) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    let label = Label::new(Some(label_text));
    label.add_css_class("tupai-caption");
    label.set_width_chars(16);
    label.set_xalign(0.0);
    label.set_halign(Align::Start);
    widget.set_hexpand(true);
    row.append(&label);
    row.append(widget);
    row
}

fn scrolled(child: &impl IsA<gtk::Widget>) -> ScrolledWindow {
    ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_height(false)
        .vexpand(true)
        .hexpand(true)
        .child(child)
        .build()
}

fn component_prefix_names(paths: &WinPaths, config: &WinConfig) -> Vec<String> {
    let mut names = runner::known_prefixes(paths, config);
    if names.is_empty() {
        names.push("default".to_string());
    }
    names
}

fn build_runners_page() -> (GtkBox, RunnersWidgets) {
    let page = page_box();
    let header = GtkBox::new(Orientation::Horizontal, 8);
    let title = page_title("Wine & Proton Runners");
    title.set_hexpand(true);
    let refresh_button = Button::with_label("Refresh");
    refresh_button.add_css_class(style::SECONDARY);
    header.append(&title);
    header.append(&refresh_button);
    page.append(&header);

    let intro = caption_label(
        "Set the global default runner or install GE-Proton, Proton-CachyOS (v9/v10/v11), and DW-Proton directly into ~/.local/share/Steam/compatibilitytools.d/ so Steam, Settings, and Windows Apps all detect them.",
    );
    intro.set_wrap(true);
    page.append(&intro);

    let default_card = TupaiCard::new();
    default_card.add(&card_title("Global Default Runner"));
    let default_dropdown = DropDown::from_strings(&["No Wine or Proton runner detected"]);
    default_dropdown.set_hexpand(true);
    default_dropdown.update_property(&[gtk::accessible::Property::Label("Global default runner")]);
    default_card.add(&form_row("Default runner", &default_dropdown));
    page.append(default_card.widget());

    let installed_card = TupaiCard::new();
    installed_card.add(&card_title("Installed Runners"));
    let installed_box = GtkBox::new(Orientation::Vertical, 6);
    installed_box.set_hexpand(true);
    installed_card.add(&installed_box);
    page.append(installed_card.widget());

    let umu_card = TupaiCard::new();
    umu_card.add(&card_title("UMU Runtime (Steam Linux Runtime 4)"));
    let umu_status_label = caption_label("Checking umu-run and steamrt4 status…");
    umu_status_label.set_wrap(true);
    umu_card.add(&umu_status_label);
    let umu_actions = GtkBox::new(Orientation::Horizontal, 8);
    let umu_update_button = Button::with_label("Download / Update steamrt4");
    umu_update_button.add_css_class(style::SECONDARY);
    let umu_import_button = Button::with_label("Import steamrt4");
    umu_import_button.add_css_class(style::SECONDARY);
    umu_import_button.set_visible(false);
    umu_actions.append(&umu_update_button);
    umu_actions.append(&umu_import_button);
    umu_card.add(&umu_actions);
    page.append(umu_card.widget());

    let install_card = TupaiCard::new();
    install_card.add(&card_title("Install Proton from GitHub"));
    let source_labels: Vec<&str> = RunnerSource::ALL.iter().map(|s| s.label()).collect();
    let source_dropdown = DropDown::from_strings(&source_labels);
    source_dropdown.set_hexpand(true);
    source_dropdown.update_property(&[gtk::accessible::Property::Label("Proton source")]);
    let source_row = GtkBox::new(Orientation::Horizontal, 8);
    source_row.append(&source_dropdown);
    let fetch_button = Button::with_label("Fetch Releases");
    fetch_button.add_css_class(style::SECONDARY);
    source_row.append(&fetch_button);
    install_card.add(&form_row("Source", &source_row));

    let release_dropdown = DropDown::from_strings(&["Click \"Fetch Releases\" to load versions"]);
    release_dropdown.set_hexpand(true);
    release_dropdown.set_sensitive(false);
    release_dropdown.update_property(&[gtk::accessible::Property::Label("Proton release")]);
    install_card.add(&form_row("Version", &release_dropdown));

    let actions = GtkBox::new(Orientation::Horizontal, 8);
    let install_button = Button::with_label("Install Selected");
    install_button.add_css_class(style::PRIMARY);
    install_button.set_sensitive(false);
    let cancel_button = Button::with_label("Cancel");
    cancel_button.add_css_class(style::DESTRUCTIVE);
    cancel_button.set_sensitive(false);
    actions.append(&install_button);
    actions.append(&cancel_button);
    install_card.add(&actions);

    let status_label = caption_label("Ready.");
    status_label.set_wrap(true);
    status_label.set_selectable(true);
    install_card.add(&status_label);

    let log_buffer = gtk::TextBuffer::new(None::<&gtk::TextTagTable>);
    let log_view = TextView::builder()
        .buffer(&log_buffer)
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(WrapMode::WordChar)
        .build();
    log_view.update_property(&[gtk::accessible::Property::Label("Runner installation log")]);
    let log_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_height(false)
        .min_content_height(130)
        .child(&log_view)
        .build();
    install_card.add(&log_scroll);
    page.append(install_card.widget());

    (
        page,
        RunnersWidgets {
            default_dropdown,
            default_ids: RefCell::new(Vec::new()),
            installed_box,
            umu_status_label,
            umu_update_button,
            umu_import_button,
            umu_import_source: RefCell::new(None),
            source_dropdown,
            fetch_button,
            release_dropdown,
            releases: RefCell::new(Vec::new()),
            install_button,
            cancel_button,
            refresh_button,
            status_label,
            log_buffer,
            log_view,
            suppress_default_notify: Cell::new(false),
        },
    )
}

fn build_components_page(state: &Rc<AppState>) -> (GtkBox, TricksPanel) {
    let page = page_box();
    page.append(&page_title("Components"));

    let winetricks_missing = state.probe.borrow().winetricks.is_none();
    let mut info_label = None;
    if winetricks_missing {
        let card = TupaiCard::new();
        let title = card_title("winetricks is not installed");
        let body = Label::new(Some(
            "Component installation requires `winetricks`. Install it with your distribution's \
             package manager (for example: `pacman -S winetricks`, `dnf install winetricks`, or \
             `apt install winetricks`), then reopen Windows Applications to install DXVK, \
             VKD3D-Proton, Wine-Mono, VC++ 2022 Redist, and Core Fonts into a prefix.\n\n\
             Direct .exe and .msi launching still works without winetricks using Wine or Proton.",
        ));
        body.add_css_class("tupai-caption");
        body.set_wrap(true);
        body.set_xalign(0.0);
        body.set_halign(Align::Start);
        body.set_selectable(true);
        card.add(&title);
        card.add(&body);
        page.append(card.widget());
        info_label = Some(body);
    }

    let Some(tool) = tricks::available_tool(&state.probe.borrow()) else {
        return (
            page,
            TricksPanel::Unavailable {
                info_label: info_label.expect("missing tool implies missing winetricks card"),
            },
        );
    };

    let intro_text = match tool {
        TricksTool::Winetricks => {
            "Install curated components with the system winetricks tool into a chosen isolated prefix. Commands and output stream into the console below."
        }
        TricksTool::Protontricks => {
            "Install curated components with the system protontricks tool. Enter the Steam App ID whose compatibility prefix should receive them."
        }
    };
    let intro = caption_label(intro_text);
    intro.set_wrap(true);
    page.append(&intro);

    let target_card = TupaiCard::new();
    target_card.add(&card_title("Target"));
    let (prefix_dropdown, prefix_names, app_id_entry) = match tool {
        TricksTool::Winetricks => {
            let names = component_prefix_names(&state.paths, &state.config.borrow());
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let dropdown = DropDown::from_strings(&refs);
            dropdown.set_hexpand(true);
            dropdown.update_property(&[gtk::accessible::Property::Label("Prefix")]);
            target_card.add(&form_row("Prefix", &dropdown));
            (Some(dropdown), RefCell::new(names), None)
        }
        TricksTool::Protontricks => {
            let entry = Entry::new();
            entry.set_placeholder_text(Some("Steam App ID (e.g. 620)"));
            entry.update_property(&[gtk::accessible::Property::Label("Steam App ID")]);
            target_card.add(&form_row("Steam App ID", &entry));
            (None, RefCell::new(Vec::new()), Some(entry))
        }
    };
    page.append(target_card.widget());

    let components_card = TupaiCard::new();
    components_card.add(&card_title("Curated Components"));
    let components_hint = caption_label(
        "Check one or more components. DXVK, VKD3D-Proton, Wine-Mono, VC++ and fonts are installed through the system tool.",
    );
    components_hint.set_wrap(true);
    components_card.add(&components_hint);
    let mut checks = Vec::new();
    for component in tricks::components() {
        let check = CheckButton::with_label(&format!(
            "{} — {}",
            component.label,
            component.verb.description()
        ));
        check.set_halign(Align::Start);
        check.update_property(&[gtk::accessible::Property::Label(component.label)]);
        components_card.add(&check);
        checks.push((component.verb, check));
    }
    page.append(components_card.widget());

    let custom_card = TupaiCard::new();
    custom_card.add(&card_title("Custom Verbs"));
    let custom_hint = caption_label(
        "Enter custom winetricks verbs separated by spaces or commas (for example: win10 d3dcompiler_47).",
    );
    custom_hint.set_wrap(true);
    custom_card.add(&custom_hint);
    let custom_entry = Entry::new();
    custom_entry.set_placeholder_text(Some("Custom verbs"));
    custom_entry.update_property(&[gtk::accessible::Property::Label("Custom verbs")]);
    custom_card.add(&custom_entry);
    page.append(custom_card.widget());

    let actions = GtkBox::new(Orientation::Horizontal, 8);
    let install_button = Button::with_label("Install Components");
    install_button.add_css_class(style::PRIMARY);
    let cancel_button = Button::with_label("Cancel");
    cancel_button.add_css_class(style::DESTRUCTIVE);
    cancel_button.set_sensitive(false);
    actions.append(&install_button);
    actions.append(&cancel_button);
    page.append(&actions);

    let status_label = caption_label("No components installed yet.");
    status_label.set_wrap(true);
    page.append(&status_label);

    let log_title = card_title("Log");
    page.append(&log_title);
    let log_buffer = gtk::TextBuffer::new(None::<&gtk::TextTagTable>);
    let log_view = TextView::builder()
        .buffer(&log_buffer)
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(WrapMode::WordChar)
        .build();
    log_view.update_property(&[gtk::accessible::Property::Label("Installation log")]);
    let log_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_height(false)
        .min_content_height(140)
        .child(&log_view)
        .build();
    let log_card = TupaiCard::new();
    log_card.add(&log_scroll);
    page.append(log_card.widget());

    (
        page,
        TricksPanel::Available(TricksWidgets {
            tool,
            prefix_dropdown,
            prefix_names,
            app_id_entry,
            checks,
            custom_entry,
            install_button,
            cancel_button,
            status_label,
            log_buffer,
            log_view,
        }),
    )
}

impl WinWindow {
    /// Builds the main Windows Apps window from the process environment.
    pub fn new(
        application: &impl IsA<gtk::Application>,
        request: Option<LaunchRequest>,
    ) -> Rc<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(glib::home_dir);
        let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let paths = win::paths_with(xdg.as_deref(), Some(&home)).unwrap_or_else(|| {
            let root = home.join(".local/share/delima-win");
            WinPaths {
                prefixes: root.join("prefixes"),
                config: root.join("config.conf"),
                root,
            }
        });
        let probe = win::probe();
        let mocked = mock();
        Self::new_with(application, paths, home, probe, mocked, request)
    }

    /// Builds the window with explicit state, used by tests.
    pub fn new_with(
        application: &impl IsA<gtk::Application>,
        paths: WinPaths,
        home: PathBuf,
        probe: WinProbe,
        mocked: bool,
        request: Option<LaunchRequest>,
    ) -> Rc<Self> {
        let config = runner::load_config(&paths.config);
        let state = Rc::new(AppState {
            paths,
            home,
            probe: RefCell::new(probe),
            mocked,
            config: RefCell::new(config),
        });
        let window = TupaiWindow::new(application, APP_NAME);

        let sidebar = TupaiSidebar::new();
        sidebar.add_brand(APP_NAME, "Wine, Proton & Prefixes");
        sidebar.add_heading("Manage");
        let apps_item = sidebar.add_item("applications-system-symbolic", "Applications");
        let prefixes_item = sidebar.add_item("folder-symbolic", "Prefixes");
        let runners_item = sidebar.add_item("applications-games-symbolic", "Runners");
        let components_item = sidebar.add_item("emblem-system-symbolic", "Components");
        apps_item.set_selected(true);
        window.set_sidebar(&sidebar);

        let stack = Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.set_margin_top(10);
        stack.set_margin_bottom(10);
        stack.set_margin_start(12);
        stack.set_margin_end(12);

        // --- Applications page -------------------------------------------
        let apps_page = page_box();
        let apps_header = GtkBox::new(Orientation::Horizontal, 8);
        let apps_heading = page_title("Saved Applications");
        apps_heading.set_hexpand(true);
        let add_game_button = Button::with_label("Add Game");
        add_game_button.add_css_class(style::PRIMARY);
        add_game_button.set_tooltip_text(Some("Add a Windows game with Game category and icon"));
        let open_button = Button::with_label("Open .exe / .msi");
        open_button.add_css_class(style::SECONDARY);
        open_button.set_tooltip_text(Some("Choose a Windows .exe or .msi to launch"));
        apps_header.append(&apps_heading);
        apps_header.append(&add_game_button);
        apps_header.append(&open_button);
        apps_page.append(&apps_header);
        let apps_hint = caption_label(
            "Open a Windows executable or installer to configure its runner, isolated prefix and launch options. Saved profiles launch directly when the same app is opened again.",
        );
        apps_hint.set_wrap(true);
        apps_page.append(&apps_hint);
        let profiles_box = GtkBox::new(Orientation::Vertical, 8);
        profiles_box.set_hexpand(true);
        apps_page.append(&scrolled(&profiles_box));
        let status_label = caption_label("Ready.");
        status_label.set_wrap(true);
        status_label.set_selectable(true);
        apps_page.append(&status_label);
        stack.add_named(&apps_page, Some("apps"));

        // --- Prefixes page -----------------------------------------------
        let prefixes_page = page_box();
        prefixes_page.append(&page_title("Isolated Prefixes"));
        let prefixes_hint = caption_label(
            "Each named prefix lives under $XDG_DATA_HOME/delima-win/prefixes/<name>. Choose it in a launch profile or the Components page.",
        );
        prefixes_hint.set_wrap(true);
        prefixes_page.append(&prefixes_hint);
        let prefix_row = GtkBox::new(Orientation::Horizontal, 8);
        let prefix_entry = Entry::new();
        prefix_entry.set_placeholder_text(Some("New prefix name (e.g. games)"));
        prefix_entry.set_hexpand(true);
        prefix_entry.update_property(&[gtk::accessible::Property::Label("New prefix name")]);
        let create_prefix_button = Button::with_label("Create Prefix");
        create_prefix_button.add_css_class(style::PRIMARY);
        prefix_row.append(&prefix_entry);
        prefix_row.append(&create_prefix_button);
        prefixes_page.append(&prefix_row);
        let prefixes_box = GtkBox::new(Orientation::Vertical, 8);
        prefixes_box.set_hexpand(true);
        prefixes_page.append(&scrolled(&prefixes_box));
        let prefix_status_label = caption_label("Ready.");
        prefix_status_label.set_wrap(true);
        prefix_status_label.set_selectable(true);
        prefixes_page.append(&prefix_status_label);
        stack.add_named(&prefixes_page, Some("prefixes"));

        // --- Runners page ------------------------------------------------
        let (runners_page, runners) = build_runners_page();
        stack.add_named(&scrolled(&runners_page), Some("runners"));

        // --- Components page ---------------------------------------------
        let (components_page, tricks) = build_components_page(&state);
        stack.add_named(&scrolled(&components_page), Some("components"));

        window.content().append(&stack);

        let window_rc = Rc::new(Self {
            window,
            state,
            stack,
            profiles_box,
            prefixes_box,
            prefix_entry,
            create_prefix_button,
            prefix_status_label,
            status_label,
            runners,
            runner_process: RefCell::new(None),
            runner_busy: Cell::new(false),
            tricks,
            pending_commands: RefCell::new(VecDeque::new()),
            running_process: RefCell::new(None),
            install_running: Cell::new(false),
            self_weak: RefCell::new(Weak::new()),
        });
        *window_rc.self_weak.borrow_mut() = Rc::downgrade(&window_rc);

        wire_sidebar(&window_rc, &apps_item, "apps");
        wire_sidebar(&window_rc, &prefixes_item, "prefixes");
        wire_sidebar(&window_rc, &runners_item, "runners");
        wire_sidebar(&window_rc, &components_item, "components");

        {
            let weak = Rc::downgrade(&window_rc);
            add_game_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_file_picker_with_game(true);
                }
            });
        }
        {
            let weak = Rc::downgrade(&window_rc);
            open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_file_picker_with_game(false);
                }
            });
        }
        window_rc.wire_runners();
        {
            let weak = Rc::downgrade(&window_rc);
            window_rc.create_prefix_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.create_prefix_from_entry();
                }
            });
        }
        if let TricksPanel::Available(panel) = &window_rc.tricks {
            let install_button = panel.install_button.clone();
            let cancel_button = panel.cancel_button.clone();
            let weak = Rc::downgrade(&window_rc);
            install_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.start_tricks_install();
                }
            });
            let weak = Rc::downgrade(&window_rc);
            cancel_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.cancel_tricks_install();
                }
            });
        }

        window_rc.refresh_profiles();
        window_rc.refresh_prefixes();
        window_rc.refresh_runners();
        window_rc.refresh_component_prefixes();
        if let Some(request) = request {
            window_rc.handle_request(request);
        }
        window_rc
    }

    /// The Tupai window backing this view.
    pub fn window(&self) -> &TupaiWindow {
        &self.window
    }

    /// Shows the main window.
    pub fn present(&self) {
        self.window.window().present();
    }

    fn set_status(&self, message: impl Into<String>) {
        self.status_label.set_text(&message.into());
    }

    pub fn handle_request(self: &Rc<Self>, request: LaunchRequest) {
        let app_path = runner::normalize_app_path(&request.path);
        let saved = self.state.config.borrow().profile(&app_path).cloned();
        if saved.is_some() && !app_path.is_file() {
            let dialog = self.open_launch_dialog(&app_path, None, None);
            dialog.inner.error_label.set_text("Executable not found. Check the drive or browse to the new location.");
            return;
        }
        let can_direct = saved.as_ref().is_some_and(|profile| {
            let prefix_matches = request
                .prefix
                .as_deref()
                .is_none_or(|prefix| prefix == profile.prefix);
            let runner_matches = request
                .runner
                .as_deref()
                .is_none_or(|runner| runner == profile.runner);
            prefix_matches
                && runner_matches
                && runner::resolve_runner(&self.state.probe.borrow(), &profile.runner).is_some()
        });
        if can_direct {
            if let Some(profile) = saved {
                self.launch_saved(&profile);
                self.stack.set_visible_child_name("apps");
                return;
            }
        }
        self.open_launch_dialog(&app_path, request.prefix.as_deref(), request.runner.as_deref());
    }

    fn launch_saved(self: &Rc<Self>, profile: &LaunchProfile) {
        if !self.state.effective_mocked() {
            if let Err(error) = runner::ensure_prefix(&self.state.paths, &profile.prefix) {
                self.set_status(error);
                return;
            }
        }
        let weak = Rc::downgrade(self);
        let name = profile.name.clone();
        match runner::launch_profile_monitored(
            profile,
            &self.state.probe.borrow(),
            &self.state.paths,
            Some(&self.state.home),
            self.state.mocked,
            move |status, log_path| {
                if let Some(window) = weak.upgrade() {
                    if status == 0 {
                        window.set_status(format!("{name} exited (code 0). Log: {}", log_path.display()));
                    } else {
                        window.set_status(format!("{name} exited with code {status}. Log: {}", log_path.display()));
                    }
                }
            },
        ) {
            Ok(LaunchOutcome::Launched { command }) => {
                let log = runner::launch_log_path(&self.state.paths, profile);
                self.set_status(format!(
                    "Launched {}: {command}  (log: {})",
                    profile.name,
                    log.display()
                ));
            }
            Ok(LaunchOutcome::Mocked { command }) => {
                self.set_status(format!("Mock launch {}: {command}", profile.name));
            }
            Err(error) => self.set_status(error),
        }
    }

    fn open_file_picker_with_game(self: &Rc<Self>, mark_as_game: bool) {
        let parent = self.window.window().clone();
        let picker = TupaiFilePicker::new(Some(&parent), TupaiFilePickerMode::OpenFiles);
        picker.set_title(if mark_as_game {
            "Add Windows Game"
        } else {
            "Open Windows Application"
        });
        picker.set_accept_label("Choose");
        picker.set_filters(&[
            TupaiFileFilter {
                label: "Windows Applications (*.exe, *.msi)".to_string(),
                patterns: vec![
                    "*.exe".to_string(),
                    "*.EXE".to_string(),
                    "*.msi".to_string(),
                    "*.MSI".to_string(),
                ],
            },
            TupaiFileFilter {
                label: "All Files".to_string(),
                patterns: vec!["*".to_string()],
            },
        ]);
        picker.set_current_filter(Some(0));
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            if let Some(path) = paths.first() {
                if let Some(window) = weak.upgrade() {
                    window.open_launch_dialog_with_game(path, None, None, mark_as_game);
                }
            }
        });
        picker.present();
    }

    fn open_launch_dialog(
        self: &Rc<Self>,
        path: &Path,
        prefix: Option<&str>,
        runner_id: Option<&str>,
    ) -> LaunchDialog {
        self.open_launch_dialog_with_game(path, prefix, runner_id, false)
    }

    fn open_launch_dialog_with_game(
        self: &Rc<Self>,
        path: &Path,
        prefix: Option<&str>,
        runner_id: Option<&str>,
        default_is_game: bool,
    ) -> LaunchDialog {
        let profile = self.state.config.borrow().profile(path).cloned();
        let on_changed: Rc<dyn Fn()> = {
            let weak = Rc::downgrade(self);
            Rc::new(move || {
                if let Some(window) = weak.upgrade() {
                    window.refresh_profiles();
                    window.refresh_prefixes();
                    window.refresh_runners();
                    window.refresh_component_prefixes();
                }
            })
        };
        let on_status: Rc<dyn Fn(String)> = {
            let weak = Rc::downgrade(self);
            Rc::new(move |message| {
                if let Some(window) = weak.upgrade() {
                    window.set_status(message);
                }
            })
        };
        let parent = self.window.window().clone();
        let dialog = LaunchDialog::new(
            Some(&parent),
            Rc::clone(&self.state),
            path,
            profile.as_ref(),
            prefix,
            runner_id,
            default_is_game,
            on_changed,
            on_status,
        );
        dialog.present();
        dialog
    }

    fn refresh_profiles(self: &Rc<Self>) {
        clear_container(&self.profiles_box);
        let profiles: Vec<LaunchProfile> = self
            .state
            .config
            .borrow()
            .profiles
            .values()
            .cloned()
            .collect();
        if profiles.is_empty() {
            let empty = caption_label(
                "No saved applications yet. Click \"Open .exe / .msi\" or open a Windows app from the file manager.",
            );
            empty.set_wrap(true);
            self.profiles_box.append(&empty);
            return;
        }
        for profile in profiles {
            let card = TupaiCard::new();
            let header = GtkBox::new(Orientation::Horizontal, 10);
            let icon = match profile.icon_path.as_deref().filter(|p| p.is_file()) {
                Some(path) => image_from_path(path, 32),
                None => {
                    let img = gtk::Image::from_icon_name(if profile.is_game {
                        "applications-games-symbolic"
                    } else {
                        "applications-system-symbolic"
                    });
                    img.set_pixel_size(28);
                    img
                }
            };
            icon.set_valign(Align::Center);
            let title_col = GtkBox::new(Orientation::Vertical, 2);
            title_col.set_hexpand(true);
            let title = Label::new(Some(&profile.name));
            title.add_css_class("tupai-card-title");
            title.set_halign(Align::Start);
            let path_label = Label::new(Some(profile.app_path.to_string_lossy().as_ref()));
            path_label.add_css_class("tupai-caption");
            path_label.set_halign(Align::Start);
            path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            path_label.set_tooltip_text(Some(profile.app_path.to_string_lossy().as_ref()));
            title_col.append(&title);
            title_col.append(&path_label);
            header.append(&icon);
            header.append(&title_col);

            let runner_label = runner::resolve_runner(&self.state.probe.borrow(), &profile.runner)
                .map(|runner| runner.label)
                .unwrap_or_else(|| format!("{} (not installed)", profile.runner));
            let kind_label = if profile.is_game {
                "Game"
            } else if runner::is_msi_path(&profile.app_path) {
                "MSI installer"
            } else {
                "EXE application"
            };
            let mut meta = format!(
                "Runner: {runner_label}  •  Prefix: {}  •  {kind_label}",
                profile.prefix,
            );
            let enabled = profile.toggles.enabled_keys();
            if !enabled.is_empty() {
                meta.push_str(&format!("  •  Toggles: {}", enabled.join(", ")));
            }
            if profile.runner.starts_with(runner::RUNNER_PROTON_PREFIX) {
                if profile.use_umu {
                    let game_id = if profile.umu_game_id.trim().is_empty() {
                        runner::infer_umu_game_id(&profile.app_path)
                    } else {
                        profile.umu_game_id.trim()
                    };
                    meta.push_str(&format!("  •  UMU: {game_id}"));
                } else {
                    meta.push_str("  •  UMU: off");
                }
            }
            if !profile.custom_env.is_empty() {
                meta.push_str(&format!("  •  Env: {}", profile.custom_env.len()));
            }
            if !profile.args.is_empty() {
                meta.push_str(&format!(
                    "  •  Args: {}",
                    runner::format_arguments(&profile.args)
                ));
            }
            let meta_label = caption_label(&meta);
            meta_label.set_wrap(true);

            let row = GtkBox::new(Orientation::Horizontal, 6);
            let launch_button = Button::with_label("Launch");
            launch_button.add_css_class(style::PRIMARY);
            let edit_button = Button::with_label("Edit");
            edit_button.add_css_class(style::SECONDARY);
            let shortcut_exists = runner::desktop_shortcut_path(&self.state.home, &profile).exists();
            let shortcut_button = Button::with_label(if shortcut_exists {
                "Update Shortcut"
            } else {
                "Create Desktop/Launcher Shortcut"
            });
            shortcut_button.add_css_class(style::SECONDARY);
            shortcut_button.set_tooltip_text(Some("Create or update launcher shortcut with icon"));
            let remove_button = Button::with_label("Remove");
            remove_button.add_css_class(style::DESTRUCTIVE);
            row.append(&launch_button);
            row.append(&edit_button);
            row.append(&shortcut_button);
            if shortcut_exists {
                let rm_shortcut = Button::with_label("Remove Shortcut");
                rm_shortcut.add_css_class(style::SECONDARY);
                let weak = Rc::downgrade(self);
                let profile = profile.clone();
                rm_shortcut.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        match runner::remove_desktop_shortcut(&window.state.home, &profile) {
                            Ok(true) => {
                                window.refresh_profiles();
                                window.set_status(format!("Removed shortcut for {}.", profile.name));
                            }
                            Ok(false) => window.refresh_profiles(),
                            Err(error) => window.set_status(error),
                        }
                    }
                });
                row.append(&rm_shortcut);
            }
            row.append(&remove_button);

            {
                let weak = Rc::downgrade(self);
                let profile = profile.clone();
                launch_button.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.launch_saved(&profile);
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let path = profile.app_path.clone();
                edit_button.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.open_launch_dialog(&path, None, None);
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let profile = profile.clone();
                shortcut_button.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        let saved = runner::save_profile(
                            &window.state.home,
                            &window.state.paths,
                            &mut window.state.config.borrow_mut(),
                            Some(&profile),
                            profile.clone(),
                            true,
                        );
                        match saved {
                            Ok(updated) => {
                                let path = runner::desktop_shortcut_path(&window.state.home, &updated);
                                window.refresh_profiles();
                                window.set_status(format!(
                                    "Shortcut created: {}",
                                    path.display()
                                ));
                            }
                            Err(error) => window.set_status(error),
                        }
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let profile = profile.clone();
                remove_button.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.confirm_remove_profile(&profile);
                    }
                });
            }

            card.add(&header);
            card.add(&meta_label);
            card.add(&row);
            self.profiles_box.append(card.widget());
        }
    }

    fn confirm_remove_profile(self: &Rc<Self>, profile: &LaunchProfile) {
        let parent = self.window.window().clone();
        let shared = runner::is_prefix_shared(
            &self.state.config.borrow(),
            &profile.prefix,
            &profile.app_path,
        );
        let prefix_dir = win::prefix_dir(&self.state.paths, &profile.prefix);
        let prefix_exists = prefix_dir.as_ref().is_some_and(|dir| dir.exists());
        let dialog = TupaiDialog::new(Some(&parent), &format!("Remove {}", profile.name), 440, 260);
        dialog.window().set_modal(true);

        let body = page_box();
        body.set_margin_top(14);
        body.set_margin_bottom(14);
        body.set_margin_start(14);
        body.set_margin_end(14);
        let msg = caption_label(&format!(
            "Remove \"{}\" from Windows Apps and delete its launcher shortcut?",
            profile.name
        ));
        msg.set_wrap(true);
        body.append(&msg);

        let delete_prefix_check = CheckButton::with_label(&if shared {
            format!("Prefix \"{}\" is shared by another app (kept)", profile.prefix)
        } else {
            format!("Also delete prefix \"{}\"", profile.prefix)
        });
        delete_prefix_check.set_halign(Align::Start);
        delete_prefix_check.set_active(!shared && prefix_exists);
        delete_prefix_check.set_sensitive(!shared && prefix_exists);
        body.append(&delete_prefix_check);
        if !shared
            && let Some(dir) = &prefix_dir
            && prefix_exists
        {
            let path_note = caption_label(&dir.to_string_lossy());
            path_note.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            body.append(&path_note);
        }
        dialog.content().append(&body);

        let cancel_btn = Button::with_label("Cancel");
        cancel_btn.add_css_class(style::SECONDARY);
        let remove_btn = Button::with_label("Remove");
        remove_btn.add_css_class(style::DESTRUCTIVE);
        dialog.add_action(&cancel_btn);
        dialog.add_action(&remove_btn);

        let dialog_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| dialog_cancel.close());

        let weak = Rc::downgrade(self);
        let profile = profile.clone();
        let dialog_done = dialog.clone();
        remove_btn.connect_clicked(move |_| {
            let Some(window) = weak.upgrade() else {
                dialog_done.close();
                return;
            };
            let removed = {
                let mut config = window.state.config.borrow_mut();
                let removed = config.remove(&profile.app_path);
                if removed {
                    if let Err(error) = runner::save_config(&window.state.paths.config, &config) {
                        window.set_status(error);
                        dialog_done.close();
                        return;
                    }
                }
                removed
            };
            let mut details = Vec::new();
            match runner::remove_desktop_shortcut(&window.state.home, &profile) {
                Ok(true) => details.push("shortcut removed".to_string()),
                Ok(false) => {}
                Err(error) => details.push(format!("shortcut error: {error}")),
            }
            if delete_prefix_check.is_active() && !window.state.effective_mocked() {
                match runner::remove_prefix(&window.state.paths, &profile.prefix) {
                    Ok(true) => details.push(format!("prefix \"{}\" deleted", profile.prefix)),
                    Ok(false) => {}
                    Err(error) => details.push(format!("prefix error: {error}")),
                }
            }
            if removed {
                window.refresh_profiles();
                window.refresh_prefixes();
                window.refresh_component_prefixes();
                let summary = if details.is_empty() {
                    format!("Removed {}.", profile.name)
                } else {
                    format!("Removed {} ({}).", profile.name, details.join(", "))
                };
                window.set_status(summary);
            }
            dialog_done.close();
        });
        dialog.present();
    }

    fn refresh_prefixes(self: &Rc<Self>) {
        clear_container(&self.prefixes_box);
        let names = runner::known_prefixes(&self.state.paths, &self.state.config.borrow());
        if names.is_empty() {
            let empty = caption_label(
                "No prefixes yet. Create one above, or save a launch profile to register its prefix.",
            );
            empty.set_wrap(true);
            self.prefixes_box.append(&empty);
            return;
        }
        let mounts = if self.state.effective_mocked() {
            Vec::new()
        } else {
            runner::detected_mount_paths()
        };
        for name in names {
            let card = TupaiCard::new();
            let header = GtkBox::new(Orientation::Horizontal, 8);
            let title_col = GtkBox::new(Orientation::Vertical, 2);
            title_col.set_hexpand(true);
            let title = Label::new(Some(&name));
            title.add_css_class("tupai-card-title");
            title.set_halign(Align::Start);
            let path = win::prefix_dir(&self.state.paths, &name)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            let path_label = caption_label(&path);
            path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            path_label.set_tooltip_text(Some(&path));
            title_col.append(&title);
            title_col.append(&path_label);
            let map_btn = Button::with_label("Map Drive…");
            map_btn.add_css_class(style::SECONDARY);
            {
                let weak = Rc::downgrade(self);
                let prefix_name = name.clone();
                map_btn.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.open_map_drive_dialog(&prefix_name);
                    }
                });
            }
            let delete_btn = Button::with_label("Delete");
            delete_btn.add_css_class(style::DESTRUCTIVE);
            delete_btn.set_tooltip_text(Some("Delete this isolated prefix directory"));
            {
                let weak = Rc::downgrade(self);
                let prefix_name = name.clone();
                delete_btn.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.confirm_delete_prefix(&prefix_name);
                    }
                });
            }
            header.append(&title_col);
            header.append(&map_btn);
            header.append(&delete_btn);
            card.add(&header);

            let drives = runner::list_drive_mappings(&self.state.paths, &name);
            if !drives.is_empty() {
                let heading = caption_label("Mapped Drives:");
                card.add(&heading);
                for (letter, target) in &drives {
                    let row = GtkBox::new(Orientation::Horizontal, 8);
                    let text = caption_label(&format!("{letter}:  →  {}", target.display()));
                    text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                    text.set_tooltip_text(Some(&target.to_string_lossy()));
                    row.append(&text);
                    if !runner::is_reserved_drive(*letter) {
                        let rm = Button::with_label("Remove");
                        rm.add_css_class(style::SECONDARY);
                        let weak = Rc::downgrade(self);
                        let prefix_name = name.clone();
                        let drive_letter = *letter;
                        rm.connect_clicked(move |_| {
                            if let Some(window) = weak.upgrade() {
                                match runner::remove_drive_mapping(
                                    &window.state.paths,
                                    &prefix_name,
                                    drive_letter,
                                ) {
                                    Ok(_) => {
                                        window.refresh_prefixes();
                                        window.prefix_status_label.set_text(&format!(
                                            "Unmapped {drive_letter}: from prefix \"{prefix_name}\"."
                                        ));
                                    }
                                    Err(error) => window.prefix_status_label.set_text(&error),
                                }
                            }
                        });
                        row.append(&rm);
                    }
                    card.add(&row);
                }
            }

            let unmapped_mounts: Vec<PathBuf> = mounts
                .iter()
                .filter(|mount| !drives.iter().any(|(_, target)| target == *mount))
                .cloned()
                .collect();
            if !unmapped_mounts.is_empty() {
                let quick_row = GtkBox::new(Orientation::Horizontal, 6);
                quick_row.append(&caption_label("Quick add:"));
                for mount in unmapped_mounts.into_iter().take(4) {
                    let label_name = mount
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("mount");
                    let btn = Button::with_label(&format!("+ {label_name}"));
                    btn.add_css_class(style::SECONDARY);
                    btn.set_tooltip_text(Some(&format!("Map {}", mount.display())));
                    let weak = Rc::downgrade(self);
                    let prefix_name = name.clone();
                    btn.connect_clicked(move |_| {
                        let Some(window) = weak.upgrade() else {
                            return;
                        };
                        let existing =
                            runner::list_drive_mappings(&window.state.paths, &prefix_name);
                        let Some(letter) = runner::next_free_drive_letter(&existing) else {
                            window
                                .prefix_status_label
                                .set_text("No free drive letters (D:–Y:) available.");
                            return;
                        };
                        match runner::set_drive_mapping(
                            &window.state.paths,
                            &prefix_name,
                            letter,
                            &mount,
                        ) {
                            Ok(_) => {
                                window.refresh_prefixes();
                                window.prefix_status_label.set_text(&format!(
                                    "Mapped {letter}: → {} in prefix \"{prefix_name}\".",
                                    mount.display()
                                ));
                            }
                            Err(error) => window.prefix_status_label.set_text(&error),
                        }
                    });
                    quick_row.append(&btn);
                }
                card.add(&quick_row);
            }

            self.prefixes_box.append(card.widget());
        }
    }

    fn confirm_delete_prefix(self: &Rc<Self>, prefix_name: &str) {
        let parent = self.window.window().clone();
        let used_by: Vec<String> = self
            .state
            .config
            .borrow()
            .profiles
            .values()
            .filter(|profile| profile.prefix == prefix_name)
            .map(|profile| profile.name.clone())
            .collect();
        let prefix_dir = win::prefix_dir(&self.state.paths, prefix_name);
        let dialog = TupaiDialog::new(
            Some(&parent),
            &format!("Delete Prefix {prefix_name}"),
            440,
            230,
        );
        dialog.window().set_modal(true);

        let body = page_box();
        body.set_margin_top(14);
        body.set_margin_bottom(14);
        body.set_margin_start(14);
        body.set_margin_end(14);
        let msg = caption_label(&format!(
            "Permanently delete prefix \"{prefix_name}\" and everything inside it?"
        ));
        msg.set_wrap(true);
        body.append(&msg);
        if let Some(dir) = &prefix_dir {
            let path_label = caption_label(&dir.to_string_lossy());
            path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            body.append(&path_label);
        }
        if !used_by.is_empty() {
            let warn = Label::new(Some(&format!(
                "Warning: still referenced by {}.",
                used_by.join(", ")
            )));
            warn.add_css_class("tupai-inline-warning");
            warn.set_halign(Align::Start);
            warn.set_wrap(true);
            body.append(&warn);
        }
        dialog.content().append(&body);

        let cancel_btn = Button::with_label("Cancel");
        cancel_btn.add_css_class(style::SECONDARY);
        let delete_btn = Button::with_label("Delete Prefix");
        delete_btn.add_css_class(style::DESTRUCTIVE);
        dialog.add_action(&cancel_btn);
        dialog.add_action(&delete_btn);

        let dialog_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| dialog_cancel.close());

        let weak = Rc::downgrade(self);
        let name_owned = prefix_name.to_string();
        let dialog_done = dialog.clone();
        delete_btn.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                if window.state.effective_mocked() {
                    window
                        .prefix_status_label
                        .set_text(&format!("Mock delete prefix \"{name_owned}\"."));
                } else {
                    match runner::remove_prefix(&window.state.paths, &name_owned) {
                        Ok(true) => {
                            window.refresh_prefixes();
                            window.refresh_component_prefixes();
                            window
                                .prefix_status_label
                                .set_text(&format!("Deleted prefix \"{name_owned}\"."));
                        }
                        Ok(false) => {
                            window.refresh_prefixes();
                            window
                                .prefix_status_label
                                .set_text(&format!("Prefix \"{name_owned}\" does not exist."));
                        }
                        Err(error) => window.prefix_status_label.set_text(&error),
                    }
                }
            }
            dialog_done.close();
        });
        dialog.present();
    }

    fn open_map_drive_dialog(self: &Rc<Self>, prefix_name: &str) {
        let parent = self.window.window().clone();
        let existing = runner::list_drive_mappings(&self.state.paths, prefix_name);
        let letters: Vec<char> = ('D'..='Y').collect();
        let labels: Vec<String> = letters.iter().map(|c| format!("{c}:")).collect();
        let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let dialog = TupaiDialog::new(
            Some(&parent),
            &format!("Map Drive for {prefix_name}"),
            460,
            250,
        );
        dialog.window().set_modal(true);

        let body = page_box();
        body.set_margin_top(14);
        body.set_margin_bottom(14);
        body.set_margin_start(14);
        body.set_margin_end(14);

        let letter_dd = DropDown::from_strings(&label_refs);
        if let Some(next) = runner::next_free_drive_letter(&existing)
            && let Some(pos) = letters.iter().position(|c| *c == next)
        {
            letter_dd.set_selected(pos as u32);
        }
        body.append(&form_row("Drive letter", &letter_dd));

        let path_entry = Entry::new();
        path_entry.set_placeholder_text(Some("/mnt/second"));
        path_entry.set_hexpand(true);
        let browse_btn = Button::with_label("Browse…");
        browse_btn.add_css_class(style::SECONDARY);
        let path_row = GtkBox::new(Orientation::Horizontal, 8);
        path_row.append(&path_entry);
        path_row.append(&browse_btn);
        body.append(&form_row("Linux folder", &path_row));

        let err_label = Label::new(None);
        err_label.add_css_class("tupai-inline-warning");
        err_label.set_halign(Align::Start);
        err_label.set_wrap(true);
        body.append(&err_label);
        dialog.content().append(&body);

        let cancel_btn = Button::with_label("Cancel");
        cancel_btn.add_css_class(style::SECONDARY);
        let save_btn = Button::with_label("Map Drive");
        save_btn.add_css_class(style::PRIMARY);
        dialog.add_action(&cancel_btn);
        dialog.add_action(&save_btn);

        {
            let parent_browse = dialog.window().clone();
            let entry_clone = path_entry.clone();
            browse_btn.connect_clicked(move |_| {
                let picker =
                    TupaiFilePicker::new(Some(&parent_browse), TupaiFilePickerMode::OpenFolders);
                picker.set_title("Choose Drive Folder");
                picker.set_accept_label("Use Folder");
                let entry_inner = entry_clone.clone();
                picker.connect_accept(move |paths| {
                    if let Some(folder) = paths.first() {
                        entry_inner.set_text(&folder.to_string_lossy());
                    }
                });
                picker.present();
            });
        }

        let dialog_cancel = dialog.clone();
        cancel_btn.connect_clicked(move |_| dialog_cancel.close());

        let weak = Rc::downgrade(self);
        let prefix_owned = prefix_name.to_string();
        let dialog_save = dialog.clone();
        save_btn.connect_clicked(move |_| {
            let Some(window) = weak.upgrade() else {
                dialog_save.close();
                return;
            };
            let idx = letter_dd.selected() as usize;
            let Some(&letter) = letters.get(idx) else {
                err_label.set_text("Choose a drive letter.");
                return;
            };
            let raw = path_entry.text().trim().to_string();
            if raw.is_empty() {
                err_label.set_text("Enter or browse to a Linux folder.");
                return;
            }
            let target = PathBuf::from(&raw);
            match runner::set_drive_mapping(&window.state.paths, &prefix_owned, letter, &target) {
                Ok(_) => {
                    window.refresh_prefixes();
                    window.prefix_status_label.set_text(&format!(
                        "Mapped {letter}: → {} in prefix \"{prefix_owned}\".",
                        target.display()
                    ));
                    dialog_save.close();
                }
                Err(error) => err_label.set_text(&error),
            }
        });
        dialog.present();
    }

    fn refresh_component_prefixes(&self) {
        let TricksPanel::Available(panel) = &self.tricks else {
            return;
        };
        let Some(dropdown) = &panel.prefix_dropdown else {
            return;
        };
        let old_names = panel.prefix_names.borrow().clone();
        let old_selected = old_names
            .get(dropdown.selected() as usize)
            .cloned();
        let names = component_prefix_names(&self.state.paths, &self.state.config.borrow());
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let list = StringList::new(&refs);
        dropdown.set_model(Some(&list));
        *panel.prefix_names.borrow_mut() = names.clone();
        let index = old_selected
            .and_then(|name| names.iter().position(|candidate| candidate == &name))
            .unwrap_or(0);
        dropdown.set_selected(index as u32);
    }

    fn create_prefix_from_entry(self: &Rc<Self>) {
        let raw = self.prefix_entry.text().to_string();
        let name = raw.trim();
        if name.is_empty() {
            self.set_status("Enter a prefix name first.");
            return;
        }
        match runner::ensure_prefix(&self.state.paths, name) {
            Ok(path) => {
                self.prefix_entry.set_text("");
                self.refresh_prefixes();
                self.refresh_component_prefixes();
                self.set_status(format!("Prefix ready: {}", path.display()));
            }
            Err(error) => self.set_status(error),
        }
    }

    fn append_log(&self, line: &str) {
        let TricksPanel::Available(panel) = &self.tricks else {
            return;
        };
        let mut end = panel.log_buffer.end_iter();
        panel.log_buffer.insert(&mut end, line);
        let mut end = panel.log_buffer.end_iter();
        panel.log_buffer.insert(&mut end, "\n");
        let tail = panel.log_buffer.end_iter();
        let mark = panel.log_buffer.create_mark(None, &tail, false);
        panel.log_view.scroll_mark_onscreen(&mark);
        panel.log_buffer.delete_mark(&mark);
    }

    fn clear_log(&self) {
        if let TricksPanel::Available(panel) = &self.tricks {
            panel.log_buffer.set_text("");
        }
    }

    fn start_tricks_install(&self) {
        if self.install_running.get() {
            return;
        }
        let TricksPanel::Available(panel) = &self.tricks else {
            return;
        };
        let tool = panel.tool;
        let selected: Vec<WinetricksVerb> = panel
            .checks
            .iter()
            .filter(|(_, check)| check.is_active())
            .map(|(verb, _)| *verb)
            .collect();
        let custom = panel.custom_entry.text().to_string();
        let prefix_path: PathBuf;
        let app_id: u32;
        match tool {
            TricksTool::Winetricks => {
                let index = panel
                    .prefix_dropdown
                    .as_ref()
                    .map(|dropdown| dropdown.selected() as usize)
                    .unwrap_or(0);
                let prefix_name = panel
                    .prefix_names
                    .borrow()
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| "default".to_string());
                if !runner::valid_prefix_name(&prefix_name) {
                    let message = format!("Invalid prefix name \"{prefix_name}\".");
                    panel.status_label.set_text(&message);
                    self.append_log(&format!("[error] {message}"));
                    return;
                }
                if !self.state.effective_mocked() {
                    if let Err(error) = runner::ensure_prefix(&self.state.paths, &prefix_name) {
                        panel.status_label.set_text(&error);
                        self.append_log(&format!("[error] {error}"));
                        return;
                    }
                }
                prefix_path = runner::effective_wineprefix(&self.state.paths, &prefix_name)
                    .unwrap_or_else(|| self.state.paths.prefixes.join(&prefix_name));
                app_id = 0;
            }
            TricksTool::Protontricks => {
                let text = panel
                    .app_id_entry
                    .as_ref()
                    .map(|entry| entry.text().to_string())
                    .unwrap_or_default();
                app_id = text.trim().parse::<u32>().unwrap_or(0);
                prefix_path = PathBuf::new();
            }
        }
        let commands = match tricks::plan_install_commands(
            &self.state.probe.borrow(),
            tool,
            &prefix_path,
            app_id,
            &selected,
            &custom,
        ) {
            Ok(commands) => commands,
            Err(error) => {
                panel.status_label.set_text(&error);
                self.append_log(&format!("[error] {error}"));
                return;
            }
        };
        self.pending_commands.borrow_mut().clear();
        for command in commands {
            self.pending_commands.borrow_mut().push_back(command);
        }
        self.clear_log();
        panel.status_label.set_text("Starting installation…");
        panel.install_button.set_sensitive(false);
        panel.cancel_button.set_sensitive(true);
        self.install_running.set(true);
        self.start_next_command();
    }

    fn start_next_command(&self) {
        let command = self.pending_commands.borrow_mut().pop_front();
        let Some(command) = command else {
            self.finish_tricks("Installation complete.");
            return;
        };
        let weak = self.self_weak.borrow().clone();
        let line_sink = {
            let weak = weak.clone();
            move |line: String| {
                if let Some(window) = weak.upgrade() {
                    window.append_log(&line);
                }
            }
        };
        let done_sink = {
            let weak = weak.clone();
            move |outcome: ProcessOutcome| {
                if let Some(window) = weak.upgrade() {
                    window.on_trick_command_done(outcome);
                }
            }
        };
        match tricks::start_streaming(
            &command,
            self.state.effective_mocked(),
            line_sink,
            done_sink,
        ) {
            Ok(Some(process)) => {
                *self.running_process.borrow_mut() = Some(process);
            }
            Ok(None) => {}
            Err(error) => {
                self.append_log(&format!("[error] {error}"));
                self.on_trick_command_done(ProcessOutcome::Failed(error));
            }
        }
    }

    fn on_trick_command_done(&self, outcome: ProcessOutcome) {
        match outcome {
            ProcessOutcome::Exited { success: true, .. } | ProcessOutcome::Mocked => {
                self.start_next_command();
            }
            ProcessOutcome::Exited {
                success: false,
                status,
            } => {
                let message = format!("Installation failed (status {status}).");
                self.append_log(&format!("[error] {message}"));
                self.finish_tricks(&message);
            }
            ProcessOutcome::Failed(error) => {
                let message = format!("Installation failed: {error}");
                self.append_log(&format!("[error] {message}"));
                self.finish_tricks(&message);
            }
            ProcessOutcome::Cancelled => {
                self.append_log("[cancelled]");
                self.finish_tricks("Cancelled.");
            }
        }
    }

    fn finish_tricks(&self, message: &str) {
        self.install_running.set(false);
        *self.running_process.borrow_mut() = None;
        self.pending_commands.borrow_mut().clear();
        if let TricksPanel::Available(panel) = &self.tricks {
            panel.install_button.set_sensitive(true);
            panel.cancel_button.set_sensitive(false);
            panel.status_label.set_text(message);
        }
    }

    fn cancel_tricks_install(&self) {
        let process = self.running_process.borrow_mut().take();
        self.pending_commands.borrow_mut().clear();
        if let Some(process) = process {
            process.cancel();
            if let TricksPanel::Available(panel) = &self.tricks {
                panel.status_label.set_text("Cancelling…");
                panel.cancel_button.set_sensitive(false);
            }
            self.append_log("[cancel] Cancellation requested.");
        } else if self.install_running.get() {
            self.append_log("[cancel] Cancelled.");
            self.finish_tricks("Cancelled.");
        }
    }

    fn wire_runners(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.runners.default_dropdown.connect_selected_notify(move |dd| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.runners.suppress_default_notify.get() {
                    return;
                }
                let Some(id) = window
                    .runners
                    .default_ids
                    .borrow()
                    .get(dd.selected() as usize)
                    .cloned()
                else {
                    return;
                };
                let mut config = window.state.config.borrow_mut();
                config.default_runner = Some(id.clone());
                match runner::save_config(&window.state.paths.config, &config) {
                    Ok(()) => window
                        .runners
                        .status_label
                        .set_text(&format!("Saved global default runner: {id}")),
                    Err(error) => window.runners.status_label.set_text(&error),
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.runners.refresh_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    if !window.state.effective_mocked() {
                        *window.state.probe.borrow_mut() = win::probe();
                    }
                    window.refresh_runners();
                    window.refresh_profiles();
                    window.runners.status_label.set_text("Refreshed runners.");
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.runners.umu_update_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.start_umu_update();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.runners.umu_import_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.start_umu_import();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.runners.fetch_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.fetch_proton_releases();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.runners.install_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.install_selected_proton();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.runners.cancel_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    if let Some(process) = window.runner_process.borrow().as_ref() {
                        process.cancel();
                    }
                    window.set_runner_busy(false);
                    window.runners.status_label.set_text("Cancelled.");
                }
            });
        }
    }

    fn set_runner_busy(&self, busy: bool) {
        self.runner_busy.set(busy);
        self.runners.fetch_button.set_sensitive(!busy);
        self.runners.source_dropdown.set_sensitive(!busy);
        let has_releases = !self.runners.releases.borrow().is_empty();
        self.runners.release_dropdown.set_sensitive(!busy && has_releases);
        self.runners.install_button.set_sensitive(!busy && has_releases);
        self.runners.cancel_button.set_sensitive(busy);
    }

    fn append_runner_log(&self, line: &str) {
        let mut end = self.runners.log_buffer.end_iter();
        self.runners.log_buffer.insert(&mut end, line);
        self.runners.log_buffer.insert(&mut end, "\n");
        let end = self.runners.log_buffer.end_iter();
        let mark = self.runners.log_buffer.create_mark(None, &end, false);
        self.runners
            .log_view
            .scroll_to_mark(&mark, 0.0, false, 0.0, 1.0);
    }

    fn refresh_runners(self: &Rc<Self>) {
        let probe = self.state.probe.borrow().clone();
        let options = runner::detected_runners(&probe);
        let ids: Vec<String> = options.iter().map(|opt| opt.id.clone()).collect();
        let labels: Vec<&str> = options.iter().map(|opt| opt.label.as_str()).collect();
        let chosen = runner::default_runner_id_for(&probe, &self.state.config.borrow());

        self.runners.suppress_default_notify.set(true);
        if options.is_empty() {
            let model = StringList::new(&["No Wine or Proton runner detected"]);
            self.runners.default_dropdown.set_model(Some(&model));
            self.runners.default_dropdown.set_sensitive(false);
        } else {
            let model = StringList::new(&labels);
            self.runners.default_dropdown.set_model(Some(&model));
            self.runners.default_dropdown.set_sensitive(true);
            let idx = chosen
                .as_deref()
                .and_then(|c| ids.iter().position(|id| id == c))
                .unwrap_or(0) as u32;
            self.runners.default_dropdown.set_selected(idx);
        }
        *self.runners.default_ids.borrow_mut() = ids;
        self.runners.suppress_default_notify.set(false);
        self.refresh_umu_status();

        clear_container(&self.runners.installed_box);
        if options.is_empty() {
            self.runners.installed_box.append(&caption_label(
                "No runners detected yet. Use \"Install Proton from GitHub\" below.",
            ));
            return;
        }
        let user_root = runners_mgr::install_root(&self.state.home);
        for option in &options {
            let row = GtkBox::new(Orientation::Horizontal, 8);
            let text = Label::new(Some(&option.label));
            text.set_halign(Align::Start);
            text.set_hexpand(true);
            row.append(&text);
            if let runner::RunnerKind::Proton { path, .. } = &option.kind {
                let build = win::ProtonBuild {
                    name: option
                        .id
                        .strip_prefix(runner::RUNNER_PROTON_PREFIX)
                        .unwrap_or(&option.label)
                        .to_string(),
                    path: path.clone(),
                };
                if runners_mgr::is_removable_build(&build, &user_root) {
                    let remove = Button::with_label("Remove");
                    remove.add_css_class(style::DESTRUCTIVE);
                    let weak = Rc::downgrade(self);
                    let root_clone = user_root.clone();
                    remove.connect_clicked(move |_| {
                        let Some(window) = weak.upgrade() else {
                            return;
                        };
                        match runners_mgr::remove_installed_build(&build, &root_clone) {
                            Ok(()) => {
                                if !window.state.effective_mocked() {
                                    *window.state.probe.borrow_mut() = win::probe();
                                }
                                window.refresh_runners();
                                window.refresh_profiles();
                                window
                                    .runners
                                    .status_label
                                    .set_text(&format!("Removed {}.", build.name));
                            }
                            Err(error) => window.runners.status_label.set_text(&error),
                        }
                    });
                    row.append(&remove);
                } else {
                    row.append(&caption_label("system"));
                }
            } else {
                row.append(&caption_label("system"));
            }
            self.runners.installed_box.append(&row);
        }
    }

    fn fetch_proton_releases(self: &Rc<Self>) {
        if self.runner_busy.get() {
            return;
        }
        let idx = self.runners.source_dropdown.selected() as usize;
        let Some(&source) = RunnerSource::ALL.get(idx) else {
            return;
        };
        let command = runners_mgr::fetch_releases_command(source);
        self.runners.log_buffer.set_text("");
        self.set_runner_busy(true);
        self.runners
            .status_label
            .set_text(&format!("Fetching {} releases from GitHub...", source.label()));
        let captured = Rc::new(RefCell::new(String::new()));
        let captured_line = Rc::clone(&captured);
        let on_line = move |line: String| {
            let mut buf = captured_line.borrow_mut();
            buf.push_str(&line);
            buf.push('\n');
        };
        let weak_done = Rc::downgrade(self);
        let on_done = move |outcome: ProcessOutcome| {
            let Some(window) = weak_done.upgrade() else {
                return;
            };
            window.runner_process.borrow_mut().take();
            match outcome {
                ProcessOutcome::Mocked => {
                    window.append_runner_log(&format!(
                        "[mock] {}",
                        runners_mgr::fetch_releases_command(source).display()
                    ));
                    window.runners.status_label.set_text("Mock fetch complete.");
                    window.set_runner_busy(false);
                }
                ProcessOutcome::Exited { success: true, .. } => {
                    let raw = captured.borrow();
                    match runners_mgr::parse_releases_json(&raw) {
                        Ok(list) if !list.is_empty() => {
                            let labels: Vec<String> = list.iter().map(ReleaseAsset::label).collect();
                            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                            let model = StringList::new(&refs);
                            window.runners.release_dropdown.set_model(Some(&model));
                            window.runners.release_dropdown.set_selected(0);
                            let count = list.len();
                            *window.runners.releases.borrow_mut() = list;
                            window.runners.status_label.set_text(&format!(
                                "Found {count} releases from {}.",
                                source.label()
                            ));
                        }
                        Ok(_) => {
                            window.runners.releases.borrow_mut().clear();
                            window
                                .runners
                                .status_label
                                .set_text("No downloadable Proton archives found.");
                        }
                        Err(error) => {
                            window.runners.status_label.set_text(&error);
                            window.append_runner_log(&error);
                        }
                    }
                    window.set_runner_busy(false);
                }
                ProcessOutcome::Exited { status, .. } => {
                    let detail = captured.borrow().trim().to_string();
                    let msg = format!("Failed to fetch releases (exit {status}).");
                    window.runners.status_label.set_text(&msg);
                    window.append_runner_log(&msg);
                    if !detail.is_empty() {
                        let snippet: String = detail.chars().take(600).collect();
                        window.append_runner_log(&snippet);
                    }
                    window.set_runner_busy(false);
                }
                ProcessOutcome::Failed(error) => {
                    window.runners.status_label.set_text(&error);
                    window.append_runner_log(&error);
                    window.set_runner_busy(false);
                }
                ProcessOutcome::Cancelled => {
                    window.runners.status_label.set_text("Cancelled.");
                    window.set_runner_busy(false);
                }
            }
        };
        match tricks::start_streaming(&command, self.state.mocked, on_line, on_done) {
            Ok(Some(process)) => {
                *self.runner_process.borrow_mut() = Some(process);
            }
            Ok(None) => {}
            Err(error) => {
                self.runners.status_label.set_text(&error);
                self.append_runner_log(&error);
                self.set_runner_busy(false);
            }
        }
    }

    fn refresh_umu_status(self: &Rc<Self>) {
        let probe = self.state.probe.borrow();
        let umu_dir = runners_mgr::umu_data_dir(&self.state.home);
        let steamrt4_dir = umu_dir.join("steamrt4");
        let has_rt = runners_mgr::has_valid_steamrt4(&steamrt4_dir);
        let rt_ver = runners_mgr::steamrt4_version(&steamrt4_dir);
        let umu_line = match probe.umu_run.as_ref() {
            Some(path) => format!("umu-run: installed ({})", path.display()),
            None => "umu-run: not installed (install package `umu-launcher`)".to_string(),
        };
        let rt_line = if has_rt {
            match rt_ver {
                Some(ver) => format!("steamrt4: installed ({ver})"),
                None => format!("steamrt4: installed ({})", steamrt4_dir.display()),
            }
        } else {
            format!("steamrt4: not downloaded ({})", steamrt4_dir.display())
        };
        self.runners
            .umu_status_label
            .set_text(&format!("{umu_line}\n{rt_line}"));
        let can_update = probe.umu_run.is_some() && !probe.proton_builds.is_empty();
        self.runners
            .umu_update_button
            .set_sensitive(can_update && !self.runner_busy.get());

        let external = runners_mgr::discover_external_steamrt4(&self.state.home);
        if let Some((source_label, source_path)) = external {
            self.runners
                .umu_import_button
                .set_label(&format!("Import steamrt4 from {source_label}"));
            self.runners.umu_import_button.set_visible(true);
            self.runners
                .umu_import_button
                .set_sensitive(!self.runner_busy.get());
            *self.runners.umu_import_source.borrow_mut() = Some((source_label, source_path));
        } else {
            self.runners.umu_import_button.set_visible(false);
            *self.runners.umu_import_source.borrow_mut() = None;
        }
    }

    fn start_umu_update(self: &Rc<Self>) {
        if self.runner_busy.get() {
            return;
        }
        let (umu_run, proton_dir) = {
            let probe = self.state.probe.borrow();
            let Some(umu) = probe.umu_run.clone() else {
                self.runners
                    .status_label
                    .set_text("Install `umu-launcher` first.");
                return;
            };
            let Some(proton) = probe.proton_builds.first().map(|b| b.path.clone()) else {
                self.runners
                    .status_label
                    .set_text("Install a Proton runner first.");
                return;
            };
            (umu, proton)
        };
        let temp_prefix = self.state.paths.prefixes.join("_umu-runtime");
        let _ = std::fs::create_dir_all(&temp_prefix);
        let command = runners_mgr::umu_update_command(&umu_run, &proton_dir, &temp_prefix);
        self.runners.log_buffer.set_text("");
        self.set_runner_busy(true);
        self.runners
            .status_label
            .set_text("Downloading / updating steamrt4 via umu-run…");
        let weak_line = Rc::downgrade(self);
        let weak_done = Rc::downgrade(self);
        match tricks::start_streaming(
            &command,
            self.state.mocked,
            move |line| {
                if let Some(window) = weak_line.upgrade() {
                    window.append_runner_log(&line);
                }
            },
            move |outcome| {
                let Some(window) = weak_done.upgrade() else {
                    return;
                };
                window.runner_process.borrow_mut().take();
                window.set_runner_busy(false);
                window.refresh_umu_status();
                match outcome {
                    ProcessOutcome::Exited { success: true, .. } | ProcessOutcome::Mocked => {
                        window.runners.status_label.set_text("steamrt4 is up to date.");
                    }
                    ProcessOutcome::Exited { status, .. } => {
                        window
                            .runners
                            .status_label
                            .set_text(&format!("steamrt4 update exited with status {status}."));
                    }
                    ProcessOutcome::Failed(error) => {
                        window.runners.status_label.set_text(&error);
                    }
                    ProcessOutcome::Cancelled => {
                        window.runners.status_label.set_text("steamrt4 update cancelled.");
                    }
                }
            },
        ) {
            Ok(Some(process)) => {
                *self.runner_process.borrow_mut() = Some(process);
            }
            Ok(None) => {
                self.set_runner_busy(false);
                self.refresh_umu_status();
            }
            Err(error) => {
                self.set_runner_busy(false);
                self.runners.status_label.set_text(&error);
            }
        }
    }

    fn start_umu_import(self: &Rc<Self>) {
        if self.runner_busy.get() {
            return;
        }
        let Some((label, source)) = self.runners.umu_import_source.borrow().clone() else {
            return;
        };
        let dest = runners_mgr::umu_data_dir(&self.state.home).join("steamrt4");
        let command = runners_mgr::import_steamrt4_command(&source, &dest);
        self.runners.log_buffer.set_text("");
        self.set_runner_busy(true);
        self.runners
            .status_label
            .set_text(&format!("Importing steamrt4 from {label}…"));
        let weak_line = Rc::downgrade(self);
        let weak_done = Rc::downgrade(self);
        match tricks::start_streaming(
            &command,
            self.state.mocked,
            move |line| {
                if let Some(window) = weak_line.upgrade() {
                    window.append_runner_log(&line);
                }
            },
            move |outcome| {
                let Some(window) = weak_done.upgrade() else {
                    return;
                };
                window.runner_process.borrow_mut().take();
                window.set_runner_busy(false);
                window.refresh_umu_status();
                match outcome {
                    ProcessOutcome::Exited { success: true, .. } | ProcessOutcome::Mocked => {
                        window
                            .runners
                            .status_label
                            .set_text(&format!("Imported steamrt4 from {label}."));
                    }
                    ProcessOutcome::Exited { status, .. } => {
                        window
                            .runners
                            .status_label
                            .set_text(&format!("steamrt4 import failed (status {status})."));
                    }
                    ProcessOutcome::Failed(error) => {
                        window.runners.status_label.set_text(&error);
                    }
                    ProcessOutcome::Cancelled => {
                        window.runners.status_label.set_text("Import cancelled.");
                    }
                }
            },
        ) {
            Ok(Some(process)) => {
                *self.runner_process.borrow_mut() = Some(process);
            }
            Ok(None) => {
                self.set_runner_busy(false);
                self.refresh_umu_status();
            }
            Err(error) => {
                self.set_runner_busy(false);
                self.runners.status_label.set_text(&error);
            }
        }
    }

    fn install_selected_proton(self: &Rc<Self>) {
        if self.runner_busy.get() {
            return;
        }
        let idx = self.runners.release_dropdown.selected() as usize;
        let Some(release) = self.runners.releases.borrow().get(idx).cloned() else {
            return;
        };
        let dest = runners_mgr::install_root(&self.state.home);
        let command = runners_mgr::install_command(&release, &dest);
        self.runners.log_buffer.set_text("");
        self.set_runner_busy(true);
        self.runners
            .status_label
            .set_text(&format!("Installing {}...", release.tag));
        let weak_line = Rc::downgrade(self);
        let weak_done = Rc::downgrade(self);
        let tag = release.tag.clone();
        match tricks::start_streaming(
            &command,
            self.state.mocked,
            move |line| {
                if let Some(window) = weak_line.upgrade() {
                    window.append_runner_log(&line);
                }
            },
            move |outcome| {
                let Some(window) = weak_done.upgrade() else {
                    return;
                };
                window.runner_process.borrow_mut().take();
                match outcome {
                    ProcessOutcome::Exited { success: true, .. } => {
                        if !window.state.effective_mocked() {
                            *window.state.probe.borrow_mut() = win::probe();
                        }
                        window.refresh_runners();
                        window.refresh_profiles();
                        window.runners.status_label.set_text(&format!(
                            "Installed {tag}. Ready to use in Steam & Windows Apps."
                        ));
                    }
                    ProcessOutcome::Mocked => {
                        window
                            .runners
                            .status_label
                            .set_text(&format!("Mock install complete for {tag}."));
                    }
                    ProcessOutcome::Exited { status, .. } => {
                        window
                            .runners
                            .status_label
                            .set_text(&format!("Install failed (exit {status})."));
                    }
                    ProcessOutcome::Failed(error) => {
                        window.runners.status_label.set_text(&error);
                    }
                    ProcessOutcome::Cancelled => {
                        window.runners.status_label.set_text("Cancelled.");
                    }
                }
                window.set_runner_busy(false);
            },
        ) {
            Ok(Some(process)) => {
                *self.runner_process.borrow_mut() = Some(process);
            }
            Ok(None) => {}
            Err(error) => {
                self.runners.status_label.set_text(&error);
                self.append_runner_log(&error);
                self.set_runner_busy(false);
            }
        }
    }
}

fn wire_sidebar(window: &Rc<WinWindow>, item: &SidebarItem, page: &'static str) {
    let weak = Rc::downgrade(window);
    item.connect_activated(move || {
        if let Some(window) = weak.upgrade() {
            window.stack.set_visible_child_name(page);
        }
    });
}

struct LaunchInner {
    dialog: TupaiDialog,
    state: Rc<AppState>,
    path_entry: Entry,
    original_profile: RefCell<Option<LaunchProfile>>,
    name_entry: Entry,
    runner_dropdown: DropDown,
    runner_ids: Vec<String>,
    prefix_entry: Entry,
    toggles: Vec<(&'static str, CheckButton)>,
    use_umu_check: CheckButton,
    umu_game_id_entry: Entry,
    umu_store_entry: Entry,
    umu_runtime_update_check: CheckButton,
    args_entry: Entry,
    custom_env_entry: Entry,
    icon_path: RefCell<Option<PathBuf>>,
    icon_preview: gtk::Image,
    game_check: CheckButton,
    shortcut_check: CheckButton,
    error_label: Label,
    status_label: Label,
    on_changed: Rc<dyn Fn()>,
    on_status: Rc<dyn Fn(String)>,
    self_hold: RefCell<Option<Rc<LaunchInner>>>,
}

/// Focused launch/confirm/prefix dialog for an `.exe` or `.msi` file.
pub struct LaunchDialog {
    inner: Rc<LaunchInner>,
}

impl LaunchDialog {
    #[allow(clippy::too_many_arguments)]
    fn new(
        parent: Option<&impl IsA<gtk::Window>>,
        state: Rc<AppState>,
        app_path: &Path,
        profile: Option<&LaunchProfile>,
        prefix_override: Option<&str>,
        runner_override: Option<&str>,
        default_is_game: bool,
        on_changed: Rc<dyn Fn()>,
        on_status: Rc<dyn Fn(String)>,
    ) -> Self {
        let app_path = runner::normalize_app_path(app_path);
        let default_is_game = default_is_game || runner::known_game_name(&app_path).is_some();
        let display_name = profile
            .map(|profile| profile.name.clone())
            .unwrap_or_else(|| runner::app_name(&app_path));
        let dialog = TupaiDialog::new(parent, &format!("Launch {display_name}"), 560, 620);
        dialog.window().set_modal(true);
        dialog.set_min_size(460, 420);

        let page = page_box();
        page.set_margin_top(14);
        page.set_margin_bottom(14);
        page.set_margin_start(14);
        page.set_margin_end(14);

        let app_card = TupaiCard::new();
        app_card.add(&card_title("Application"));
        let path_row = GtkBox::new(Orientation::Horizontal, 6);
        let path_entry = Entry::new();
        path_entry.set_hexpand(true);
        path_entry.set_text(app_path.to_string_lossy().as_ref());
        path_entry.set_placeholder_text(Some("/path/to/application.exe"));
        path_entry.set_tooltip_text(Some(app_path.to_string_lossy().as_ref()));
        path_entry.update_property(&[gtk::accessible::Property::Label("Executable path")]);
        let browse_app_button = Button::with_label("Browse…");
        browse_app_button.add_css_class(style::SECONDARY);
        path_row.append(&path_entry);
        path_row.append(&browse_app_button);
        app_card.add(&form_row("Executable", &path_row));
        let launch_note = caption_label("");
        launch_note.set_wrap(true);
        app_card.add(&launch_note);
        let update_note = {
            let shim = runner::silver_palace_shim(&state.paths);
            let has_umu = state.probe.borrow().umu_run.is_some();
            move |entry: &Entry| {
                let raw = entry.text();
                let path = Path::new(raw.trim());
                let note = match runner::known_game_name(path) {
                    Some("Silver Palace") if !shim.is_file() => format!(
                        "Silver Palace handoff missing. Install sp-handoff.exe at {}.", shim.display()
                    ),
                    Some(_) if !has_umu => "umu-run is missing. Install umu-launcher for the tested Proton setup.".into(),
                    Some("Silver Palace") => "Silver Palace handoff ready. The game drive is mapped automatically at launch.".into(),
                    Some("Genshin Impact") => "Direct launch with Proton and umu-run. Leave Game ID empty for umu-genshin.".into(),
                    _ => String::new(),
                };
                launch_note.set_visible(!note.is_empty());
                launch_note.set_text(&note);
            }
        };
        update_note(&path_entry);
        path_entry.connect_changed(update_note);
        let name_entry = Entry::new();
        name_entry.set_text(&display_name);
        name_entry.update_property(&[gtk::accessible::Property::Label("Application name")]);
        app_card.add(&form_row("Application name", &name_entry));
        page.append(app_card.widget());

        let runners = runner::detected_runners(&state.probe.borrow());
        let runner_ids: Vec<String> = runners.iter().map(|runner| runner.id.clone()).collect();
        let runner_labels: Vec<&str> = runners.iter().map(|runner| runner.label.as_str()).collect();
        let runner_dropdown = if runners.is_empty() {
            DropDown::from_strings(&["No Wine or Proton runner detected"])
        } else {
            DropDown::from_strings(&runner_labels)
        };
        runner_dropdown.set_hexpand(true);
        runner_dropdown.update_property(&[gtk::accessible::Property::Label("Runner")]);
        let desired_runner = runner_override
            .map(str::to_string)
            .or_else(|| profile.map(|profile| profile.runner.clone()))
            .or_else(|| runner::suggested_runner(&app_path, &state.probe.borrow(), &state.config.borrow()));
        let mut initial_error: Option<String> = None;
        if runners.is_empty() {
            initial_error = Some(
                "No Wine or Proton runner detected. Install `wine` or add a Proton build to launch applications."
                    .to_string(),
            );
        } else if let Some(desired) = desired_runner.as_deref() {
            if let Some(position) = runner_ids.iter().position(|id| id == desired) {
                runner_dropdown.set_selected(position as u32);
            } else {
                initial_error = Some(format!(
                    "Runner \"{desired}\" is not installed; choose an available runner."
                ));
            }
        }
        let runner_card = TupaiCard::new();
        runner_card.add(&card_title("Runner"));
        runner_card.add(&form_row("Runner", &runner_dropdown));
        page.append(runner_card.widget());

        let prefix_card = TupaiCard::new();
        prefix_card.add(&card_title("Isolated Prefix"));
        let desired_prefix = prefix_override
            .map(str::to_string)
            .or_else(|| profile.map(|profile| profile.prefix.clone()))
            .unwrap_or_else(|| runner::suggested_prefix(&app_path));
        let prefix_entry = Entry::new();
        prefix_entry.set_text(&desired_prefix);
        prefix_entry.set_placeholder_text(Some("Prefix name (e.g. games)"));
        prefix_entry.update_property(&[gtk::accessible::Property::Label("Prefix name")]);
        prefix_card.add(&form_row("Prefix name", &prefix_entry));
        let prefix_names = runner::known_prefixes(&state.paths, &state.config.borrow());
        if !prefix_names.is_empty() {
            let refs: Vec<&str> = prefix_names.iter().map(String::as_str).collect();
            let dropdown = DropDown::from_strings(&refs);
            dropdown.set_hexpand(true);
            if let Some(position) = prefix_names.iter().position(|name| name == &desired_prefix) {
                dropdown.set_selected(position as u32);
            }
            let entry_clone = prefix_entry.clone();
            let names_clone = prefix_names.clone();
            dropdown.connect_selected_notify(move |dropdown| {
                if let Some(name) = names_clone.get(dropdown.selected() as usize) {
                    entry_clone.set_text(name);
                }
            });
            prefix_card.add(&form_row("Existing prefixes", &dropdown));
        }
        page.append(prefix_card.widget());

        let toggles_card = TupaiCard::new();
        toggles_card.add(&card_title("Environment Toggles"));
        let mut toggles = Vec::new();
        for spec in TOGGLE_SPECS {
            let check = CheckButton::with_label(spec.label);
            check.set_halign(Align::Start);
            let active = profile.is_some_and(|profile| profile.toggles.get(spec.key));
            check.set_active(active);
            check.update_property(&[gtk::accessible::Property::Label(spec.label)]);
            toggles_card.add(&check);
            toggles.push((spec.key, check));
        }
        page.append(toggles_card.widget());

        let umu_card = TupaiCard::new();
        umu_card.add(&card_title("UMU Runtime (Proton)"));
        let use_umu_check = CheckButton::with_label("Use umu-run (Steam Linux Runtime 4)");
        use_umu_check.set_halign(Align::Start);
        use_umu_check.set_active(profile.map_or(true, |p| p.use_umu));
        umu_card.add(&use_umu_check);

        let umu_game_id_entry = Entry::new();
        let auto_id = runner::infer_umu_game_id(&app_path);
        umu_game_id_entry.set_placeholder_text(Some(&format!("Auto ({auto_id})")));
        if let Some(profile) = profile {
            umu_game_id_entry.set_text(&profile.umu_game_id);
        }
        umu_card.add(&form_row("UMU Game ID", &umu_game_id_entry));

        let umu_store_entry = Entry::new();
        umu_store_entry.set_placeholder_text(Some("Optional (e.g. none, egs, gog, battlenet)"));
        if let Some(profile) = profile {
            umu_store_entry.set_text(&profile.store);
        }
        umu_card.add(&form_row("Store", &umu_store_entry));

        let umu_runtime_update_check =
            CheckButton::with_label("Check for steamrt4 runtime updates on launch");
        umu_runtime_update_check.set_halign(Align::Start);
        umu_runtime_update_check.set_active(profile.is_some_and(|p| p.umu_runtime_update));
        umu_card.add(&umu_runtime_update_check);
        let umu_note = caption_label(
            "Leave Game ID empty to auto-detect known titles (e.g. Genshin Impact → umu-genshin). Turn off update checks for instant startup.",
        );
        umu_note.set_wrap(true);
        umu_card.add(&umu_note);
        page.append(umu_card.widget());

        let options_card = TupaiCard::new();
        options_card.add(&card_title("Launch Options"));
        let args_entry = Entry::new();
        args_entry.set_placeholder_text(Some("Optional arguments (space separated)"));
        args_entry.update_property(&[gtk::accessible::Property::Label("Arguments")]);
        if let Some(profile) = profile {
            args_entry.set_text(&runner::format_arguments(&profile.args));
        }
        options_card.add(&form_row("Arguments", &args_entry));

        let custom_env_entry = Entry::new();
        custom_env_entry.set_placeholder_text(Some("WINEDLLOVERRIDES=dinput8=n,b; PROTON_LOG=1"));
        custom_env_entry.update_property(&[gtk::accessible::Property::Label("Custom environment")]);
        if let Some(profile) = profile {
            custom_env_entry.set_text(&runner::format_env_vars(&profile.custom_env));
        }
        options_card.add(&form_row("Custom env", &custom_env_entry));

        let initial_icon = profile.and_then(|profile| profile.icon_path.clone());
        let icon_row = GtkBox::new(Orientation::Horizontal, 8);
        let icon_preview = match initial_icon.as_deref().filter(|p| p.is_file()) {
            Some(path) => image_from_path(path, 28),
            None => {
                let img = gtk::Image::from_icon_name("applications-games-symbolic");
                img.set_pixel_size(24);
                img
            }
        };
        let extract_icon_button = Button::with_label("Extract from .exe");
        extract_icon_button.add_css_class(style::SECONDARY);
        let choose_icon_button = Button::with_label("Choose Icon…");
        choose_icon_button.add_css_class(style::SECONDARY);
        let clear_icon_button = Button::with_label("Clear");
        clear_icon_button.add_css_class(style::SECONDARY);
        icon_row.append(&icon_preview);
        icon_row.append(&extract_icon_button);
        icon_row.append(&choose_icon_button);
        icon_row.append(&clear_icon_button);
        options_card.add(&form_row("Icon", &icon_row));

        let game_check = CheckButton::with_label("Mark as Game (Categories=Game;)");
        game_check.set_halign(Align::Start);
        game_check.set_active(profile.map_or(default_is_game, |p| p.is_game));
        options_card.add(&game_check);

        let shortcut_check = CheckButton::with_label("Add to DELIMA launcher");
        shortcut_check.set_halign(Align::Start);
        let existing =
            profile.is_some_and(|p| runner::desktop_shortcut_path(&state.home, p).is_file());
        shortcut_check.set_active(existing || (default_is_game && profile.is_none()));
        if existing {
            shortcut_check.set_label(Some("Update existing launcher shortcut"));
            shortcut_check.set_sensitive(false);
            shortcut_check
                .set_tooltip_text(Some("Use Remove Shortcut in the apps list to remove it."));
        }
        options_card.add(&shortcut_check);
        page.append(options_card.widget());

        let error_label = Label::new(None);
        error_label.add_css_class("tupai-inline-warning");
        error_label.set_halign(Align::Start);
        error_label.set_xalign(0.0);
        error_label.set_wrap(true);
        let status_label = caption_label("");
        status_label.set_wrap(true);
        page.append(&error_label);
        page.append(&status_label);

        dialog.content().append(&dialog_scrolled(&page));

        let cancel_button = Button::with_label("Cancel");
        cancel_button.add_css_class(style::SECONDARY);
        let save_button = Button::with_label("Save Profile");
        save_button.add_css_class(style::SECONDARY);
        let launch_button = Button::with_label("Launch");
        launch_button.add_css_class(style::PRIMARY);
        dialog.add_action(&cancel_button);
        dialog.add_action(&save_button);
        dialog.add_action(&launch_button);

        let inner = Rc::new(LaunchInner {
            dialog,
            state,
            path_entry,
            original_profile: RefCell::new(profile.cloned()),
            name_entry,
            runner_dropdown,
            runner_ids,
            prefix_entry,
            toggles,
            use_umu_check,
            umu_game_id_entry,
            umu_store_entry,
            umu_runtime_update_check,
            args_entry,
            custom_env_entry,
            icon_path: RefCell::new(initial_icon),
            icon_preview,
            game_check,
            shortcut_check,
            error_label,
            status_label,
            on_changed,
            on_status,
            self_hold: RefCell::new(None),
        });
        if let Some(error) = initial_error {
            inner.error_label.set_text(&error);
        }
        inner.wire_target_controls(&browse_app_button);
        inner.wire_icon_buttons(&extract_icon_button, &choose_icon_button, &clear_icon_button);
        inner.wire(&cancel_button, &save_button, &launch_button);
        Self { inner }
    }

    /// Shows the dialog; it holds itself alive until closed.
    pub fn present(&self) {
        *self.inner.self_hold.borrow_mut() = Some(Rc::clone(&self.inner));
        self.inner.dialog.present();
    }

    /// Closes the dialog.
    pub fn close(&self) {
        self.inner.dialog.close();
    }
}

impl LaunchInner {
    fn current_app_path(&self) -> Result<PathBuf, String> {
        let raw = self.path_entry.text();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Enter or browse to a Windows executable (.exe or .msi).".to_string());
        }
        Ok(runner::normalize_app_path(Path::new(trimmed)))
    }

    fn wire_target_controls(self: &Rc<Self>, browse_button: &Button) {
        {
            let weak = Rc::downgrade(self);
            self.path_entry.connect_changed(move |entry| {
                if let Some(inner) = weak.upgrade() {
                    let raw = entry.text();
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        entry.set_tooltip_text(None);
                        inner
                            .umu_game_id_entry
                            .set_placeholder_text(Some("Auto (umu-default)"));
                    } else {
                        entry.set_tooltip_text(Some(trimmed));
                        let auto_id = runner::infer_umu_game_id(Path::new(trimmed));
                        inner
                            .umu_game_id_entry
                            .set_placeholder_text(Some(&format!("Auto ({auto_id})")));
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            browse_button.connect_clicked(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let parent = inner.dialog.window().clone();
                let picker = TupaiFilePicker::new(Some(&parent), TupaiFilePickerMode::OpenFiles);
                picker.set_title("Choose Target Executable");
                picker.set_accept_label("Use Executable");
                picker.set_filters(&[
                    TupaiFileFilter {
                        label: "Windows Applications (*.exe, *.msi)".to_string(),
                        patterns: vec![
                            "*.exe".to_string(),
                            "*.EXE".to_string(),
                            "*.msi".to_string(),
                            "*.MSI".to_string(),
                        ],
                    },
                    TupaiFileFilter {
                        label: "All Files".to_string(),
                        patterns: vec!["*".to_string()],
                    },
                ]);
                picker.set_current_filter(Some(0));
                let weak_inner = weak.clone();
                picker.connect_accept(move |paths| {
                    if let (Some(path), Some(inner)) = (paths.first(), weak_inner.upgrade()) {
                        let normalized = runner::normalize_app_path(path);
                        inner
                            .path_entry
                            .set_text(normalized.to_string_lossy().as_ref());
                        inner.error_label.set_text("");
                    }
                });
                picker.present();
            });
        }
    }

    fn wire_icon_buttons(
        self: &Rc<Self>,
        extract_button: &Button,
        choose_button: &Button,
        clear_button: &Button,
    ) {
        {
            let weak = Rc::downgrade(self);
            extract_button.connect_clicked(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let app_path = match inner.current_app_path() {
                    Ok(path) => path,
                    Err(error) => {
                        inner.error_label.set_text(&error);
                        return;
                    }
                };
                let slug = runner::slugify(inner.name_entry.text().trim());
                let icons_dir = runner::icons_dir(&inner.state.paths);
                match crate::icon::extract_exe_icon(&app_path, &icons_dir, &slug) {
                    Some(path) => {
                        load_image_from_path(&inner.icon_preview, &path, 28);
                        *inner.icon_path.borrow_mut() = Some(path.clone());
                        inner
                            .status_label
                            .set_text(&format!("Extracted icon: {}", path.display()));
                        inner.error_label.set_text("");
                    }
                    None => {
                        inner.error_label.set_text(
                            "No icon found in executable. You can choose an icon file manually.",
                        );
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            choose_button.connect_clicked(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let parent = inner.dialog.window().clone();
                let picker = TupaiFilePicker::new(Some(&parent), TupaiFilePickerMode::OpenFiles);
                picker.set_title("Choose Icon");
                picker.set_accept_label("Use Icon");
                picker.set_filters(&[
                    TupaiFileFilter {
                        label: "Images (*.png, *.ico, *.svg)".to_string(),
                        patterns: vec!["*.png".into(), "*.ico".into(), "*.svg".into()],
                    },
                    TupaiFileFilter {
                        label: "All Files".to_string(),
                        patterns: vec!["*".into()],
                    },
                ]);
                picker.set_current_filter(Some(0));
                let weak_inner = weak.clone();
                picker.connect_accept(move |paths| {
                    if let (Some(path), Some(inner)) = (paths.first(), weak_inner.upgrade()) {
                        load_image_from_path(&inner.icon_preview, path, 28);
                        *inner.icon_path.borrow_mut() = Some(path.clone());
                        inner
                            .status_label
                            .set_text(&format!("Selected icon: {}", path.display()));
                        inner.error_label.set_text("");
                    }
                });
                picker.present();
            });
        }
        {
            let weak = Rc::downgrade(self);
            clear_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    *inner.icon_path.borrow_mut() = None;
                    inner
                        .icon_preview
                        .set_icon_name(Some("applications-games-symbolic"));
                    inner.status_label.set_text("Icon cleared.");
                }
            });
        }
    }

    fn wire(
        self: &Rc<Self>,
        cancel_button: &Button,
        save_button: &Button,
        launch_button: &Button,
    ) {
        {
            let weak = Rc::downgrade(self);
            self.dialog.window().connect_close_request(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.self_hold.borrow_mut().take();
                }
                Propagation::Proceed
            });
        }
        {
            let dialog = self.dialog.clone();
            cancel_button.connect_clicked(move |_| dialog.close());
        }
        {
            let weak = Rc::downgrade(self);
            save_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_save_clicked();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            launch_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_launch_clicked();
                }
            });
        }
    }

    fn profile_from_form(&self) -> Result<LaunchProfile, String> {
        let app_path = self.current_app_path()?;
        let prefix = self.prefix_entry.text().trim().to_string();
        if !runner::valid_prefix_name(&prefix) {
            return Err(format!(
                "Invalid prefix name \"{prefix}\". Use a name without path separators."
            ));
        }
        let index = self.runner_dropdown.selected() as usize;
        let runner_id = self.runner_ids.get(index).cloned().ok_or_else(|| {
            "No Wine or Proton runner is available. Install `wine` or add a Proton build."
                .to_string()
        })?;
        let args = runner::parse_arguments(&self.args_entry.text())?;
        let custom_env = runner::parse_env_vars(&self.custom_env_entry.text())?;
        let name = self.name_entry.text().trim().to_string();
        let name = if name.is_empty() {
            runner::app_name(&app_path)
        } else {
            name
        };
        let mut toggles = LaunchToggles::default();
        for (key, check) in &self.toggles {
            toggles.set(key, check.is_active());
        }
        Ok(LaunchProfile {
            app_path,
            name,
            runner: runner_id,
            prefix,
            toggles,
            args,
            custom_env,
            icon_path: self.icon_path.borrow().clone(),
            is_game: self.game_check.is_active(),
            use_umu: self.use_umu_check.is_active(),
            umu_game_id: self.umu_game_id_entry.text().trim().to_string(),
            umu_runtime_update: self.umu_runtime_update_check.is_active(),
            store: self.umu_store_entry.text().trim().to_string(),
        })
    }

    fn save_form(&self) -> Result<LaunchProfile, String> {
        let profile = runner::save_profile(
            &self.state.home,
            &self.state.paths,
            &mut self.state.config.borrow_mut(),
            self.original_profile.borrow().as_ref(),
            self.profile_from_form()?,
            self.shortcut_check.is_active(),
        )?;
        *self.icon_path.borrow_mut() = profile.icon_path.clone();
        if runner::desktop_shortcut_path(&self.state.home, &profile).is_file() {
            self.shortcut_check.set_active(true);
            self.shortcut_check
                .set_label(Some("Update existing launcher shortcut"));
            self.shortcut_check.set_sensitive(false);
        }
        if let Some(path) = &profile.icon_path {
            load_image_from_path(&self.icon_preview, path, 28);
        }
        self.dialog
            .window()
            .set_title(Some(&format!("Launch {}", profile.name)));
        *self.original_profile.borrow_mut() = Some(profile.clone());
        (self.on_changed)();
        Ok(profile)
    }

    fn on_save_clicked(&self) {
        match self.save_form() {
            Ok(profile) => {
                self.error_label.set_text("");
                let message = if runner::desktop_shortcut_path(&self.state.home, &profile).is_file()
                {
                    format!(
                        "Saved {}. Open it directly from the DELIMA launcher.",
                        profile.name
                    )
                } else {
                    format!("Saved profile for {}.", profile.name)
                };
                self.status_label.set_text(&message);
            }
            Err(error) => {
                self.status_label.set_text("");
                self.error_label.set_text(&error);
            }
        }
    }

    fn on_launch_clicked(&self) {
        match self.save_form() {
            Ok(profile) => {
                if !self.state.effective_mocked() {
                    if let Err(error) =
                        runner::ensure_prefix(&self.state.paths, &profile.prefix)
                    {
                        self.error_label.set_text(&error);
                        return;
                    }
                }
                let on_status = Rc::clone(&self.on_status);
                let name = profile.name.clone();
                let log = runner::launch_log_path(&self.state.paths, &profile);
                match runner::launch_profile_monitored(
                    &profile,
                    &self.state.probe.borrow(),
                    &self.state.paths,
                    Some(&self.state.home),
                    self.state.mocked,
                    move |status, log_path| {
                        let msg = if status == 0 {
                            format!("{name} exited (code 0). Log: {}", log_path.display())
                        } else {
                            format!("{name} exited with code {status}. Log: {}", log_path.display())
                        };
                        (on_status)(msg);
                    },
                ) {
                    Ok(outcome) => {
                        let message = match outcome {
                            LaunchOutcome::Launched { command } => {
                                format!(
                                    "Launched {}: {command}  (log: {})",
                                    profile.name,
                                    log.display()
                                )
                            }
                            LaunchOutcome::Mocked { command } => {
                                format!("Mock launch {}: {command}", profile.name)
                            }
                        };
                        (self.on_status)(message);
                        self.dialog.close();
                    }
                    Err(error) => {
                        self.status_label.set_text("");
                        self.error_label.set_text(&error);
                    }
                }
            }
            Err(error) => {
                self.status_label.set_text("");
                self.error_label.set_text(&error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use gtk::gio;
    use tupai::ThemeManager;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        appearance: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let root = std::env::temp_dir().join(format!(
                "delima-win-ui-{name}-{}-{unique}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("fixture root");
            let appearance = root.join("appearance.conf");
            Self { root, appearance }
        }

        fn paths(&self) -> WinPaths {
            let root = self.root.join("home/.local/share/delima-win");
            WinPaths {
                prefixes: root.join("prefixes"),
                config: root.join("config.conf"),
                root,
            }
        }

        fn home(&self) -> PathBuf {
            self.root.join("home")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn probe(winetricks: bool) -> WinProbe {
        WinProbe {
            wine: Some(PathBuf::from("/definitely/not/installed/wine")),
            wine64: None,
            winetricks: winetricks.then(|| PathBuf::from("/definitely/not/installed/winetricks")),
            protontricks: None,
            umu_run: None,
            proton_builds: Vec::new(),
        }
    }

    fn build_window(
        fixture: &Fixture,
        probe: WinProbe,
        request: Option<LaunchRequest>,
    ) -> (Rc<WinWindow>, Rc<AppState>) {
        let _theme = ThemeManager::install_with_path(fixture.appearance.clone());
        let count = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaWinTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);
        let window = WinWindow::new_with(
            &application,
            fixture.paths(),
            fixture.home(),
            probe,
            true,
            request,
        );
        let state = Rc::clone(&window.state);
        (window, state)
    }

    fn log_text(window: &WinWindow) -> String {
        let TricksPanel::Available(panel) = &window.tricks else {
            return String::new();
        };
        let buffer = &panel.log_buffer;
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    }

    #[gtk::test]
    fn window_renders_tupai_chrome_and_pages() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("chrome");
        let (window, _) = build_window(&fixture, probe(true), None);
        assert_eq!(window.window().window().title().as_deref(), Some(APP_NAME));
        assert_eq!(
            window.stack.visible_child_name().as_deref(),
            Some("apps")
        );
        assert!(!window.status_label.text().is_empty());
        assert!(window.profiles_box.first_child().is_some());
        assert!(window.prefixes_box.first_child().is_some());
    }

    #[gtk::test]
    fn components_with_winetricks_renders_catalog_and_mocks_install() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("components");
        let paths = fixture.paths();
        std::fs::create_dir_all(paths.prefixes.join("games")).expect("prefix fixture");
        let (window, _) = build_window(&fixture, probe(true), None);
        let TricksPanel::Available(panel) = &window.tricks else {
            panic!("expected available winetricks panel");
        };
        assert_eq!(panel.tool, TricksTool::Winetricks);
        assert_eq!(panel.checks.len(), tricks::components().len());
        let labels: Vec<String> = panel
            .checks
            .iter()
            .filter_map(|(_, check)| check.label().map(|label| label.to_string()))
            .collect();
        assert!(labels.iter().any(|label| label.contains("DXVK")));
        assert!(labels.iter().any(|label| label.contains("VKD3D-Proton")));
        assert!(labels.iter().any(|label| label.contains("Wine-Mono")));
        assert!(panel.install_button.is_sensitive());
        assert!(!panel.cancel_button.is_sensitive());
        assert!(log_text(&window).is_empty());
        assert_eq!(
            panel.prefix_names.borrow().as_slice(),
            ["games".to_string()]
        );

        // Select DXVK and a custom verb, then trigger a mocked install.
        let dxvk = panel
            .checks
            .iter()
            .find(|(verb, _)| *verb == WinetricksVerb::Dxvk)
            .map(|(_, check)| check.clone())
            .expect("DXVK checkbox");
        dxvk.set_active(true);
        panel.custom_entry.set_text("win10");
        panel.install_button.emit_clicked();

        let log = log_text(&window);
        assert!(log.contains("[mock]"), "log should mention mock mode:\n{log}");
        assert!(
            log.contains("WINEPREFIX=") && log.contains("winetricks -q dxvk"),
            "log should contain the mocked DXVK command:\n{log}"
        );
        assert!(
            log.contains("winetricks -q win10"),
            "log should contain the custom verb command:\n{log}"
        );
        // Mock completion is synchronous: controls return to idle state.
        assert!(panel.install_button.is_sensitive());
        assert!(!panel.cancel_button.is_sensitive());
        assert_eq!(panel.status_label.text(), "Installation complete.");
    }

    #[gtk::test]
    fn components_without_winetricks_shows_install_info_card() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("no-tricks");
        let (window, _) = build_window(&fixture, probe(false), None);
        let TricksPanel::Unavailable { info_label } = &window.tricks else {
            panic!("expected informational card when winetricks is absent");
        };
        let text = info_label.text();
        assert!(text.contains("winetricks"), "card should name winetricks:\n{text}");
        assert!(text.contains("package manager"), "card should be distro-neutral:\n{text}");
        assert!(
            text.contains("Direct .exe and .msi launching still works"),
            "card should reassure that direct launching works:\n{text}"
        );
    }

    #[gtk::test]
    fn components_with_protontricks_renders_app_id_mode() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("protontricks");
        let mut probe = probe(false);
        probe.protontricks = Some(PathBuf::from("/definitely/not/installed/protontricks"));
        let (window, _) = build_window(&fixture, probe, None);
        let TricksPanel::Available(panel) = &window.tricks else {
            panic!("expected protontricks panel");
        };
        assert_eq!(panel.tool, TricksTool::Protontricks);
        assert!(panel.prefix_dropdown.is_none());
        let app_id = panel.app_id_entry.as_ref().expect("app id entry");
        assert_eq!(panel.checks.len(), tricks::components().len());
        app_id.set_text("620");
        let mono = panel
            .checks
            .iter()
            .find(|(verb, _)| *verb == WinetricksVerb::Mono)
            .map(|(_, check)| check.clone())
            .expect("Mono checkbox");
        mono.set_active(true);
        panel.install_button.emit_clicked();
        let log = log_text(&window);
        assert!(
            log.contains("[mock] protontricks -q 620 mono"),
            "expected mocked protontricks command:\n{log}"
        );
    }

    #[gtk::test]
    fn direct_game_clients_get_proton_and_launcher_defaults_only_on_creation() {
        let fixture = Fixture::new("game-defaults");
        let mut available = probe(true);
        available.umu_run = Some("/usr/bin/umu-run".into());
        for name in ["other-proton", "dwproton-11"] {
            available.proton_builds.push(win::ProtonBuild {
                name: name.into(),
                path: fixture.root.join(name),
            });
        }
        let (window, state) = build_window(&fixture, available, None);
        for (client, title) in [
            ("GenshinImpact.exe", "Genshin Impact"),
            ("SilverPalaceClient.exe", "Silver Palace"),
        ] {
            let app = fixture.root.join(client);
            std::fs::write(&app, b"MZ").unwrap();
            let dialog = window.open_launch_dialog(&app, None, None);
            let form = &dialog.inner;
            let profile = form.save_form().unwrap();
            assert_eq!(profile.name, title);
            assert_eq!(profile.runner, "proton:dwproton-11");
            assert!(profile.use_umu && profile.is_game);
            assert!(profile.umu_game_id.is_empty());
            assert!(runner::desktop_shortcut_path(&state.home, &profile).is_file());
            form.runner_dropdown.set_selected(0);
            form.save_form().unwrap();
            dialog.close();
            let edit = window.open_launch_dialog(&app, None, None);
            assert_eq!(edit.inner.runner_dropdown.selected(), 0);
            assert!(edit.inner.shortcut_check.is_active());
            edit.close();
        }
    }

    #[gtk::test]
    fn launch_dialog_saves_profile_and_mocked_launch_never_spawns() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("launch");
        let app = fixture.root.join("game.exe");
        std::fs::write(&app, b"MZ").expect("fixture app");
        let (window, state) = build_window(&fixture, probe(true), None);
        let dialog = window.open_launch_dialog(&app, None, None);
        assert!(dialog.inner.dialog.window().title().as_deref().unwrap_or_default().contains("Launch game"));
        assert_eq!(dialog.inner.prefix_entry.text().as_str(), "game");
        assert_eq!(dialog.inner.runner_dropdown.selected(), 0);

        dialog.inner.prefix_entry.set_text("play");
        dialog.inner.args_entry.set_text("--fullscreen");
        dialog.inner.launch_button_clicked_for_test();
        assert!(
            window.status_label.text().starts_with("Mock launch game:"),
            "unexpected status: {}",
            window.status_label.text()
        );
        let saved = runner::load_config(&state.paths.config);
        let profile = saved.profile(&app).expect("profile persisted");
        assert_eq!(profile.prefix, "play");
        assert_eq!(profile.runner, "wine");
        assert_eq!(profile.args, vec!["--fullscreen".to_string()]);
        // Mocked launch must not spawn the fake Wine binary.
        assert!(!state.paths.prefixes.join("play").exists());
    }

    #[gtk::test]
    fn launch_dialog_updates_target_path_without_duplicate_profile() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("retarget");
        let old_app = fixture.root.join("old/game.exe");
        let new_app = fixture.root.join("new/game.exe");
        let other_app = fixture.root.join("other/app.exe");
        std::fs::create_dir_all(old_app.parent().unwrap()).expect("old dir");
        std::fs::create_dir_all(new_app.parent().unwrap()).expect("new dir");
        std::fs::create_dir_all(other_app.parent().unwrap()).expect("other dir");
        std::fs::write(&old_app, b"MZ").expect("old app");
        std::fs::write(&new_app, b"MZ").expect("new app");
        std::fs::write(&other_app, b"MZ").expect("other app");

        let paths = fixture.paths();
        let mut config = WinConfig::default();
        let mut profile = LaunchProfile::new(&old_app, "wine", "game");
        profile.name = "My Game".to_string();
        config.upsert(profile.clone());
        config.upsert(LaunchProfile::new(&other_app, "wine", "other"));
        runner::save_config(&paths.config, &config).expect("save config");
        let shortcut = runner::write_desktop_shortcut(&fixture.home(), &profile).expect("shortcut");

        let (window, state) = build_window(&fixture, probe(true), None);
        let dialog = window.open_launch_dialog(&old_app, None, None);
        assert_eq!(dialog.inner.path_entry.text().as_str(), old_app.to_string_lossy().as_ref());

        // Reject retargeting onto another existing profile's executable.
        dialog
            .inner
            .path_entry
            .set_text(other_app.to_string_lossy().as_ref());
        dialog.inner.save_button_clicked_for_test();
        assert!(dialog.inner.error_label.text().contains("Another profile"));
        assert!(state.config.borrow().profile(&old_app).is_some());

        // Move target path to new_app and verify old entry is removed and shortcut updated.
        dialog
            .inner
            .path_entry
            .set_text(new_app.to_string_lossy().as_ref());
        dialog.inner.save_button_clicked_for_test();
        assert_eq!(dialog.inner.error_label.text().as_str(), "");
        let saved = runner::load_config(&state.paths.config);
        assert!(saved.profile(&old_app).is_none());
        let updated = saved.profile(&new_app).expect("retargeted profile");
        assert_eq!(updated.name, "My Game");
        assert_eq!(updated.prefix, "game");
        let desktop = std::fs::read_to_string(&shortcut).expect("read shortcut");
        assert!(
            desktop.contains(&new_app.to_string_lossy().to_string()),
            "shortcut should point to new path:\n{desktop}"
        );
    }

    #[gtk::test]
    fn prefix_creation_updates_list_and_components_picker() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("prefix-ui");
        let (window, state) = build_window(&fixture, probe(true), None);
        window.prefix_entry.set_text("work");
        window.create_prefix_button.emit_clicked();
        assert!(state.paths.prefixes.join("work").is_dir());
        let TricksPanel::Available(panel) = &window.tricks else {
            panic!("expected available panel");
        };
        assert!(
            panel
                .prefix_names
                .borrow()
                .iter()
                .any(|name| name == "work")
        );
        assert!(window.status_label.text().contains("Prefix ready"));
    }

    #[gtk::test]
    fn direct_request_with_saved_profile_launches_without_dialog() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("direct");
        let app = fixture.root.join("saved.exe");
        std::fs::write(&app, b"MZ").expect("fixture app");
        let paths = fixture.paths();
        let mut config = WinConfig::default();
        let mut profile = LaunchProfile::new(&app, "wine", "saved");
        profile.name = "Saved".to_string();
        config.upsert(profile);
        runner::save_config(&paths.config, &config).expect("save config");
        let (window, _) = build_window(
            &fixture,
            probe(true),
            Some(LaunchRequest {
                path: app,
                prefix: None,
                runner: None,
            }),
        );
        assert!(
            window.status_label.text().starts_with("Mock launch Saved:"),
            "unexpected status: {}",
            window.status_label.text()
        );
    }
}

#[cfg(test)]
impl LaunchInner {
    fn save_button_clicked_for_test(&self) {
        let mut child = self.dialog.actions().first_child();
        while let Some(widget) = child {
            if let Ok(button) = widget.clone().downcast::<Button>() {
                if button.label().as_deref() == Some("Save Profile") {
                    button.emit_clicked();
                    return;
                }
            }
            child = widget.next_sibling();
        }
        panic!("Save Profile button not found");
    }

    fn launch_button_clicked_for_test(&self) {
        let mut child = self.dialog.actions().first_child();
        while let Some(widget) = child {
            if let Ok(button) = widget.clone().downcast::<Button>() {
                if button.label().as_deref() == Some("Launch") {
                    button.emit_clicked();
                    return;
                }
            }
            child = widget.next_sibling();
        }
        panic!("Launch button not found");
    }
}
