//! Waydroid page: only reachable when Waydroid is actually installed.
//!
//! Live status, session controls, Android app listing, launch behavior and the
//! global multi-profile keymapper all go through [`delima_system::waydroid`].
//! Commands run off the GTK main thread; mocked runs render fixture data and
//! disable every control that would start or stop a session.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use delima_settings::WaydroidStatus as ProbeStatus;
use delima_settings::default_apps::write_atomic;
use delima_system::Command as SystemCommand;
use delima_system::waydroid::{
    self, ImageVariant, KeymapOverlayMode, KeymapProfile, KeymapperConfig, RunState,
    WaydroidApp, WaydroidConfig,
};
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, DropDown, Entry, Orientation, StringList};
use tupai::{TupaiDialog, TupaiSwitch, dialog_scrolled, style};

use crate::ui::{card, heading, key_value, label, padded, row};

/// Builds the Waydroid page for a detected installation.
pub(crate) fn build(probe: &ProbeStatus) -> GtkBox {
    build_page(probe, delima_system::mock())
}

fn build_page(probe: &ProbeStatus, mocked: bool) -> GtkBox {
    let live = !mocked && probe.installed;
    let initialized = if mocked {
        false
    } else {
        waydroid::initialized()
    };

    let page = padded();
    heading(
        &page,
        "Android containers, integrated into the DELIMA workspace model.",
    );

    let state = card(
        "Status",
        Some("Probed from PATH and the standard system binary directories."),
    );
    let (installation_row, _) = status_row(
        "Installation",
        if probe.installed {
            "Detected"
        } else {
            "Not installed"
        },
    );
    state.add(&installation_row);
    let binary_text = probe
        .binary
        .as_ref()
        .map_or_else(|| "—".to_string(), |path| path.display().to_string());
    let (binary_row, _) = status_row("Binary", &binary_text);
    state.add(&binary_row);
    let initial_run = if probe.running { "Running" } else { "Stopped" };
    let (session_row, session_label) = status_row("Session", initial_run);
    let (container_row, container_label) = status_row("Container", initial_run);
    let (image_row, image_label) = status_row("Image", "—");
    let (session_user_row, session_user_label) = status_row("Session user", "—");
    let (wayland_row, wayland_label) = status_row("Wayland display", "—");
    state.add(&session_row);
    state.add(&container_row);
    state.add(&image_row);
    state.add(&session_user_row);
    state.add(&wayland_row);
    page.append(state.widget());

    let session_card = card(
        "Session Controls",
        Some("Start or stop the Android container session and open the full Android interface."),
    );
    let actions = row(8);
    let start_button = Button::with_label("Start Session");
    start_button.add_css_class(style::PRIMARY);
    let stop_button = Button::with_label("Stop Session");
    stop_button.add_css_class(style::SECONDARY);
    let full_ui_button = Button::with_label("Open Full Android UI");
    full_ui_button.add_css_class(style::SECONDARY);
    actions.append(&start_button);
    actions.append(&stop_button);
    actions.append(&full_ui_button);
    session_card.add(&actions);
    let status_note = label(
        if mocked {
            "Mocked run: Waydroid session commands are disabled."
        } else if !probe.installed {
            "Waydroid is not installed."
        } else {
            "Reading Waydroid status…"
        },
        Some("tupai-caption"),
    );
    session_card.add(&status_note);
    page.append(session_card.widget());

    let mut init_buttons: Vec<(ImageVariant, Button)> = Vec::new();
    if !initialized {
        let init_card = card(
            "Initialization",
            Some(
                "The Waydroid container has not been initialized yet. Choose one of the official \
                 OTA image options before starting the session.",
            ),
        );
        init_card.add(&label("Official OTA options:", Some("tupai-caption")));
        for variant in ImageVariant::ALL {
            let variant_row = row(8);
            let text = label(
                &format!("{} — {}", variant.as_str(), variant.description()),
                Some("tupai-value"),
            );
            text.set_hexpand(true);
            variant_row.append(&text);
            let button = Button::with_label(&format!("Initialize {}", variant.as_str()));
            button.add_css_class(style::SECONDARY);
            if mocked || !probe.installed {
                button.set_sensitive(false);
                if mocked {
                    button.set_tooltip_text(Some(
                        "Disabled in mocked runs so no container image is downloaded.",
                    ));
                }
            }
            variant_row.append(&button);
            init_card.add(&variant_row);
            init_buttons.push((variant, button));
        }
        page.append(init_card.widget());
    }

    let launch = card(
        "Launch / Launcher Integration",
        Some("Where Android apps appear and how they are listed in the desktop launcher."),
    );
    let workspace_path = waydroid::waydroid_config_path();
    let launch_config = load_waydroid_config(workspace_path.as_deref());
    let workspace_enabled = workspace_toggle_enabled(launch_config);
    let workspace_switch = TupaiSwitch::with_active(workspace_enabled);
    launch.add(&switch_row(
        "Launch in dedicated empty fullscreen workspace",
        &workspace_switch,
    ));
    let workspace_hint = label(workspace_hint_text(workspace_enabled), Some("tupai-caption"));
    launch.add(&workspace_hint);
    let hide_android_enabled = hide_android_apps_enabled(launch_config);
    let hide_android_switch = TupaiSwitch::with_active(hide_android_enabled);
    launch.add(&switch_row(
        "Hide Android apps from Launcher",
        &hide_android_switch,
    ));
    let hide_android_hint = label(
        hide_android_apps_hint_text(hide_android_enabled),
        Some("tupai-caption"),
    );
    launch.add(&hide_android_hint);
    let workspace_status = label("", Some("tupai-caption"));
    launch.add(&workspace_status);
    page.append(launch.widget());

    let apps_card = card(
        "Installed Android Apps",
        Some("Applications reported by `waydroid app list`; launch requires a running session."),
    );
    let apps_box = GtkBox::new(Orientation::Vertical, 8);
    let apps_note = label(
        if mocked {
            "Mocked run: sample Android apps; launch is disabled."
        } else if !probe.installed {
            "Waydroid is not installed."
        } else {
            "Waiting for the Waydroid session status…"
        },
        Some("tupai-caption"),
    );
    apps_card.add(&apps_box);
    apps_card.add(&apps_note);
    page.append(apps_card.widget());

    let keymapper = card(
        "Waydroid Keymapper",
        Some(
            "Global multi-profile keymapper: map keyboard and pointer input onto Android \
             touch events in every Android app.",
        ),
    );
    keymapper.add(&key_value("Engine", "Built into DELIMA"));
    keymapper.add(&label(
        "Shortcuts while Waydroid is focused: F1 toggles the active keymapper profile, F2 \
         opens the visual editor for dragging controls or right-clicking bindings.",
        Some("tupai-caption"),
    ));
    let keymapper_path = waydroid::keymapper_config_path();
    let keymapper_path_text = keymapper_path
        .as_ref()
        .map_or_else(|| "—".to_string(), |path| path.display().to_string());
    keymapper.add(&key_value("Configuration", &keymapper_path_text));
    let (keymapper_initial, keymapper_load_note) = match keymapper_path.as_deref() {
        Some(path) => match load_keymapper_from(path) {
            Ok(config) => (config, String::new()),
            Err(error) => (
                KeymapperConfig::default(),
                format!("Could not read keymapper configuration: {error}"),
            ),
        },
        None => (
            KeymapperConfig::default(),
            "Could not resolve $XDG_CONFIG_HOME/delima/waydroid-keymapper.conf.".to_string(),
        ),
    };
    let keymapper_names = keymapper_profile_names(&keymapper_initial);
    let keymapper_labels = keymapper_profile_labels(&keymapper_names);
    let keymapper_refs: Vec<&str> = keymapper_labels.iter().map(String::as_str).collect();
    let keymapper_profile = DropDown::new(
        Some(StringList::new(&keymapper_refs)),
        gtk::Expression::NONE,
    );
    keymapper_profile.set_hexpand(true);
    keymapper_profile.set_sensitive(!keymapper_names.is_empty());
    keymapper_profile.set_selected(keymapper_active_index(&keymapper_initial));
    keymapper.add(&label("Active global profile", Some("tupai-caption")));
    keymapper.add(&keymapper_profile);
    let keymapper_overlay = DropDown::new(
        Some(StringList::new(&OVERLAY_MODE_LABELS)),
        gtk::Expression::NONE,
    );
    keymapper_overlay.set_selected(overlay_mode_index(keymapper_initial.overlay_mode));
    keymapper.add(&label("Overlay Mode", Some("tupai-caption")));
    keymapper.add(&keymapper_overlay);
    let keymapper_mouse = TupaiSwitch::with_active(keymapper_initial.mouse_to_touch);
    keymapper.add(&switch_row("Mouse -> Touch", &keymapper_mouse));
    let keymapper_pen = TupaiSwitch::with_active(keymapper_initial.pen_to_touch);
    keymapper.add(&switch_row("Pen -> Touch", &keymapper_pen));
    let configure = Button::with_label("Open Keymapper Configuration");
    configure.add_css_class(style::SECONDARY);
    configure.set_halign(Align::Start);
    keymapper.add(&configure);
    let keymapper_note = label(&keymapper_load_note, Some("tupai-caption"));
    keymapper.add(&keymapper_note);
    page.append(keymapper.widget());

    let page_state = WaydroidPage {
        inner: Rc::new(Inner {
            mocked,
            live,
            installed: probe.installed,
            status: StatusView {
                session: session_label,
                container: container_label,
                image: image_label,
                session_user: session_user_label,
                wayland: wayland_label,
            },
            status_note,
            start_button: start_button.clone(),
            stop_button: stop_button.clone(),
            full_ui_button: full_ui_button.clone(),
            apps_box,
            apps_note,
            keymapper_note,
            keymapper_path,
            workspace_path,
            workspace_hint,
            hide_android_hint,
            workspace_status,
            keymapper_profile: keymapper_profile.clone(),
            keymapper_overlay: keymapper_overlay.clone(),
            keymapper_mouse: keymapper_mouse.clone(),
            keymapper_pen: keymapper_pen.clone(),
            keymapper_profiles: RefCell::new(keymapper_names),
            keymapper_syncing: Cell::new(false),
        }),
    };
    page_state.refresh_keymapper_quick(&keymapper_initial);

    if !live {
        for button in [&start_button, &stop_button, &full_ui_button] {
            button.set_sensitive(false);
            if mocked {
                button.set_tooltip_text(Some(
                    "Disabled in mocked runs so no Waydroid command is started.",
                ));
            }
        }
    }

    {
        let page_state = page_state.clone();
        workspace_switch.connect_toggled(move |enabled| page_state.set_workspace_enabled(enabled));
    }
    {
        let page_state = page_state.clone();
        hide_android_switch
            .connect_toggled(move |enabled| page_state.set_hide_android_apps_enabled(enabled));
    }
    {
        let page_state = page_state.clone();
        start_button.connect_clicked(move |_| page_state.start_session());
    }
    {
        let page_state = page_state.clone();
        stop_button.connect_clicked(move |_| page_state.stop_session());
    }
    {
        let page_state = page_state.clone();
        full_ui_button.connect_clicked(move |_| page_state.open_full_ui());
    }
    for (variant, button) in init_buttons {
        let page_state = page_state.clone();
        button.connect_clicked(move |_| page_state.initialize(variant));
    }
    {
        let page_state = page_state.clone();
        keymapper_profile.connect_selected_notify(move |dropdown| {
            page_state.on_keymapper_profile_selected(dropdown.selected());
        });
    }
    {
        let page_state = page_state.clone();
        keymapper_overlay.connect_selected_notify(move |dropdown| {
            page_state.on_keymapper_overlay_selected(dropdown.selected());
        });
    }
    {
        let page_state = page_state.clone();
        keymapper_mouse.connect_toggled(move |enabled| page_state.set_mouse_to_touch(enabled));
    }
    {
        let page_state = page_state.clone();
        keymapper_pen.connect_toggled(move |enabled| page_state.set_pen_to_touch(enabled));
    }
    {
        let page_state = page_state.clone();
        configure.connect_clicked(move |button| {
            open_keymapper_dialog(button, &page_state);
        });
    }

    if live {
        page_state.refresh_status();
    } else if mocked {
        let samples = waydroid::parse_app_list(
            "Waydroid:\nName\ncom.android.settings\tSettings\ncom.example.game\tExample Game\n",
        );
        page_state.render_apps(
            &samples,
            false,
            "Mocked run: sample Android apps; launch is disabled.",
        );
    } else {
        page_state.render_apps(
            &[],
            false,
            "Waydroid is not installed, so no Android apps can be listed.",
        );
    }
    page
}

