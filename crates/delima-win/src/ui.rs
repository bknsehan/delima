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
use crate::tricks::{self, ProcessOutcome, StreamProcess, TricksTool};
use crate::{APP_NAME, LaunchRequest};

struct AppState {
    paths: WinPaths,
    home: PathBuf,
    probe: WinProbe,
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

pub struct WinWindow {
    window: TupaiWindow,
    state: Rc<AppState>,
    stack: Stack,
    profiles_box: GtkBox,
    prefixes_box: GtkBox,
    prefix_entry: Entry,
    create_prefix_button: Button,
    status_label: Label,
    tricks: TricksPanel,
    pending_commands: RefCell<VecDeque<delima_system::Command>>,
    running_process: RefCell<Option<StreamProcess>>,
    install_running: Cell<bool>,
    self_weak: RefCell<Weak<Self>>,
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

fn build_components_page(state: &Rc<AppState>) -> (GtkBox, TricksPanel) {
    let page = page_box();
    page.append(&page_title("Components"));

    let winetricks_missing = state.probe.winetricks.is_none();
    let mut info_label = None;
    if winetricks_missing {
        let card = TupaiCard::new();
        let title = card_title("winetricks is not installed");
        let body = Label::new(Some(
            "Component installation is unlocked by installing the Arch package `winetricks` \
             (for example: `sudo pacman -S winetricks`). Once installed, reopen Windows Apps to \
             install curated components such as DXVK, VKD3D-Proton, Wine-Mono, VC++ 2022 Redist \
             and Core Fonts into a chosen prefix.\n\n\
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

    let Some(tool) = tricks::available_tool(&state.probe) else {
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
            probe,
            mocked,
            config: RefCell::new(config),
        });
        let window = TupaiWindow::new(application, APP_NAME);

        let sidebar = TupaiSidebar::new();
        sidebar.add_brand(APP_NAME, "Wine, Proton & Prefixes");
        sidebar.add_heading("Manage");
        let apps_item = sidebar.add_item("applications-system-symbolic", "Applications");
        let prefixes_item = sidebar.add_item("folder-symbolic", "Prefixes");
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
        let open_button = Button::with_label("Open .exe / .msi");
        open_button.add_css_class(style::PRIMARY);
        open_button.set_tooltip_text(Some("Choose a Windows .exe or .msi to launch"));
        apps_header.append(&apps_heading);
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
        stack.add_named(&prefixes_page, Some("prefixes"));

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
            status_label,
            tricks,
            pending_commands: RefCell::new(VecDeque::new()),
            running_process: RefCell::new(None),
            install_running: Cell::new(false),
            self_weak: RefCell::new(Weak::new()),
        });
        *window_rc.self_weak.borrow_mut() = Rc::downgrade(&window_rc);

        wire_sidebar(&window_rc, &apps_item, "apps");
        wire_sidebar(&window_rc, &prefixes_item, "prefixes");
        wire_sidebar(&window_rc, &components_item, "components");

        {
            let weak = Rc::downgrade(&window_rc);
            open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_file_picker();
                }
            });
        }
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
                && runner::resolve_runner(&self.state.probe, &profile.runner).is_some()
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

    fn launch_saved(&self, profile: &LaunchProfile) {
        if !self.state.effective_mocked() {
            if let Err(error) = runner::ensure_prefix(&self.state.paths, &profile.prefix) {
                self.set_status(error);
                return;
            }
        }
        match runner::launch_profile(
            profile,
            &self.state.probe,
            &self.state.paths,
            Some(&self.state.home),
            self.state.mocked,
        ) {
            Ok(LaunchOutcome::Launched { command }) => {
                self.set_status(format!("Launched {}: {command}", profile.name));
            }
            Ok(LaunchOutcome::Mocked { command }) => {
                self.set_status(format!("Mock launch {}: {command}", profile.name));
            }
            Err(error) => self.set_status(error),
        }
    }

    fn open_file_picker(self: &Rc<Self>) {
        let parent = self.window.window().clone();
        let picker = TupaiFilePicker::new(Some(&parent), TupaiFilePickerMode::OpenFiles);
        picker.set_title("Open Windows Application");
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
                    window.open_launch_dialog(path, None, None);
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
        let profile = self.state.config.borrow().profile(path).cloned();
        let on_changed: Rc<dyn Fn()> = {
            let weak = Rc::downgrade(self);
            Rc::new(move || {
                if let Some(window) = weak.upgrade() {
                    window.refresh_profiles();
                    window.refresh_prefixes();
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
            let title = Label::new(Some(&profile.name));
            title.add_css_class("tupai-card-title");
            title.set_halign(Align::Start);
            let path_label = Label::new(Some(profile.app_path.to_string_lossy().as_ref()));
            path_label.add_css_class("tupai-caption");
            path_label.set_halign(Align::Start);
            path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            path_label.set_tooltip_text(Some(profile.app_path.to_string_lossy().as_ref()));

            let runner_label = runner::resolve_runner(&self.state.probe, &profile.runner)
                .map(|runner| runner.label)
                .unwrap_or_else(|| format!("{} (not installed)", profile.runner));
            let mut meta = format!(
                "Runner: {runner_label}  •  Prefix: {}  •  File: {}",
                profile.prefix,
                if runner::is_msi_path(&profile.app_path) {
                    "MSI installer"
                } else {
                    "EXE application"
                }
            );
            let enabled = profile.toggles.enabled_keys();
            if !enabled.is_empty() {
                meta.push_str(&format!("  •  Toggles: {}", enabled.join(", ")));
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
            let shortcut_button = Button::with_label("Create Desktop/Launcher Shortcut");
            shortcut_button.add_css_class(style::SECONDARY);
            shortcut_button.set_tooltip_text(Some("Create Desktop/Launcher Shortcut"));
            let remove_button = Button::with_label("Remove");
            remove_button.add_css_class(style::DESTRUCTIVE);
            row.append(&launch_button);
            row.append(&edit_button);
            row.append(&shortcut_button);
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
                        match runner::write_desktop_shortcut(&window.state.home, &profile) {
                            Ok(path) => window.set_status(format!(
                                "Shortcut created: {}",
                                path.display()
                            )),
                            Err(error) => window.set_status(error),
                        }
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                let path = profile.app_path.clone();
                let name = profile.name.clone();
                remove_button.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        let removed = {
                            let mut config = window.state.config.borrow_mut();
                            let removed = config.remove(&path);
                            if removed {
                                if let Err(error) =
                                    runner::save_config(&window.state.paths.config, &config)
                                {
                                    window.set_status(error);
                                    return;
                                }
                            }
                            removed
                        };
                        if removed {
                            window.refresh_profiles();
                            window.set_status(format!("Removed profile for {name}."));
                        }
                    }
                });
            }

            card.add(&title);
            card.add(&path_label);
            card.add(&meta_label);
            card.add(&row);
            self.profiles_box.append(card.widget());
        }
    }

    fn refresh_prefixes(&self) {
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
        for name in names {
            let card = TupaiCard::new();
            let title = Label::new(Some(&name));
            title.add_css_class("tupai-card-title");
            title.set_halign(Align::Start);
            let path = win::prefix_dir(&self.state.paths, &name)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            let path_label = caption_label(&path);
            path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            path_label.set_tooltip_text(Some(&path));
            card.add(&title);
            card.add(&path_label);
            self.prefixes_box.append(card.widget());
        }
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

    fn create_prefix_from_entry(&self) {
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
                prefix_path = win::prefix_dir(&self.state.paths, &prefix_name)
                    .unwrap_or_else(|| self.state.paths.prefixes.join(&prefix_name));
                if !self.state.effective_mocked() {
                    if let Err(error) = runner::ensure_prefix(&self.state.paths, &prefix_name) {
                        panel.status_label.set_text(&error);
                        self.append_log(&format!("[error] {error}"));
                        return;
                    }
                }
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
            &self.state.probe,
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
    app_path: PathBuf,
    name_entry: Entry,
    runner_dropdown: DropDown,
    runner_ids: Vec<String>,
    prefix_entry: Entry,
    toggles: Vec<(&'static str, CheckButton)>,
    args_entry: Entry,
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
        on_changed: Rc<dyn Fn()>,
        on_status: Rc<dyn Fn(String)>,
    ) -> Self {
        let app_path = runner::normalize_app_path(app_path);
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
        let path_label = Label::new(Some(app_path.to_string_lossy().as_ref()));
        path_label.add_css_class("tupai-caption");
        path_label.set_halign(Align::Start);
        path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        path_label.set_tooltip_text(Some(app_path.to_string_lossy().as_ref()));
        app_card.add(&path_label);
        let name_entry = Entry::new();
        name_entry.set_text(&display_name);
        name_entry.update_property(&[gtk::accessible::Property::Label("Application name")]);
        app_card.add(&form_row("Application name", &name_entry));
        page.append(app_card.widget());

        let runners = runner::detected_runners(&state.probe);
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
            .or_else(|| runner::default_runner_id(&state.probe));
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

        let options_card = TupaiCard::new();
        options_card.add(&card_title("Launch Options"));
        let args_entry = Entry::new();
        args_entry.set_placeholder_text(Some("Optional arguments (space separated)"));
        args_entry.update_property(&[gtk::accessible::Property::Label("Arguments")]);
        if let Some(profile) = profile {
            args_entry.set_text(&runner::format_arguments(&profile.args));
        }
        options_card.add(&form_row("Arguments", &args_entry));
        let shortcut_check = CheckButton::with_label("Create Desktop/Launcher Shortcut");
        shortcut_check.set_halign(Align::Start);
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
            app_path,
            name_entry,
            runner_dropdown,
            runner_ids,
            prefix_entry,
            toggles,
            args_entry,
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
        let name = self.name_entry.text().trim().to_string();
        let name = if name.is_empty() {
            runner::app_name(&self.app_path)
        } else {
            name
        };
        let mut toggles = LaunchToggles::default();
        for (key, check) in &self.toggles {
            toggles.set(key, check.is_active());
        }
        Ok(LaunchProfile {
            app_path: self.app_path.clone(),
            name,
            runner: runner_id,
            prefix,
            toggles,
            args,
        })
    }

    fn save_form(&self) -> Result<LaunchProfile, String> {
        let profile = self.profile_from_form()?;
        {
            let mut config = self.state.config.borrow_mut();
            config.upsert(profile.clone());
            runner::save_config(&self.state.paths.config, &config)?;
        }
        if self.shortcut_check.is_active() {
            runner::write_desktop_shortcut(&self.state.home, &profile)?;
        }
        (self.on_changed)();
        Ok(profile)
    }

    fn on_save_clicked(&self) {
        match self.save_form() {
            Ok(profile) => {
                self.error_label.set_text("");
                self.status_label
                    .set_text(&format!("Saved profile for {}.", profile.name));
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
                match runner::launch_profile(
                    &profile,
                    &self.state.probe,
                    &self.state.paths,
                    Some(&self.state.home),
                    self.state.mocked,
                ) {
                    Ok(outcome) => {
                        let message = match outcome {
                            LaunchOutcome::Launched { command } => {
                                format!("Launched {}: {command}", profile.name)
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
        assert!(text.contains("Arch"), "card should mention the Arch package:\n{text}");
        assert!(text.contains("pacman -S winetricks"));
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