/// Status values updated by live `waydroid status` output.
#[derive(Clone)]
struct StatusView {
    session: gtk::Label,
    container: gtk::Label,
    image: gtk::Label,
    session_user: gtk::Label,
    wayland: gtk::Label,
}

#[derive(Clone)]
struct WaydroidPage {
    inner: Rc<Inner>,
}

struct Inner {
    mocked: bool,
    live: bool,
    installed: bool,
    status: StatusView,
    status_note: gtk::Label,
    start_button: Button,
    stop_button: Button,
    full_ui_button: Button,
    apps_box: GtkBox,
    apps_note: gtk::Label,
    keymapper_note: gtk::Label,
    keymapper_path: Option<PathBuf>,
    keymapper_profile: DropDown,
    keymapper_overlay: DropDown,
    keymapper_mouse: TupaiSwitch,
    keymapper_pen: TupaiSwitch,
    keymapper_profiles: RefCell<Vec<String>>,
    keymapper_syncing: Cell<bool>,
    workspace_path: Option<PathBuf>,
    workspace_hint: gtk::Label,
    hide_android_hint: gtk::Label,
    workspace_status: gtk::Label,
}

impl WaydroidPage {
    fn set_workspace_enabled(&self, enabled: bool) {
        self.inner
            .workspace_hint
            .set_label(workspace_hint_text(enabled));
        let Some(path) = self.inner.workspace_path.as_deref() else {
            self.inner.workspace_status.set_label(
                "Could not resolve $XDG_CONFIG_HOME/delima/waydroid.conf.",
            );
            return;
        };
        match save_workspace_toggle(path, enabled) {
            Ok(_) => self
                .inner
                .workspace_status
                .set_label(&format!("Saved to {}.", path.display())),
            Err(error) => self
                .inner
                .workspace_status
                .set_label(&format!("Could not save launch behavior: {error}")),
        }
    }

    fn set_hide_android_apps_enabled(&self, enabled: bool) {
        self.inner
            .hide_android_hint
            .set_label(hide_android_apps_hint_text(enabled));
        let Some(path) = self.inner.workspace_path.as_deref() else {
            self.inner.workspace_status.set_label(
                "Could not resolve $XDG_CONFIG_HOME/delima/waydroid.conf.",
            );
            return;
        };
        match save_hide_android_apps_toggle(path, enabled) {
            Ok(_) => self
                .inner
                .workspace_status
                .set_label(&format!("Saved to {}.", path.display())),
            Err(error) => self
                .inner
                .workspace_status
                .set_label(&format!("Could not save launcher visibility: {error}")),
        }
    }

    fn refresh_keymapper_quick(&self, config: &KeymapperConfig) {
        let inner = &self.inner;
        inner.keymapper_syncing.set(true);
        let names = keymapper_profile_names(config);
        let labels = keymapper_profile_labels(&names);
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        inner
            .keymapper_profile
            .set_model(Some(&StringList::new(&refs)));
        if names.is_empty() {
            inner.keymapper_profile.set_selected(0);
            inner.keymapper_profile.set_sensitive(false);
        } else {
            inner.keymapper_profile.set_sensitive(true);
            inner
                .keymapper_profile
                .set_selected(keymapper_active_index(config));
        }
        *inner.keymapper_profiles.borrow_mut() = names;
        inner
            .keymapper_overlay
            .set_selected(overlay_mode_index(config.overlay_mode));
        inner.keymapper_mouse.set_active(config.mouse_to_touch);
        inner.keymapper_pen.set_active(config.pen_to_touch);
        inner.keymapper_syncing.set(false);
    }

    fn reload_keymapper_quick(&self) {
        if let Some(path) = self.inner.keymapper_path.as_deref()
            && let Ok(config) = load_keymapper_from(path)
        {
            self.refresh_keymapper_quick(&config);
        }
    }

    fn commit_keymapper(
        &self,
        update: impl FnOnce(&mut KeymapperConfig) -> Result<(), String>,
        success: String,
    ) {
        let Some(path) = self.inner.keymapper_path.as_deref() else {
            self.inner.keymapper_note.set_label(
                "Could not resolve $XDG_CONFIG_HOME/delima/waydroid-keymapper.conf.",
            );
            return;
        };
        match update_keymapper_at_path(path, update) {
            Ok(config) => {
                self.inner.keymapper_note.set_label(&success);
                self.refresh_keymapper_quick(&config);
            }
            Err(error) => {
                self.inner
                    .keymapper_note
                    .set_label(&format!("Could not save keymapper settings: {error}"));
                self.reload_keymapper_quick();
            }
        }
    }

    fn on_keymapper_profile_selected(&self, selected: u32) {
        if self.inner.keymapper_syncing.get() {
            return;
        }
        let index = usize::try_from(selected).ok();
        let name = index.and_then(|index| {
            self.inner
                .keymapper_profiles
                .borrow()
                .get(index)
                .cloned()
        });
        let Some(name) = name else {
            return;
        };
        let success = format!("Active keymapper profile set to {name}.");
        self.commit_keymapper(
            move |config| config.set_active_profile(Some(&name)),
            success,
        );
    }

    fn on_keymapper_overlay_selected(&self, selected: u32) {
        if self.inner.keymapper_syncing.get() {
            return;
        }
        let Some(mode) = overlay_mode_for_index(selected) else {
            return;
        };
        let success = format!("Keymapper overlay mode set to {}.", overlay_mode_label(mode));
        self.commit_keymapper(
            move |config| {
                config.overlay_mode = mode;
                Ok(())
            },
            success,
        );
    }

    fn set_mouse_to_touch(&self, enabled: bool) {
        if self.inner.keymapper_syncing.get() {
            return;
        }
        let success = format!(
            "Mouse -> Touch {}.",
            if enabled { "enabled" } else { "disabled" }
        );
        self.commit_keymapper(
            move |config| {
                config.mouse_to_touch = enabled;
                Ok(())
            },
            success,
        );
    }

    fn set_pen_to_touch(&self, enabled: bool) {
        if self.inner.keymapper_syncing.get() {
            return;
        }
        let success = format!(
            "Pen -> Touch {}.",
            if enabled { "enabled" } else { "disabled" }
        );
        self.commit_keymapper(
            move |config| {
                config.pen_to_touch = enabled;
                Ok(())
            },
            success,
        );
    }

    fn refresh_status(&self) {
        if !self.inner.live {
            return;
        }
        self.inner.status_note.set_label("Reading Waydroid status…");
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            let Some(command) = status_command_with(page.inner.mocked, page.inner.installed)
            else {
                page.inner
                    .status_note
                    .set_label("Waydroid status is unavailable on this machine.");
                return;
            };
            match run_capture(command).await {
                Ok(text) => {
                    let status = waydroid::parse_status(&text);
                    page.apply_runtime_status(&status);
                }
                Err(error) => {
                    page.inner
                        .status_note
                        .set_label(&format!("Could not read Waydroid status: {error}"));
                }
            }
        });
    }

    fn apply_runtime_status(&self, status: &waydroid::WaydroidStatus) {
        let inner = &self.inner;
        inner
            .status
            .session
            .set_label(run_state_label(status.session));
        inner
            .status
            .container
            .set_label(run_state_label(status.container));
        inner.status.image.set_label(
            status
                .image
                .map_or("—", ImageVariant::as_str),
        );
        inner
            .status
            .session_user
            .set_label(status.session_user.as_deref().unwrap_or("—"));
        inner
            .status
            .wayland
            .set_label(status.wayland_display.as_deref().unwrap_or("—"));

        let session_running = status.session == Some(RunState::Running);
        let transitioning = status.session == Some(RunState::Transitioning)
            || status.container == Some(RunState::Transitioning);
        let running = session_running || status.container == Some(RunState::Running);
        let live = inner.live;
        inner
            .start_button
            .set_sensitive(live && !session_running && !transitioning);
        inner
            .stop_button
            .set_sensitive(live && running && !transitioning);
        inner
            .full_ui_button
            .set_sensitive(live && running && !transitioning);
        inner.status_note.set_label(if transitioning {
            "Waydroid is starting or stopping…"
        } else if running {
            "Waydroid session is running."
        } else {
            "Waydroid session is stopped."
        });
        self.refresh_apps(running);
    }

    fn refresh_apps(&self, running: bool) {
        if !self.inner.live {
            return;
        }
        if !running {
            self.render_apps(
                &[],
                false,
                "Start the Waydroid session to list installed Android apps.",
            );
            return;
        }
        self.clear_apps("Loading installed Android apps…");
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            let Some(command) = app_list_command_with(page.inner.mocked, page.inner.installed)
            else {
                page.clear_apps("Android app listing is unavailable.");
                return;
            };
            match run_capture(command).await {
                Ok(text) => {
                    let apps = waydroid::parse_app_list(&text);
                    let note = if apps.is_empty() {
                        "No installed Android apps were reported."
                    } else {
                        "Choose Launch to open an app in its own Waydroid window."
                    };
                    let launch_enabled = page.inner.live;
                    page.render_apps(&apps, launch_enabled, note);
                }
                Err(error) => {
                    page.clear_apps(&format!("Could not list Android apps: {error}"));
                }
            }
        });
    }

    fn clear_apps(&self, note: &str) {
        clear_children(&self.inner.apps_box);
        self.inner.apps_note.set_label(note);
    }

    fn render_apps(&self, apps: &[WaydroidApp], launch_enabled: bool, note: &str) {
        clear_children(&self.inner.apps_box);
        self.inner.apps_note.set_label(note);
        for app in apps {
            let app_row = GtkBox::new(Orientation::Horizontal, 8);
            let info = GtkBox::new(Orientation::Vertical, 2);
            info.set_hexpand(true);
            let display = app.label.as_deref().unwrap_or(&app.package);
            info.append(&label(display, Some("tupai-value")));
            if app.label.is_some() {
                info.append(&label(&app.package, Some("tupai-caption")));
            }
            app_row.append(&info);
            let launch = Button::with_label("Launch");
            launch.add_css_class(style::SECONDARY);
            launch.set_valign(Align::Center);
            launch.set_sensitive(launch_enabled);
            let page = self.clone();
            let package = app.package.clone();
            launch.connect_clicked(move |_| page.launch_app(&package));
            app_row.append(&launch);
            self.inner.apps_box.append(&app_row);
        }
    }

    fn start_session(&self) {
        if !self.inner.live {
            self.inner
                .status_note
                .set_label("Waydroid session controls are disabled on this page.");
            return;
        }
        let Some(command) = waydroid::session_start_command() else {
            self.inner.status_note.set_label(
                "Cannot start Waydroid session: waydroid is unavailable or the run is mocked.",
            );
            return;
        };
        self.inner.status_note.set_label("Starting Waydroid session…");
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            match spawn_background(command).await {
                Ok(()) => {
                    page.inner
                        .status_note
                        .set_label("Waydroid session start requested.");
                    page.schedule_refresh(1500);
                }
                Err(error) => page
                    .inner
                    .status_note
                    .set_label(&format!("Could not start Waydroid session: {error}")),
            }
        });
    }

    fn stop_session(&self) {
        if !self.inner.live {
            self.inner
                .status_note
                .set_label("Waydroid session controls are disabled on this page.");
            return;
        }
        let Some(command) = waydroid::session_stop_command() else {
            self.inner.status_note.set_label(
                "Cannot stop Waydroid session: waydroid is unavailable or the run is mocked.",
            );
            return;
        };
        self.inner.status_note.set_label("Stopping Waydroid session…");
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            match spawn_background(command).await {
                Ok(()) => {
                    page.inner
                        .status_note
                        .set_label("Waydroid session stop requested.");
                    page.schedule_refresh(800);
                }
                Err(error) => page
                    .inner
                    .status_note
                    .set_label(&format!("Could not stop Waydroid session: {error}")),
            }
        });
    }

    fn open_full_ui(&self) {
        if !self.inner.live {
            self.inner
                .status_note
                .set_label("Waydroid session controls are disabled on this page.");
            return;
        }
        let Some(command) = waydroid::show_full_ui_command() else {
            self.inner.status_note.set_label(
                "Cannot open the full Android UI: waydroid is unavailable or the run is mocked.",
            );
            return;
        };
        self.inner
            .status_note
            .set_label("Opening the full Android UI…");
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            match spawn_background(command).await {
                Ok(()) => page
                    .inner
                    .status_note
                    .set_label("Full Android UI requested."),
                Err(error) => page
                    .inner
                    .status_note
                    .set_label(&format!("Could not open the full Android UI: {error}")),
            }
        });
    }

    fn initialize(&self, image: ImageVariant) {
        if !self.inner.live {
            self.inner
                .status_note
                .set_label("Initialization is disabled on this page.");
            return;
        }
        let Some(command) = waydroid::init_command(image) else {
            self.inner.status_note.set_label(
                "Cannot initialize Waydroid: waydroid is unavailable or the run is mocked.",
            );
            return;
        };
        self.inner.status_note.set_label(&format!(
            "Starting Waydroid initialization ({})…",
            image.as_str()
        ));
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            match spawn_background(command).await {
                Ok(()) => {
                    page.inner.status_note.set_label(&format!(
                        "Waydroid initialization ({}) started. This can take several minutes.",
                        image.as_str()
                    ));
                    page.schedule_refresh(2000);
                }
                Err(error) => page
                    .inner
                    .status_note
                    .set_label(&format!("Could not initialize Waydroid: {error}")),
            }
        });
    }

    fn launch_app(&self, package: &str) {
        if !self.inner.live {
            self.inner
                .apps_note
                .set_label("Launching Android apps requires a live Waydroid session.");
            return;
        }
        let Some(command) = waydroid::app_launch_command(package) else {
            self.inner.apps_note.set_label(&format!(
                "Cannot launch {package}: waydroid is unavailable or the run is mocked."
            ));
            return;
        };
        self.inner
            .apps_note
            .set_label(&format!("Launching {package}…"));
        let page = self.clone();
        let package = package.to_string();
        gtk::glib::spawn_future_local(async move {
            match spawn_background(command).await {
                Ok(()) => page
                    .inner
                    .apps_note
                    .set_label(&format!("Launched {package}.")),
                Err(error) => page
                    .inner
                    .apps_note
                    .set_label(&format!("Could not launch {package}: {error}")),
            }
        });
    }

    fn schedule_refresh(&self, delay_ms: u64) {
        let page = self.clone();
        gtk::glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
            page.refresh_status();
        });
    }
}

/// Row with a title on the left and a switch aligned to the right.
fn switch_row(title: &str, switch: &TupaiSwitch) -> GtkBox {
    let line = GtkBox::new(Orientation::Horizontal, 8);
    line.set_halign(Align::Fill);
    let title = label(title, None);
    title.set_wrap(false);
    title.set_hexpand(true);
    line.append(&title);
    line.append(switch.widget());
    line
}

/// Builds one status key/value row and returns the value label for updates.
fn status_row(key: &str, value: &str) -> (GtkBox, gtk::Label) {
    let row_widget = GtkBox::new(Orientation::Horizontal, 10);
    let key_label = label(key, Some("tupai-popover-key"));
    key_label.set_width_chars(22);
    let value_label = label(value, Some("tupai-value"));
    row_widget.append(&key_label);
    row_widget.append(&value_label);
    (row_widget, value_label)
}

fn run_state_label(state: Option<RunState>) -> &'static str {
    match state {
        Some(RunState::Running) => "Running",
        Some(RunState::Stopped) => "Stopped",
        Some(RunState::Transitioning) => "Starting or stopping…",
        None => "Unknown",
    }
}

fn clear_children(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn status_command_with(mocked: bool, installed: bool) -> Option<SystemCommand> {
    (!mocked && installed)
        .then(|| SystemCommand::new(waydroid::WAYDROID_BINARY, ["status"]))
}

fn app_list_command_with(mocked: bool, installed: bool) -> Option<SystemCommand> {
    (!mocked && installed).then(|| {
        SystemCommand::new(waydroid::WAYDROID_BINARY, ["app", "list"])
    })
}

async fn run_capture(command: SystemCommand) -> Result<String, String> {
    let display = command.display();
    let task_label = display.clone();
    match gtk::gio::spawn_blocking(move || -> Result<String, String> {
        let output = std::process::Command::new(command.program)
            .args(&command.args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("could not run {display}: {error}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.trim();
            Err(if message.is_empty() {
                format!("{display} exited with {}", output.status)
            } else {
                message.to_string()
            })
        }
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(format!("{task_label} task did not complete")),
    }
}

async fn spawn_background(command: SystemCommand) -> Result<(), String> {
    let display = command.display();
    let task_label = display.clone();
    match gtk::gio::spawn_blocking(move || -> Result<(), String> {
        std::process::Command::new(command.program)
            .args(&command.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("could not run {display}: {error}"))
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(format!("{task_label} task did not complete")),
    }
}

/// Whether the launch-behavior switch is on for `settings`.
fn workspace_toggle_enabled(settings: WaydroidConfig) -> bool {
    settings.auto_fullscreen_workspace
}

fn workspace_hint_text(enabled: bool) -> &'static str {
    if enabled {
        "The app gets a fresh workspace of its own, so it never covers desktop windows."
    } else {
        "Android apps open as ordinary floating windows on the current workspace."
    }
}

/// Whether the launcher hides individual Android app entries.
fn hide_android_apps_enabled(settings: WaydroidConfig) -> bool {
    settings.hide_android_apps_in_launcher
}

fn hide_android_apps_hint_text(enabled: bool) -> &'static str {
    if enabled {
        "Only the main Waydroid entry stays in the launcher, including newly installed Android \
         apps. Turn this off to show every installed Android app shortcut individually."
    } else {
        "Every installed Android app shortcut is shown individually in the launcher, alongside \
         the main Waydroid entry."
    }
}

fn load_waydroid_config(path: Option<&Path>) -> WaydroidConfig {
    path.and_then(|path| WaydroidConfig::load_from_path(path).ok())
        .unwrap_or_default()
}

fn update_waydroid_config(
    path: &Path,
    update: impl FnOnce(&mut WaydroidConfig),
) -> Result<WaydroidConfig, String> {
    let mut config = WaydroidConfig::load_from_path(path)?;
    update(&mut config);
    config.save_to_path(path)?;
    Ok(config)
}

fn save_workspace_toggle(path: &Path, enabled: bool) -> Result<WaydroidConfig, String> {
    update_waydroid_config(path, |config| {
        config.auto_fullscreen_workspace = enabled;
    })
}

fn save_hide_android_apps_toggle(
    path: &Path,
    enabled: bool,
) -> Result<WaydroidConfig, String> {
    update_waydroid_config(path, |config| {
        config.hide_android_apps_in_launcher = enabled;
    })
}

/// Overlay selector labels, in [`KeymapOverlayMode`] order.
const OVERLAY_MODE_LABELS: [&str; 3] = ["Buttons", "Key Letters Only", "Hidden"];

/// `$XDG_CONFIG_HOME/delima/waydroid-keymapper.conf` contents, or defaults when
/// the file does not exist yet.
fn load_keymapper_from(path: &Path) -> Result<KeymapperConfig, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => KeymapperConfig::parse(&text)
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(KeymapperConfig::default())
        }
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

fn save_keymapper_to(path: &Path, config: &KeymapperConfig) -> Result<(), String> {
    write_atomic(path, &config.serialize())
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

fn update_keymapper_at_path(
    path: &Path,
    update: impl FnOnce(&mut KeymapperConfig) -> Result<(), String>,
) -> Result<KeymapperConfig, String> {
    let mut config = load_keymapper_from(path)?;
    update(&mut config)?;
    config.validate()?;
    save_keymapper_to(path, &config)?;
    Ok(config)
}

fn keymapper_profile_names(config: &KeymapperConfig) -> Vec<String> {
    config.profiles.keys().cloned().collect()
}

fn keymapper_profile_labels(names: &[String]) -> Vec<String> {
    if names.is_empty() {
        vec!["No saved profiles".to_string()]
    } else {
        names.to_vec()
    }
}

/// Active profile name after applying `active_profile` and compositor fallback
/// (`default`, then the first saved profile).
fn resolved_active_profile_name(config: &KeymapperConfig) -> Option<&str> {
    if let Some(name) = config.active_profile.as_deref()
        && config.profiles.contains_key(name)
    {
        return Some(name);
    }
    if config.profiles.contains_key("default") {
        return Some("default");
    }
    config.profiles.keys().next().map(String::as_str)
}

fn keymapper_active_index(config: &KeymapperConfig) -> u32 {
    let names = keymapper_profile_names(config);
    let index = resolved_active_profile_name(config)
        .and_then(|active| names.iter().position(|name| name == active))
        .unwrap_or(0);
    u32::try_from(index).unwrap_or(0)
}

fn overlay_mode_index(mode: KeymapOverlayMode) -> u32 {
    match mode {
        KeymapOverlayMode::FullButtons => 0,
        KeymapOverlayMode::LabelsOnly => 1,
        KeymapOverlayMode::Hidden => 2,
    }
}

fn overlay_mode_for_index(index: u32) -> Option<KeymapOverlayMode> {
    match index {
        0 => Some(KeymapOverlayMode::FullButtons),
        1 => Some(KeymapOverlayMode::LabelsOnly),
        2 => Some(KeymapOverlayMode::Hidden),
        _ => None,
    }
}

fn overlay_mode_label(mode: KeymapOverlayMode) -> &'static str {
    OVERLAY_MODE_LABELS[overlay_mode_index(mode) as usize]
}

fn save_keymapper_profile_fields(
    path: &Path,
    current_name: Option<&str>,
    fields: &ProfileFields,
) -> Result<KeymapperConfig, String> {
    let new_name = fields.name.trim().to_string();
    if new_name.is_empty() {
        return Err("profile name is required".to_string());
    }
    let current_name = current_name.map(str::trim).filter(|name| !name.is_empty());
    update_keymapper_at_path(path, |config| {
        if let Some(old) = current_name.filter(|old| config.profiles.contains_key(*old)) {
            if old != new_name {
                config.rename_profile(old, &new_name)?;
            }
            let profile = config
                .profiles
                .get_mut(&new_name)
                .ok_or_else(|| format!("profile {new_name:?} does not exist"))?;
            apply_profile_fields(profile, fields)
        } else {
            if config.profiles.contains_key(&new_name) {
                return Err(format!("profile {new_name:?} already exists"));
            }
            let profile = profile_from_fields(fields)?;
            config.save_profile(profile)
        }
    })
}

fn delete_keymapper_profile_at(
    path: &Path,
    name: &str,
) -> Result<KeymapperConfig, String> {
    update_keymapper_at_path(path, |config| {
        if config.delete_profile(name).is_some() {
            Ok(())
        } else {
            Err(format!("profile {name:?} does not exist"))
        }
    })
}

#[derive(Clone, Debug, PartialEq)]
struct TapFields {
    key: String,
    x: String,
    y: String,
}

#[derive(Clone, Debug, PartialEq)]
struct ProfileFields {
    name: String,
    dpad_center_x: String,
    dpad_center_y: String,
    dpad_radius: String,
    look_center_x: String,
    look_center_y: String,
    look_sensitivity: String,
    look_toggle_key: String,
    taps: Vec<TapFields>,
}

fn profile_to_fields(profile: &KeymapProfile) -> ProfileFields {
    ProfileFields {
        name: profile.name.clone(),
        dpad_center_x: format!("{}", profile.dpad_center.0),
        dpad_center_y: format!("{}", profile.dpad_center.1),
        dpad_radius: format!("{}", profile.dpad_radius),
        look_center_x: format!("{}", profile.look_center.0),
        look_center_y: format!("{}", profile.look_center.1),
        look_sensitivity: format!("{}", profile.look_sensitivity),
        look_toggle_key: profile.look_toggle_key.clone(),
        taps: profile
            .taps
            .iter()
            .map(|(key, (x, y))| TapFields {
                key: key.clone(),
                x: format!("{x}"),
                y: format!("{y}"),
            })
            .collect(),
    }
}

fn blank_profile_fields() -> ProfileFields {
    profile_to_fields(&KeymapProfile::named(""))
}

fn parse_field_number(value: &str, label: &str) -> Result<f64, String> {
    let trimmed = value.trim();
    let parsed: f64 = trimmed
        .parse()
        .map_err(|_| format!("{label}: expected a number"))?;
    if !parsed.is_finite() {
        return Err(format!("{label}: expected a finite number"));
    }
    Ok(parsed)
}

fn apply_profile_fields(
    profile: &mut KeymapProfile,
    fields: &ProfileFields,
) -> Result<(), String> {
    profile.dpad_center = (
        parse_field_number(&fields.dpad_center_x, "dpad_center_x")?,
        parse_field_number(&fields.dpad_center_y, "dpad_center_y")?,
    );
    profile.dpad_radius = parse_field_number(&fields.dpad_radius, "dpad_radius")?;
    profile.look_center = (
        parse_field_number(&fields.look_center_x, "look_center_x")?,
        parse_field_number(&fields.look_center_y, "look_center_y")?,
    );
    profile.look_sensitivity =
        parse_field_number(&fields.look_sensitivity, "look_sensitivity")?;
    profile.look_toggle_key = fields.look_toggle_key.trim().to_string();
    profile.taps.clear();
    for tap in &fields.taps {
        let key = tap.key.trim();
        if key.is_empty() && tap.x.trim().is_empty() && tap.y.trim().is_empty() {
            continue;
        }
        if key.is_empty() {
            return Err("tap binding is missing a key".to_string());
        }
        if profile.taps.contains_key(key) {
            return Err(format!("duplicate tap key {key:?}"));
        }
        let x = parse_field_number(&tap.x, &format!("tap.{key}.x"))?;
        let y = parse_field_number(&tap.y, &format!("tap.{key}.y"))?;
        profile.taps.insert(key.to_string(), (x, y));
    }
    profile.validate()?;
    Ok(())
}

fn profile_from_fields(fields: &ProfileFields) -> Result<KeymapProfile, String> {
    let mut profile = KeymapProfile::named(fields.name.trim());
    apply_profile_fields(&mut profile, fields)?;
    Ok(profile)
}

#[derive(Clone)]
struct TapRowViews {
    id: usize,
    key: Entry,
    x: Entry,
    y: Entry,
}

#[derive(Clone)]
struct ProfileEditor {
    profiles: DropDown,
    name_entry: Entry,
    dpad_x: Entry,
    dpad_y: Entry,
    dpad_radius: Entry,
    look_x: Entry,
    look_y: Entry,
    look_toggle: Entry,
    look_sensitivity: Entry,
    taps_box: GtkBox,
    tap_rows: Rc<RefCell<Vec<TapRowViews>>>,
    next_tap_id: Rc<Cell<usize>>,
}

impl ProfileEditor {
    fn apply_fields(&self, fields: &ProfileFields) {
        self.name_entry.set_text(&fields.name);
        self.dpad_x.set_text(&fields.dpad_center_x);
        self.dpad_y.set_text(&fields.dpad_center_y);
        self.dpad_radius.set_text(&fields.dpad_radius);
        self.look_x.set_text(&fields.look_center_x);
        self.look_y.set_text(&fields.look_center_y);
        self.look_toggle.set_text(&fields.look_toggle_key);
        self.look_sensitivity.set_text(&fields.look_sensitivity);
        clear_children(&self.taps_box);
        self.tap_rows.borrow_mut().clear();
        for tap in &fields.taps {
            self.add_tap_row(tap);
        }
    }

    fn add_tap_row(&self, tap: &TapFields) {
        let id = self.next_tap_id.get();
        self.next_tap_id.set(id + 1);
        let row_widget = row(6);
        let key = entry_with_placeholder("Key");
        key.set_width_chars(10);
        key.set_max_width_chars(12);
        key.set_text(&tap.key);
        let x = entry_with_placeholder("x");
        x.set_width_chars(7);
        x.set_text(&tap.x);
        let y = entry_with_placeholder("y");
        y.set_width_chars(7);
        y.set_text(&tap.y);
        let remove = Button::with_label("Remove");
        remove.add_css_class(style::SECONDARY);
        row_widget.append(&key);
        row_widget.append(&x);
        row_widget.append(&y);
        row_widget.append(&remove);

        let tap_rows = self.tap_rows.clone();
        let taps_box = self.taps_box.clone();
        let row_for_remove = row_widget.clone();
        remove.connect_clicked(move |_| {
            tap_rows.borrow_mut().retain(|row| row.id != id);
            taps_box.remove(&row_for_remove);
        });

        self.taps_box.append(&row_widget);
        self.tap_rows.borrow_mut().push(TapRowViews { id, key, x, y });
    }

    fn fields(&self) -> ProfileFields {
        let mut taps = Vec::new();
        for tap in self.tap_rows.borrow().iter() {
            taps.push(TapFields {
                key: tap.key.text().to_string(),
                x: tap.x.text().to_string(),
                y: tap.y.text().to_string(),
            });
        }
        ProfileFields {
            name: self.name_entry.text().to_string(),
            dpad_center_x: self.dpad_x.text().to_string(),
            dpad_center_y: self.dpad_y.text().to_string(),
            dpad_radius: self.dpad_radius.text().to_string(),
            look_center_x: self.look_x.text().to_string(),
            look_center_y: self.look_y.text().to_string(),
            look_sensitivity: self.look_sensitivity.text().to_string(),
            look_toggle_key: self.look_toggle.text().to_string(),
            taps,
        }
    }
}

fn entry_with_placeholder(placeholder: &str) -> Entry {
    let entry = Entry::new();
    entry.set_placeholder_text(Some(placeholder));
    entry.set_width_chars(10);
    entry.set_max_width_chars(18);
    entry
}

fn captioned_entry(form: &GtkBox, title: &str, placeholder: &str) -> Entry {
    form.append(&label(title, Some("tupai-caption")));
    let entry = entry_with_placeholder(placeholder);
    form.append(&entry);
    entry
}

fn coordinate_row(
    form: &GtkBox,
    title: &str,
    x_placeholder: &str,
    y_placeholder: &str,
) -> (Entry, Entry) {
    form.append(&label(title, Some("tupai-caption")));
    let row_widget = row(8);
    let x = entry_with_placeholder(x_placeholder);
    let y = entry_with_placeholder(y_placeholder);
    row_widget.append(&x);
    row_widget.append(&y);
    form.append(&row_widget);
    (x, y)
}

fn sync_dialog_profiles(
    profiles: &DropDown,
    names_store: &Rc<RefCell<Vec<String>>>,
    config: &KeymapperConfig,
    select_name: Option<&str>,
    selecting: &Rc<Cell<bool>>,
) -> Option<String> {
    selecting.set(true);
    let names = keymapper_profile_names(config);
    let labels = keymapper_profile_labels(&names);
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    profiles.set_model(Some(&StringList::new(&refs)));
    profiles.set_sensitive(!names.is_empty());
    let selected = select_name
        .filter(|name| names.iter().any(|existing| existing == name))
        .map(str::to_string)
        .or_else(|| resolved_active_profile_name(config).map(str::to_string));
    let index = selected
        .as_ref()
        .and_then(|name| names.iter().position(|existing| existing == name))
        .unwrap_or(0);
    profiles.set_selected(u32::try_from(index).unwrap_or(0));
    *names_store.borrow_mut() = names;
    selecting.set(false);
    selected
}

fn open_keymapper_dialog(anchor: &Button, page: &WaydroidPage) {
    let path = page.inner.keymapper_path.clone();
    let initial = match path.as_deref() {
        Some(path) => match load_keymapper_from(path) {
            Ok(config) => config,
            Err(error) => {
                page.inner
                    .keymapper_note
                    .set_label(&format!("Could not read keymapper configuration: {error}"));
                return;
            }
        },
        None => KeymapperConfig::default(),
    };

    let parent = anchor
        .root()
        .and_then(|root| root.downcast::<gtk::Window>().ok());
    let dialog = TupaiDialog::new(parent.as_ref(), "Waydroid Keymapper", 560, 700);
    let form = GtkBox::new(Orientation::Vertical, 10);
    form.set_margin_top(16);
    form.set_margin_bottom(16);
    form.set_margin_start(16);
    form.set_margin_end(16);

    form.append(&label(
        "Global keymapper profiles apply to every Android app while Waydroid is focused. \
         Add, rename or delete profiles here; inside Waydroid press F2 to open the visual \
         editor for dragging controls or right-clicking bindings.",
        Some("tupai-caption"),
    ));

    let names_store = Rc::new(RefCell::new(keymapper_profile_names(&initial)));
    let initial_selection = resolved_active_profile_name(&initial).map(str::to_string);
    let profile_labels = keymapper_profile_labels(&names_store.borrow());
    let profile_refs: Vec<&str> = profile_labels.iter().map(String::as_str).collect();
    let profiles = DropDown::new(
        Some(StringList::new(&profile_refs)),
        gtk::Expression::NONE,
    );
    profiles.set_hexpand(true);
    profiles.set_sensitive(!names_store.borrow().is_empty());
    profiles.set_selected(keymapper_active_index(&initial));
    form.append(&label("Global Profile", Some("tupai-caption")));
    let selector_row = row(8);
    let new_profile = Button::with_label("New Profile");
    new_profile.add_css_class(style::SECONDARY);
    let delete_profile = Button::with_label("Delete Profile");
    delete_profile.add_css_class(style::SECONDARY);
    selector_row.append(&profiles);
    selector_row.append(&new_profile);
    selector_row.append(&delete_profile);
    form.append(&selector_row);

    form.append(&label("Profile Name", Some("tupai-caption")));
    let name_entry = entry_with_placeholder("Main Profile");
    name_entry.set_width_chars(32);
    name_entry.set_max_width_chars(48);
    form.append(&name_entry);

    let (dpad_x, dpad_y) = coordinate_row(
        &form,
        "Virtual D-Pad Center (x, y)",
        "x (0.0–1.0)",
        "y (0.0–1.0)",
    );
    let dpad_radius = captioned_entry(&form, "Virtual D-Pad Radius", "0.12");
    let (look_x, look_y) = coordinate_row(
        &form,
        "Mouse-Look Center (x, y)",
        "x (0.0–1.0)",
        "y (0.0–1.0)",
    );
    let look_toggle = captioned_entry(&form, "Mouse-Look Toggle Key", "F10");
    let look_sensitivity = captioned_entry(&form, "Mouse-Look Sensitivity", "1.0");

    form.append(&label(
        "Tap Key Bindings (key → x, y)",
        Some("tupai-caption"),
    ));
    let taps_box = GtkBox::new(Orientation::Vertical, 6);
    form.append(&taps_box);
    let add_tap = Button::with_label("Add Tap Binding");
    add_tap.add_css_class(style::SECONDARY);
    add_tap.set_halign(Align::Start);
    form.append(&add_tap);

    let editor = ProfileEditor {
        profiles: profiles.clone(),
        name_entry,
        dpad_x,
        dpad_y,
        dpad_radius,
        look_x,
        look_y,
        look_toggle,
        look_sensitivity,
        taps_box,
        tap_rows: Rc::new(RefCell::new(Vec::new())),
        next_tap_id: Rc::new(Cell::new(0)),
    };
    let initial_fields = initial_selection
        .as_deref()
        .and_then(|name| initial.profile(name))
        .map(profile_to_fields)
        .unwrap_or_else(blank_profile_fields);
    editor.apply_fields(&initial_fields);

    let error_label = label("", Some("tupai-caption"));
    error_label.set_visible(false);
    error_label.set_margin_start(16);
    error_label.set_margin_end(16);
    error_label.set_margin_bottom(8);

    let config = Rc::new(RefCell::new(initial));
    let current_name = Rc::new(RefCell::new(initial_selection));
    let selecting = Rc::new(Cell::new(false));
    {
        let editor = editor.clone();
        let selecting = Rc::clone(&selecting);
        let current_name = Rc::clone(&current_name);
        new_profile.connect_clicked(move |_| {
            selecting.set(true);
            editor.profiles.set_selected(0);
            selecting.set(false);
            *current_name.borrow_mut() = None;
            editor.apply_fields(&blank_profile_fields());
            editor.name_entry.grab_focus();
        });
    }
    {
        let editor = editor.clone();
        let config = Rc::clone(&config);
        let names_store = Rc::clone(&names_store);
        let current_name = Rc::clone(&current_name);
        let selecting = Rc::clone(&selecting);
        profiles.connect_selected_notify(move |combo| {
            if selecting.get() {
                return;
            }
            let index = usize::try_from(combo.selected()).ok();
            let Some(name) = index.and_then(|index| names_store.borrow().get(index).cloned())
            else {
                return;
            };
            let profile = config.borrow().profile(&name).cloned();
            if let Some(profile) = profile {
                *current_name.borrow_mut() = Some(name);
                editor.apply_fields(&profile_to_fields(&profile));
            }
        });
    }
    {
        let editor = editor.clone();
        let profiles = profiles.clone();
        let config = Rc::clone(&config);
        let names_store = Rc::clone(&names_store);
        let current_name = Rc::clone(&current_name);
        let selecting = Rc::clone(&selecting);
        let error_label = error_label.clone();
        let path = path.clone();
        let page = page.clone();
        delete_profile.connect_clicked(move |_| {
            let Some(old) = current_name.borrow().clone() else {
                error_label.set_label("Select a saved profile to delete.");
                error_label.set_visible(true);
                return;
            };
            let Some(path) = path.as_deref() else {
                error_label.set_label(
                    "Could not resolve $XDG_CONFIG_HOME/delima/waydroid-keymapper.conf.",
                );
                error_label.set_visible(true);
                return;
            };
            match delete_keymapper_profile_at(path, &old) {
                Ok(updated) => {
                    error_label.set_visible(false);
                    *config.borrow_mut() = updated;
                    let snapshot = config.borrow().clone();
                    let selected =
                        sync_dialog_profiles(&profiles, &names_store, &snapshot, None, &selecting);
                    *current_name.borrow_mut() = selected.clone();
                    let fields = selected
                        .as_deref()
                        .and_then(|name| snapshot.profile(name))
                        .map(profile_to_fields)
                        .unwrap_or_else(blank_profile_fields);
                    editor.apply_fields(&fields);
                    page.inner.keymapper_note.set_label(&format!(
                        "Deleted global keymapper profile {old} ({} configured).",
                        snapshot.profiles.len()
                    ));
                    page.refresh_keymapper_quick(&snapshot);
                }
                Err(message) => {
                    error_label.set_label(&format!("Could not delete keymapper profile: {message}"));
                    error_label.set_visible(true);
                }
            }
        });
    }
    {
        let editor = editor.clone();
        add_tap.connect_clicked(move |_| {
            editor.add_tap_row(&TapFields {
                key: String::new(),
                x: String::new(),
                y: String::new(),
            });
        });
    }

    dialog.content().append(&dialog_scrolled(&form));
    dialog.content().append(&error_label);

    let cancel = Button::with_label("Cancel");
    cancel.add_css_class(style::SECONDARY);
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }
    let save = Button::with_label("Save Profile");
    save.add_css_class(style::PRIMARY);
    dialog.add_action(&cancel);
    dialog.add_action(&save);
    {
        let dialog = dialog.clone();
        let editor = editor.clone();
        let profiles = profiles.clone();
        let config = Rc::clone(&config);
        let names_store = Rc::clone(&names_store);
        let current_name = Rc::clone(&current_name);
        let selecting = Rc::clone(&selecting);
        let path = path.clone();
        let error_label = error_label.clone();
        let page = page.clone();
        save.connect_clicked(move |_| {
            let fields = editor.fields();
            let new_name = fields.name.trim().to_string();
            if new_name.is_empty() {
                error_label.set_label("profile name is required");
                error_label.set_visible(true);
                return;
            }
            let Some(path) = path.as_deref() else {
                error_label.set_label(
                    "Could not resolve $XDG_CONFIG_HOME/delima/waydroid-keymapper.conf.",
                );
                error_label.set_visible(true);
                return;
            };
            let current = current_name.borrow().clone();
            match save_keymapper_profile_fields(path, current.as_deref(), &fields) {
                Ok(updated) => {
                    error_label.set_visible(false);
                    *config.borrow_mut() = updated;
                    let snapshot = config.borrow().clone();
                    let selected = sync_dialog_profiles(
                        &profiles,
                        &names_store,
                        &snapshot,
                        Some(&new_name),
                        &selecting,
                    );
                    *current_name.borrow_mut() = selected.clone();
                    let refreshed = selected
                        .as_deref()
                        .and_then(|name| snapshot.profile(name))
                        .map(profile_to_fields)
                        .unwrap_or_else(blank_profile_fields);
                    editor.apply_fields(&refreshed);
                    page.inner.keymapper_note.set_label(&format!(
                        "Saved global keymapper profile {new_name} ({} configured).",
                        snapshot.profiles.len()
                    ));
                    page.refresh_keymapper_quick(&snapshot);
                    dialog.close();
                }
                Err(message) => {
                    error_label.set_label(&format!("Could not save keymapper profile: {message}"));
                    error_label.set_visible(true);
                }
            }
        });
    }

    dialog.present();
    editor.name_entry.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(name: &str) -> PathBuf {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "delima-settings-waydroid-page-{}-{name}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn workspace_and_launcher_visibility_toggles_persist_to_waydroid_conf() {
        let dir = scratch("workspace");
        let path = dir.join("delima/waydroid.conf");

        let defaults = load_waydroid_config(Some(&path));
        assert!(workspace_toggle_enabled(defaults));
        assert!(hide_android_apps_enabled(defaults));
        assert_eq!(
            workspace_hint_text(true),
            "The app gets a fresh workspace of its own, so it never covers desktop windows."
        );
        let hidden_caption = hide_android_apps_hint_text(true);
        assert!(hidden_caption.contains("newly installed Android apps"));
        assert!(hidden_caption.contains("every installed Android app shortcut"));
        assert!(hide_android_apps_hint_text(false).contains("shown individually"));

        let saved_no_hide = save_hide_android_apps_toggle(&path, false).unwrap();
        assert!(!saved_no_hide.hide_android_apps_in_launcher);
        assert!(saved_no_hide.auto_fullscreen_workspace);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("auto_fullscreen_workspace = true"));
        assert!(text.contains("hide_android_apps_in_launcher = false"));
        let reloaded = load_waydroid_config(Some(&path));
        assert!(!hide_android_apps_enabled(reloaded));
        assert!(workspace_toggle_enabled(reloaded));

        let saved_off = save_workspace_toggle(&path, false).unwrap();
        assert!(!saved_off.auto_fullscreen_workspace);
        assert!(!saved_off.hide_android_apps_in_launcher);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("auto_fullscreen_workspace = false"));
        assert!(text.contains("hide_android_apps_in_launcher = false"));

        let saved_on = save_workspace_toggle(&path, true).unwrap();
        assert!(saved_on.auto_fullscreen_workspace);
        assert!(!saved_on.hide_android_apps_in_launcher);
        let saved_hide = save_hide_android_apps_toggle(&path, true).unwrap();
        assert!(saved_hide.hide_android_apps_in_launcher);
        assert!(saved_hide.auto_fullscreen_workspace);
        assert!(hide_android_apps_enabled(load_waydroid_config(Some(&path))));

        std::fs::write(&path, "garbage\n").unwrap();
        assert!(save_workspace_toggle(&path, true).is_err());
        assert!(save_hide_android_apps_toggle(&path, true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "garbage\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keymapper_profile_fields_round_trip_and_edit_existing_config() {
        let dir = scratch("keymapper");
        let path = dir.join("delima/waydroid-keymapper.conf");

        let mut fields = profile_to_fields(&KeymapProfile::named("Main Profile"));
        fields.dpad_center_x = "0.25".to_string();
        fields.dpad_center_y = "0.75".to_string();
        fields.dpad_radius = "0.15".to_string();
        fields.look_toggle_key = "F9".to_string();
        fields.look_sensitivity = "1.75".to_string();
        fields.taps.push(TapFields {
            key: "E".to_string(),
            x: "0.85".to_string(),
            y: "0.8".to_string(),
        });
        fields.taps.push(TapFields {
            key: "Space".to_string(),
            x: "0.5".to_string(),
            y: "0.9".to_string(),
        });
        let profile = profile_from_fields(&fields).unwrap();
        assert_eq!(profile.name, "Main Profile");
        assert_eq!(profile.dpad_center, (0.25, 0.75));
        assert_eq!(profile.dpad_radius, 0.15);
        assert_eq!(profile.look_toggle_key, "F9");
        assert_eq!(profile.look_sensitivity, 1.75);
        assert_eq!(profile.taps.get("E"), Some(&(0.85, 0.8)));
        assert_eq!(profile.taps.get("Space"), Some(&(0.5, 0.9)));

        let config = save_keymapper_profile_fields(&path, None, &fields).unwrap();
        assert_eq!(config.profiles.len(), 1);
        let loaded = load_keymapper_from(&path).unwrap();
        let stored = loaded.profile("Main Profile").unwrap();
        assert_eq!(stored.dpad_center, (0.25, 0.75));
        assert_eq!(stored.look_toggle_key, "F9");
        assert_eq!(stored.taps.get("E"), Some(&(0.85, 0.8)));
        let serialized = std::fs::read_to_string(&path).unwrap();
        assert!(serialized.contains("[profile Main Profile]"));

        // Editing the same profile replaces it and preserves visual controls.
        let mut with_control = load_keymapper_from(&path).unwrap();
        let mut controlled = with_control.profile("Main Profile").unwrap().clone();
        controlled
            .upsert_control(delima_system::waydroid::KeymapControl::joystick(
                "move",
                (0.2, 0.7),
                0.1,
                "WASD",
            ))
            .unwrap();
        with_control.save_profile(controlled).unwrap();
        with_control.save_to_path(&path).unwrap();

        let stored = load_keymapper_from(&path)
            .unwrap()
            .profile("Main Profile")
            .unwrap()
            .clone();
        let mut edited = profile_to_fields(&stored);
        edited.dpad_radius = "0.2".to_string();
        edited.taps.clear();
        edited.taps.push(TapFields {
            key: "Q".to_string(),
            x: "0.4".to_string(),
            y: "0.6".to_string(),
        });
        let config = save_keymapper_profile_fields(&path, Some("Main Profile"), &edited).unwrap();
        assert_eq!(config.profiles.len(), 1);
        assert_eq!(
            update_keymapper_at_path(&path, |config| {
                config.set_active_profile(Some("Main Profile"))
            })
            .unwrap()
            .active_profile
            .as_deref(),
            Some("Main Profile")
        );
        let stored = load_keymapper_from(&path)
            .unwrap()
            .profile("Main Profile")
            .unwrap()
            .clone();
        assert_eq!(stored.dpad_radius, 0.2);
        assert!(stored.taps.get("E").is_none());
        assert_eq!(stored.taps.get("Q"), Some(&(0.4, 0.6)));
        assert!(stored.control("move").is_some());

        // Renaming updates the key, package mirror and active profile.
        let mut renamed = profile_to_fields(&stored);
        renamed.name = "Primary".to_string();
        let config =
            save_keymapper_profile_fields(&path, Some("Main Profile"), &renamed).unwrap();
        assert_eq!(config.profiles.len(), 1);
        assert_eq!(config.active_profile.as_deref(), Some("Primary"));
        assert!(config.profile("Main Profile").is_none());
        let renamed_profile = config.profile("Primary").unwrap();
        assert_eq!(renamed_profile.name, "Primary");
        assert_eq!(renamed_profile.package, "");
        assert!(renamed_profile.control("move").is_some());

        // Adding a second global profile keeps both.
        let mut other = blank_profile_fields();
        other.name = "Alt Profile".to_string();
        other.taps.push(TapFields {
            key: "F".to_string(),
            x: "0.3".to_string(),
            y: "0.4".to_string(),
        });
        let config = save_keymapper_profile_fields(&path, None, &other).unwrap();
        assert_eq!(config.profiles.len(), 2);
        assert!(save_keymapper_profile_fields(&path, None, &other).is_err());
        assert_eq!(load_keymapper_from(&path).unwrap().profiles.len(), 2);
        assert_eq!(
            keymapper_profile_names(&config),
            vec!["Alt Profile".to_string(), "Primary".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn global_keymapper_quick_settings_and_profile_deletion() {
        let dir = scratch("global-preferences");
        let path = dir.join("delima/waydroid-keymapper.conf");

        let mut main_fields = blank_profile_fields();
        main_fields.name = "Main Profile".to_string();
        save_keymapper_profile_fields(&path, None, &main_fields).unwrap();
        let mut alt_fields = blank_profile_fields();
        alt_fields.name = "Alt Profile".to_string();
        save_keymapper_profile_fields(&path, None, &alt_fields).unwrap();

        assert_eq!(
            keymapper_profile_labels(&[]),
            vec!["No saved profiles".to_string()]
        );
        assert_eq!(OVERLAY_MODE_LABELS, ["Buttons", "Key Letters Only", "Hidden"]);
        for (mode, index) in [
            (KeymapOverlayMode::FullButtons, 0),
            (KeymapOverlayMode::LabelsOnly, 1),
            (KeymapOverlayMode::Hidden, 2),
        ] {
            assert_eq!(overlay_mode_index(mode), index);
            assert_eq!(overlay_mode_for_index(index), Some(mode));
            assert_eq!(overlay_mode_label(mode), OVERLAY_MODE_LABELS[index as usize]);
        }
        assert_eq!(overlay_mode_for_index(3), None);

        let config = update_keymapper_at_path(&path, |config| {
            config.set_active_profile(Some("Alt Profile"))?;
            config.overlay_mode = KeymapOverlayMode::LabelsOnly;
            config.mouse_to_touch = true;
            config.pen_to_touch = true;
            Ok(())
        })
        .unwrap();
        assert_eq!(resolved_active_profile_name(&config), Some("Alt Profile"));
        assert_eq!(keymapper_active_index(&config), 0);
        let loaded = load_keymapper_from(&path).unwrap();
        assert_eq!(loaded.active_profile.as_deref(), Some("Alt Profile"));
        assert_eq!(loaded.overlay_mode, KeymapOverlayMode::LabelsOnly);
        assert!(loaded.mouse_to_touch);
        assert!(loaded.pen_to_touch);

        // Unset active profile falls back to `default` or the first saved name.
        let fallback = update_keymapper_at_path(&path, |config| {
            config.set_active_profile(None)
        })
        .unwrap();
        assert_eq!(fallback.active_profile, None);
        assert_eq!(resolved_active_profile_name(&fallback), Some("Alt Profile"));

        let deleted = delete_keymapper_profile_at(&path, "Alt Profile").unwrap();
        assert!(deleted.profile("Alt Profile").is_none());
        assert_eq!(keymapper_profile_names(&deleted), vec!["Main Profile".to_string()]);
        assert!(delete_keymapper_profile_at(&path, "Alt Profile").is_err());

        let active_deleted = update_keymapper_at_path(&path, |config| {
            config.set_active_profile(Some("Main Profile"))?;
            Ok(())
        })
        .unwrap();
        assert_eq!(active_deleted.active_profile.as_deref(), Some("Main Profile"));
        let deleted = delete_keymapper_profile_at(&path, "Main Profile").unwrap();
        assert_eq!(deleted.active_profile, None);
        assert!(deleted.profiles.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_keymapper_fields_are_rejected_before_writing() {
        let dir = scratch("invalid-keymapper");
        let path = dir.join("delima/waydroid-keymapper.conf");

        let bad_name = profile_to_fields(&KeymapProfile::named("Bad[Name]"));
        assert!(profile_from_fields(&bad_name).is_err());

        let mut bad_dpad = profile_to_fields(&KeymapProfile::named("Main Profile"));
        bad_dpad.dpad_center_x = "1.5".to_string();
        assert!(profile_from_fields(&bad_dpad).is_err());
        assert!(!path.exists(), "invalid profiles must not be written");

        let mut duplicate = profile_to_fields(&KeymapProfile::named("Main Profile"));
        duplicate.taps.push(TapFields {
            key: "E".to_string(),
            x: "0.1".to_string(),
            y: "0.2".to_string(),
        });
        duplicate.taps.push(TapFields {
            key: "E".to_string(),
            x: "0.3".to_string(),
            y: "0.4".to_string(),
        });
        assert!(profile_from_fields(&duplicate).is_err());

        let mut missing_key = profile_to_fields(&KeymapProfile::named("Main Profile"));
        missing_key.taps.push(TapFields {
            key: String::new(),
            x: "0.1".to_string(),
            y: "0.2".to_string(),
        });
        assert!(profile_from_fields(&missing_key).is_err());

        // Completely empty tap rows are ignored.
        let mut empty_row = profile_to_fields(&KeymapProfile::named("Main Profile"));
        empty_row.taps.push(TapFields {
            key: String::new(),
            x: String::new(),
            y: String::new(),
        });
        assert!(profile_from_fields(&empty_row).unwrap().taps.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_and_app_list_commands_respect_mock_and_installation() {
        assert!(status_command_with(true, true).is_none());
        assert!(status_command_with(false, false).is_none());
        assert_eq!(
            status_command_with(false, true).unwrap().display(),
            "waydroid status"
        );
        assert!(app_list_command_with(true, true).is_none());
        assert_eq!(
            app_list_command_with(false, true).unwrap().display(),
            "waydroid app list"
        );
        assert_eq!(run_state_label(Some(RunState::Running)), "Running");
        assert_eq!(run_state_label(Some(RunState::Stopped)), "Stopped");
        assert_eq!(run_state_label(None), "Unknown");
    }

    #[gtk::test]
    fn mocked_page_shows_init_hint_and_disables_session_controls() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let probe = ProbeStatus {
            installed: true,
            binary: Some(PathBuf::from("/usr/bin/waydroid")),
            running: false,
        };
        let page = build_page(&probe, true);
        let mut labels = Vec::new();
        collect_labels(page.upcast_ref(), &mut labels);
        assert!(labels.iter().any(|text| text == "VANILLA — AOSP image without Google services"));
        assert!(labels.iter().any(|text| text.contains("GAPPS")));
        assert!(labels.iter().any(|text| text == "Open Keymapper Configuration"));
        assert!(labels
            .iter()
            .any(|text| text == "Hide Android apps from Launcher"));
        assert!(labels.iter().any(|text| text == "Active global profile"));
        assert!(labels.iter().any(|text| text == "Overlay Mode"));
        assert!(labels.iter().any(|text| text == "Mouse -> Touch"));
        assert!(labels.iter().any(|text| text == "Pen -> Touch"));
        assert!(labels
            .iter()
            .any(|text| text.contains("F1") && text.contains("F2")));
        assert!(labels.iter().any(|text| text == "com.android.settings"));
        assert!(labels.iter().any(|text| text == "Launch"));
        assert!(labels
            .iter()
            .any(|text| text == "Mocked run: Waydroid session commands are disabled."));

        let start = find_button(page.upcast_ref(), "Start Session").expect("start button");
        let stop = find_button(page.upcast_ref(), "Stop Session").expect("stop button");
        let full_ui =
            find_button(page.upcast_ref(), "Open Full Android UI").expect("full ui button");
        let keymapper =
            find_button(page.upcast_ref(), "Open Keymapper Configuration").expect("keymapper");
        assert!(!start.is_sensitive());
        assert!(!stop.is_sensitive());
        assert!(!full_ui.is_sensitive());
        assert!(keymapper.is_sensitive());
    }

    fn find_button(widget: &gtk::Widget, text: &str) -> Option<Button> {
        if let Some(button) = widget.downcast_ref::<Button>()
            && button.label().as_deref() == Some(text)
        {
            return Some(button.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(found) = find_button(&current, text) {
                return Some(found);
            }
            child = current.next_sibling();
        }
        None
    }

    fn collect_labels(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push(label.label().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_labels(&current, out);
            child = current.next_sibling();
        }
    }
}
