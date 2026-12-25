//! `delima-capture`: compact standalone DELIMA screen recorder and capture UI.
//!
//! Recording state is shared with `delima-shell` through
//! `delima-recorder.sock`. When the shell is not running the app falls back to
//! its own local [`RecorderHost`], so both entry points always stay usable.

#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;

use tupai::{TupaiApplication, TupaiCard, TupaiSwitch, TupaiWindow, ThemeManager, style};
use delima_shell::recorder::{
    self, AudioMode, CaptureOutput, EncoderPreference, RecordTarget, RecorderHost,
    RecorderSnapshot, RecordingOptions,
};
use delima_shell::screenshot::{self, CaptureChoice, CaptureOverlay, CapturedScreenshot};
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, DropDown, Label, Orientation, StringList, Window};

const APP_ID: &str = "io.delima.DelimaCapture";
const APP_NAME: &str = "Capture";
const APP_ICON: &str = "delima-capture";

/// Default window size chosen so the compact layout fits without scrolling.
const DEFAULT_WINDOW_SIZE: (i32, i32) = (404, 541);
/// Minimum width, comfortably below the default so the window can still shrink
/// a little on small outputs.
const MIN_WINDOW_WIDTH: i32 = 380;
/// Minimum height keeps the primary action and footer reachable.
const MIN_WINDOW_HEIGHT: i32 = 320;

/// Initializes GTK through Tupai before any GTK window/icon helper runs.
fn initialize_application() -> TupaiApplication {
    let app = TupaiApplication::new(APP_ID);
    Window::set_default_icon_name(APP_ICON);
    app
}

thread_local! {
    static CONTROLLER: RefCell<Option<Rc<CaptureController>>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Record,
    Screenshot,
}

#[derive(Clone)]
enum OverlayAction {
    Screenshot,
    Record(RecordingOptions),
}

struct RegionOverlayState {
    window: Window,
    overlay: Rc<CaptureOverlay>,
}

struct CaptureController {
    window: TupaiWindow,
    mode: Cell<Mode>,
    region_target: Cell<bool>,
    local: RecorderHost,
    outputs: RefCell<Vec<CaptureOutput>>,
    mode_record_button: Button,
    mode_screenshot_button: Button,
    output_dropdown: DropDown,
    region_button: Button,
    fps_dropdown: DropDown,
    cursor_switch: TupaiSwitch,
    audio_dropdown: DropDown,
    encoder_dropdown: DropDown,
    primary_button: Button,
    status_label: Label,
    last_label: Label,
    open_folder_button: Button,
    play_button: Button,
    last_file: RefCell<Option<PathBuf>>,
    last_snapshot_last: RefCell<Option<PathBuf>>,
    was_recording: Cell<bool>,
    starting: Cell<bool>,
    cancel_requested: Cell<bool>,
    start_generation: Cell<u64>,
    remote_snapshot: RefCell<RecorderSnapshot>,
    remote_poll_in_flight: Cell<bool>,
    outputs_loading: Cell<bool>,
    region_overlay: RefCell<Option<RegionOverlayState>>,
}

impl CaptureController {
    fn new(application: &gtk::Application) -> Rc<Self> {
        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_title(Some(APP_NAME));
        window
            .window()
            .set_default_size(DEFAULT_WINDOW_SIZE.0, DEFAULT_WINDOW_SIZE.1);
        window
            .window()
            .set_size_request(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT);
        window.header().set_title(APP_NAME);
        window
            .header()
            .set_subtitle(Some("Screen recording & screenshots"));
        let content = window.content();
        content.set_spacing(10);

        let prefs = recorder::load_preferences();

        // Mode switch.
        let mode_row = GtkBox::new(Orientation::Horizontal, 6);
        mode_row.set_homogeneous(true);
        let mode_record_button = Button::with_label("Record Video");
        mode_record_button.add_css_class(style::PRIMARY);
        mode_record_button.update_property(&[gtk::accessible::Property::Label("Record Video")]);
        let mode_screenshot_button = Button::with_label("Take Screenshot");
        mode_screenshot_button.add_css_class(style::SECONDARY);
        mode_screenshot_button
            .update_property(&[gtk::accessible::Property::Label("Take Screenshot")]);
        mode_row.append(&mode_record_button);
        mode_row.append(&mode_screenshot_button);
        content.append(&mode_row);

        // Capture target card.
        let target_card = TupaiCard::new();
        let target_row = GtkBox::new(Orientation::Horizontal, 8);
        target_row.set_valign(Align::Center);
        let target_label = Label::new(Some("Display"));
        target_label.set_hexpand(true);
        target_label.set_xalign(0.0);
        target_label.add_css_class("tupai-caption");
        let output_dropdown = DropDown::from_strings(&["No displays found"]);
        output_dropdown.set_valign(Align::Center);
        output_dropdown.set_hexpand(true);
        output_dropdown.set_tooltip_text(Some("Capture display"));
        target_row.append(&target_label);
        target_row.append(&output_dropdown);
        target_card.add(&target_row);

        let region_button = Button::with_label("Select Region");
        region_button.add_css_class(style::SECONDARY);
        region_button.set_tooltip_text(Some("Pick a screen region instead of a whole display"));
        region_button.update_property(&[gtk::accessible::Property::Label("Select Region")]);
        target_card.add(&region_button);
        content.append(target_card.widget());

        // Recording settings card.
        let settings_card = TupaiCard::new();
        let fps_dropdown = DropDown::from_strings(&["30 FPS", "60 FPS"]);
        fps_dropdown.set_selected(if prefs.fps == 30 { 0 } else { 1 });
        fps_dropdown.set_valign(Align::Center);
        fps_dropdown.set_tooltip_text(Some("Recording frame rate"));
        settings_card.add(&setting_row("Frame Rate", &fps_dropdown));

        let cursor_switch = TupaiSwitch::with_active(prefs.include_cursor);
        cursor_switch
            .widget()
            .set_tooltip_text(Some("Include the mouse pointer in the recording"));
        settings_card.add(&setting_row("Show Cursor", cursor_switch.widget()));

        let audio_labels: Vec<&str> = AudioMode::ALL.iter().map(|mode| mode.label()).collect();
        let audio_dropdown = DropDown::from_strings(&audio_labels);
        let audio_index = AudioMode::ALL
            .iter()
            .position(|mode| *mode == prefs.audio)
            .unwrap_or(0) as u32;
        audio_dropdown.set_selected(audio_index);
        audio_dropdown.set_valign(Align::Center);
        audio_dropdown.set_tooltip_text(Some("System + Mic records everything playing on the default output, including game and call audio, plus your default microphone."));
        settings_card.add(&setting_row("Audio", &audio_dropdown));

        let encoder_dropdown = DropDown::from_strings(&["Auto (VA-API)", "Software (x264)"]);
        encoder_dropdown.set_selected(if prefs.encoder == EncoderPreference::Software {
            1
        } else {
            0
        });
        encoder_dropdown.set_valign(Align::Center);
        encoder_dropdown.set_tooltip_text(Some("Video encoder preference"));
        settings_card.add(&setting_row("Encoder", &encoder_dropdown));
        content.append(settings_card.widget());

        // Primary action + status.
        let primary_button = Button::with_label("Start Recording");
        primary_button.add_css_class(style::PRIMARY);
        primary_button.set_hexpand(true);
        primary_button.set_tooltip_text(Some("Start or stop recording (Super+Shift+R toggles)"));
        primary_button.update_property(&[gtk::accessible::Property::Label("Start Recording")]);
        content.append(&primary_button);

        let status_label = Label::new(Some("Ready"));
        status_label.set_halign(Align::Start);
        status_label.set_xalign(0.0);
        status_label.set_wrap(true);
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status_label.add_css_class("tupai-caption");
        content.append(&status_label);

        // Last saved file row.
        let last_row = GtkBox::new(Orientation::Horizontal, 6);
        last_row.set_valign(Align::Center);
        let last_label = Label::new(Some("No recordings yet"));
        last_label.set_hexpand(true);
        last_label.set_halign(Align::Start);
        last_label.set_xalign(0.0);
        last_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        last_label.add_css_class("tupai-dim");
        let open_folder_button = Button::with_label("Open Folder");
        open_folder_button.set_sensitive(false);
        open_folder_button.set_tooltip_text(Some("Reveal the saved recording in the file manager"));
        let play_button = Button::with_label("Play Clip");
        play_button.set_sensitive(false);
        play_button.set_tooltip_text(Some("Play the recording with the default video player"));
        last_row.append(&last_label);
        last_row.append(&open_folder_button);
        last_row.append(&play_button);
        content.append(&last_row);

        Rc::new(Self {
            window,
            mode: Cell::new(Mode::Record),
            region_target: Cell::new(false),
            local: RecorderHost::new(),
            outputs: RefCell::new(Vec::new()),
            mode_record_button,
            mode_screenshot_button,
            output_dropdown,
            region_button,
            fps_dropdown,
            cursor_switch,
            audio_dropdown,
            encoder_dropdown,
            primary_button,
            status_label,
            last_label,
            open_folder_button,
            play_button,
            last_file: RefCell::new(None),
            last_snapshot_last: RefCell::new(None),
            was_recording: Cell::new(false),
            starting: Cell::new(false),
            cancel_requested: Cell::new(false),
            start_generation: Cell::new(0),
            remote_snapshot: RefCell::new(RecorderSnapshot::default()),
            remote_poll_in_flight: Cell::new(false),
            outputs_loading: Cell::new(false),
            region_overlay: RefCell::new(None),
        })
    }

    fn wire(self: &Rc<Self>, weak: &Weak<Self>) {
        {
            let weak = weak.clone();
            self.mode_record_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.set_mode(Mode::Record);
                }
            });
        }
        {
            let weak = weak.clone();
            self.mode_screenshot_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.set_mode(Mode::Screenshot);
                }
            });
        }
        {
            let weak = weak.clone();
            self.region_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.region_target.set(true);
                    this.sync_region_button();
                    this.update_primary_button();
                }
            });
        }
        {
            let weak = weak.clone();
            self.output_dropdown.connect_selected_notify(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.region_target.set(false);
                    this.sync_region_button();
                    this.save_preferences();
                }
            });
        }
        {
            let weak = weak.clone();
            self.primary_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.handle_primary();
                }
            });
        }
        {
            let weak = weak.clone();
            self.fps_dropdown.connect_selected_notify(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.save_preferences();
                }
            });
        }
        {
            let weak = weak.clone();
            self.cursor_switch.connect_toggled(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.save_preferences();
                }
            });
        }
        {
            let weak = weak.clone();
            self.audio_dropdown.connect_selected_notify(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.save_preferences();
                }
            });
        }
        {
            let weak = weak.clone();
            self.encoder_dropdown.connect_selected_notify(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.save_preferences();
                }
            });
        }
        {
            let weak = weak.clone();
            self.open_folder_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade()
                    && let Some(path) = this.last_file.borrow().clone()
                {
                    screenshot::open_folder(&path);
                }
            });
        }
        {
            let weak = weak.clone();
            self.play_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade()
                    && let Some(path) = this.last_file.borrow().clone()
                {
                    screenshot::play_file(&path);
                }
            });
        }

        self.refresh_outputs();
        self.sync_mode_buttons();
        self.sync_region_button();
        self.save_preferences();
        let weak_tick = weak.clone();
        glib::timeout_add_local(Duration::from_millis(500), move || {
            let Some(this) = weak_tick.upgrade() else {
                return glib::ControlFlow::Break;
            };
            this.poll_remote_snapshot();
            this.refresh_status();
            glib::ControlFlow::Continue
        });
        self.poll_remote_snapshot();
        self.refresh_status();
        recorder::prewarm_ffmpeg_probe_async();
    }

    fn set_mode(&self, mode: Mode) {
        if self.mode.replace(mode) == mode {
            return;
        }
        self.sync_mode_buttons();
        self.update_primary_button();
    }

    fn sync_mode_buttons(&self) {
        let record = self.mode.get() == Mode::Record;
        set_active_button(&self.mode_record_button, record);
        set_active_button(&self.mode_screenshot_button, !record);
    }

    fn sync_region_button(&self) {
        let active = self.region_target.get();
        set_active_button(&self.region_button, active);
        self.region_button.set_label(if active {
            "Region Selected"
        } else {
            "Select Region"
        });
    }

    fn save_preferences(&self) {
        recorder::save_preferences(&recorder::RecordingPreferences {
            fps: self.selected_fps(),
            include_cursor: self.cursor_switch.is_active(),
            audio: self.selected_audio(),
            encoder: self.selected_encoder(),
        });
    }

    fn selected_fps(&self) -> u32 {
        if self.fps_dropdown.selected() == 0 {
            30
        } else {
            60
        }
    }

    fn selected_audio(&self) -> AudioMode {
        AudioMode::ALL
            .get(self.audio_dropdown.selected() as usize)
            .copied()
            .unwrap_or(AudioMode::None)
    }

    fn selected_encoder(&self) -> EncoderPreference {
        if self.encoder_dropdown.selected() == 1 {
            EncoderPreference::Software
        } else {
            EncoderPreference::Auto
        }
    }

    fn selected_output(&self) -> Option<CaptureOutput> {
        let index = self.output_dropdown.selected() as usize;
        self.outputs.borrow().get(index).cloned()
    }

    fn ensure_output(self: &Rc<Self>) -> Result<CaptureOutput, String> {
        if self.outputs.borrow().is_empty() {
            self.refresh_outputs();
            return Err("Loading capture displays…".to_string());
        }
        self.selected_output().ok_or_else(|| {
            "No capture display found. Is the DELIMA compositor capture daemon running?".to_string()
        })
    }

    fn refresh_outputs(self: &Rc<Self>) {
        if self.outputs_loading.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(recorder::list_outputs).await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.outputs_loading.set(false);
            match result {
                Ok(Ok(outputs)) => this.apply_outputs(outputs),
                Ok(Err(error)) => this.apply_outputs_error(&error),
                Err(_) => this.apply_outputs_error("The capture display query failed."),
            }
        });
    }

    fn apply_outputs(&self, outputs: Vec<CaptureOutput>) {
        let names: Vec<String> = outputs
            .iter()
            .map(|output| {
                if output.width > 0 && output.height > 0 {
                    format!("{} ({}x{})", output.name, output.width, output.height)
                } else {
                    output.name.clone()
                }
            })
            .collect();
        if names.is_empty() {
            *self.outputs.borrow_mut() = Vec::new();
            self.output_dropdown
                .set_model(Some(&StringList::new(&["No displays found"])));
            self.output_dropdown.set_selected(0);
            self.status_label
                .set_label("No displays reported by the capture daemon.");
            return;
        }
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let previous = self.selected_output().map(|output| output.name);
        *self.outputs.borrow_mut() = outputs;
        self.output_dropdown
            .set_model(Some(&StringList::new(&refs)));
        let selected = previous
            .and_then(|name| {
                self.outputs
                    .borrow()
                    .iter()
                    .position(|output| output.name == name)
            })
            .unwrap_or_else(|| {
                self.outputs
                    .borrow()
                    .iter()
                    .position(|output| output.primary)
                    .unwrap_or(0)
            });
        self.output_dropdown
            .set_selected(u32::try_from(selected).unwrap_or(0));
    }

    fn apply_outputs_error(&self, error: &str) {
        *self.outputs.borrow_mut() = Vec::new();
        self.output_dropdown
            .set_model(Some(&StringList::new(&["No displays found"])));
        self.output_dropdown.set_selected(0);
        self.status_label.set_label(error);
    }

    fn current_recording_options(&self, output: &str) -> RecordingOptions {
        RecordingOptions {
            target: RecordTarget::Full(output.to_string()),
            fps: self.selected_fps(),
            include_cursor: self.cursor_switch.is_active(),
            audio: self.selected_audio(),
            encoder: self.selected_encoder(),
        }
        .normalized()
    }

    fn poll_snapshot(&self) -> RecorderSnapshot {
        let local = self.local.snapshot();
        if local.recording || local.stopping || local.starting {
            return local;
        }
        let remote = self.remote_snapshot.borrow().clone();
        if remote.recording || remote.stopping || remote.starting {
            return remote;
        }
        local
    }

    fn poll_remote_snapshot(self: &Rc<Self>) {
        if self.remote_poll_in_flight.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(|| {
                if !recorder::recorder_service_reachable() {
                    return None;
                }
                recorder::remote_status().ok()
            })
            .await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.remote_poll_in_flight.set(false);
            match result {
                Ok(Some(snapshot)) => *this.remote_snapshot.borrow_mut() = snapshot,
                Ok(None) | Err(_) => *this.remote_snapshot.borrow_mut() = RecorderSnapshot::default(),
            }
            this.refresh_status();
        });
    }

    fn handle_primary(self: &Rc<Self>) {
        let snapshot = self.poll_snapshot();
        if self.mode.get() == Mode::Screenshot {
            self.take_screenshot(self.region_target.get());
            return;
        }
        if snapshot.starting || self.starting.get() {
            self.cancel_start();
            return;
        }
        if snapshot.recording {
            self.request_stop();
            return;
        }
        if snapshot.stopping {
            return;
        }
        self.save_preferences();
        let output = match self.ensure_output() {
            Ok(output) => output,
            Err(error) => {
                self.status_label.set_label(&error);
                return;
            }
        };
        let options = self.current_recording_options(&output.name);
        if self.region_target.get() {
            let weak = Rc::downgrade(self);
            let output_name = output.name;
            let include_cursor = options.include_cursor;
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    recorder::capture_single_frame(&output_name, include_cursor)
                })
                .await;
                let Some(this) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(Ok(frame)) => match CapturedScreenshot::from_rgba(
                        frame.width,
                        frame.height,
                        frame.pixels,
                    ) {
                        Ok(capture) => {
                            this.show_region_overlay(capture, OverlayAction::Record(options))
                        }
                        Err(error) => this.status_label.set_label(&error),
                    },
                    Ok(Err(error)) => this.status_label.set_label(&error),
                    Err(_) => this
                        .status_label
                        .set_label("The region capture failed before it started."),
                }
            });
        } else {
            self.start_recording(options);
        }
    }

    fn start_recording(self: &Rc<Self>, options: RecordingOptions) {
        self.save_preferences();
        if self.starting.get() {
            self.cancel_start();
            return;
        }
        let snapshot = self.poll_snapshot();
        if snapshot.recording || snapshot.stopping || snapshot.starting {
            self.status_label
                .set_label("A recording is already in progress.");
            return;
        }
        self.starting.set(true);
        self.cancel_requested.set(false);
        let generation = self.start_generation.get().wrapping_add(1);
        self.start_generation.set(generation);
        self.status_label.set_label("Starting recording…");
        self.update_primary_button();
        let weak = Rc::downgrade(self);
        let local = self.local.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                if recorder::recorder_service_reachable() {
                    recorder::remote_start(&options)
                } else {
                    local.start(options)
                }
            })
            .await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this.start_generation.get() != generation {
                return;
            }
            this.starting.set(false);
            if this.cancel_requested.replace(false) {
                this.status_label.set_label("Recording start cancelled.");
                this.refresh_status();
                return;
            }
            match result {
                Ok(Ok(path)) => {
                    this.status_label
                        .set_label(&format!("Recording started: {}", path.display()));
                    this.refresh_status();
                }
                Ok(Err(error)) => {
                    this.status_label
                        .set_label(&format!("Recording failed: {error}"));
                    this.refresh_status();
                }
                Err(_) => {
                    this.status_label
                        .set_label("Recording failed: the start task was interrupted.");
                    this.refresh_status();
                }
            }
        });
    }

    fn cancel_start(&self) {
        self.cancel_requested.set(true);
        self.status_label.set_label("Cancelling recording start…");
        self.start_generation
            .set(self.start_generation.get().wrapping_add(1));
        self.starting.set(false);
        self.local.cancel_start();
        let _ = std::thread::Builder::new()
            .name("delima-capture-cancel".to_string())
            .spawn(|| {
                let _ = recorder::send_recorder_command("CANCEL");
            });
        self.update_primary_button();
    }

    fn request_stop(&self) {
        if self.starting.get() || self.cancel_requested.get() {
            self.cancel_start();
            return;
        }
        let local = self.local.snapshot();
        if local.recording || local.stopping {
            if self.local.stop_async() {
                self.status_label.set_label("Stopping recording…");
                self.refresh_status();
            }
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("delima-capture-stop".to_string())
            .spawn(|| {
                if recorder::recorder_service_reachable() {
                    let _ = recorder::remote_stop();
                }
            });
        if spawned.is_ok() {
            self.status_label.set_label("Stopping recording…");
            self.refresh_status();
        }
    }

    fn take_screenshot(self: &Rc<Self>, region: bool) {
        let output = match self.ensure_output() {
            Ok(output) => output,
            Err(error) => {
                self.status_label.set_label(&error);
                return;
            }
        };
        let cursor = self.cursor_switch.is_active();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                recorder::capture_single_frame(&output.name, cursor)
            })
            .await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(Ok(frame)) => {
                    match CapturedScreenshot::from_rgba(frame.width, frame.height, frame.pixels) {
                        Ok(capture) => {
                            if region {
                                this.show_region_overlay(capture, OverlayAction::Screenshot);
                            } else {
                                this.finish_screenshot_capture(&capture, None);
                            }
                        }
                        Err(error) => this
                            .status_label
                            .set_label(&format!("Screenshot failed: {error}")),
                    }
                }
                Ok(Err(error)) => this
                    .status_label
                    .set_label(&format!("Screenshot failed: {error}")),
                Err(_) => this
                    .status_label
                    .set_label("Screenshot failed: the capture task was interrupted."),
            }
        });
    }

    fn finish_screenshot_capture(
        &self,
        capture: &CapturedScreenshot,
        rect: Option<(i32, i32, i32, i32)>,
    ) {
        let texture = match rect {
            Some(rect) => match capture.cropped_texture(rect) {
                Ok((texture, _, _)) => texture,
                Err(error) => {
                    self.status_label
                        .set_label(&format!("Screenshot failed: {error}"));
                    return;
                }
            },
            None => capture.texture.clone(),
        };
        let saved = screenshot::save_texture(&texture);
        screenshot::copy_texture(&texture);
        match saved {
            Ok(path) => {
                self.set_last_file(Some(path.clone()));
                self.status_label
                    .set_label(&format!("Screenshot saved and copied: {}", path.display()));
            }
            Err(error) => self
                .status_label
                .set_label(&format!("Screenshot failed: {error}")),
        }
    }

    fn show_region_overlay(self: &Rc<Self>, capture: CapturedScreenshot, action: OverlayAction) {
        self.close_region_overlay();
        let capture = Rc::new(capture);
        let weak = Rc::downgrade(self);
        let capture_on = capture.clone();
        let action_on = action.clone();
        let on_capture = move |choice: CaptureChoice| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.close_region_overlay();
            match action_on.clone() {
                OverlayAction::Screenshot => match choice {
                    CaptureChoice::Full => this.finish_screenshot_capture(&capture_on, None),
                    CaptureChoice::Region(rect) => {
                        this.finish_screenshot_capture(&capture_on, Some(rect));
                    }
                },
                OverlayAction::Record(options) => {
                    let output = options.target.output().to_string();
                    let target = match choice {
                        CaptureChoice::Full => RecordTarget::Full(output),
                        CaptureChoice::Region(rect) => RecordTarget::Region {
                            output,
                            x: rect.0,
                            y: rect.1,
                            width: rect.2.max(0) as u32,
                            height: rect.3.max(0) as u32,
                        },
                    };
                    let mut next = options;
                    next.target = target;
                    this.start_recording(next.normalized());
                }
            }
        };
        let weak_cancel = Rc::downgrade(self);
        let on_cancel = move || {
            if let Some(this) = weak_cancel.upgrade() {
                this.close_region_overlay();
            }
        };
        let overlay = CaptureOverlay::new(
            &capture.texture,
            capture.width,
            capture.height,
            on_capture,
            on_cancel,
        );

        let builder = Window::builder().decorated(false).title("Select Region");
        let overlay_window = match self.window.window().application() {
            Some(application) => builder.application(&application).build(),
            None => builder.build(),
        };
        overlay_window.set_child(Some(overlay.widget()));
        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_key = Rc::downgrade(self);
        key.connect_key_pressed(move |_, keyval, _, _| {
            let Some(this) = weak_key.upgrade() else {
                return gtk::glib::Propagation::Proceed;
            };
            this.handle_region_key(keyval)
        });
        overlay_window.add_controller(key);
        overlay_window.fullscreen();
        overlay_window.present();
        overlay.widget().grab_focus();
        *self.region_overlay.borrow_mut() = Some(RegionOverlayState {
            window: overlay_window,
            overlay,
        });
    }

    fn handle_region_key(&self, keyval: gtk::gdk::Key) -> gtk::glib::Propagation {
        match keyval {
            gtk::gdk::Key::Escape => {
                self.close_region_overlay();
                gtk::glib::Propagation::Stop
            }
            gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter => {
                if let Some(state) = self.region_overlay.borrow().as_ref() {
                    let _ = state.overlay.complete_current();
                }
                gtk::glib::Propagation::Stop
            }
            _ => gtk::glib::Propagation::Stop,
        }
    }

    fn close_region_overlay(&self) {
        if let Some(RegionOverlayState { window, overlay }) =
            self.region_overlay.borrow_mut().take()
        {
            window.set_child(None::<&gtk::Widget>);
            window.close();
            drop(overlay);
        }
    }

    fn set_last_file(&self, path: Option<PathBuf>) {
        *self.last_file.borrow_mut() = path.clone();
        match path {
            Some(path) => {
                let text = path.display().to_string();
                self.last_label.set_label(&text);
                self.last_label.set_tooltip_text(Some(&text));
                self.open_folder_button.set_sensitive(true);
                self.play_button.set_sensitive(true);
            }
            None => {
                self.last_label.set_label("No recordings yet");
                self.last_label.set_tooltip_text(None);
                self.open_folder_button.set_sensitive(false);
                self.play_button.set_sensitive(false);
            }
        }
    }

    fn refresh_status(&self) {
        let snapshot = self.poll_snapshot();
        if snapshot.recording {
            self.was_recording.set(true);
        } else if !snapshot.stopping && self.was_recording.replace(false) {
            if let Some(error) = &snapshot.last_error {
                self.status_label
                    .set_label(&format!("Recording failed: {error}"));
            } else if let Some(path) = &snapshot.last {
                self.status_label
                    .set_label(&format!("Recording saved: {}", path.display()));
            }
        }
        let last_changed = *self.last_snapshot_last.borrow() != snapshot.last;
        if last_changed {
            *self.last_snapshot_last.borrow_mut() = snapshot.last.clone();
            if snapshot.last.is_some() {
                self.set_last_file(snapshot.last.clone());
            }
        }
        self.refresh_primary_button(&snapshot);
    }

    fn update_primary_button(&self) {
        let snapshot = self.poll_snapshot();
        self.refresh_primary_button(&snapshot);
    }

    fn refresh_primary_button(&self, snapshot: &RecorderSnapshot) {
        match self.mode.get() {
            Mode::Record => {
                if self.starting.get() || snapshot.starting {
                    self.primary_button.set_label("Starting Recording…");
                    self.primary_button.set_sensitive(true);
                    self.primary_button
                        .set_tooltip_text(Some("Click to cancel recording startup"));
                    set_active_button(&self.primary_button, true);
                } else if snapshot.recording {
                    self.primary_button.set_label(&format!(
                        "Stop Recording ● {}",
                        recorder::format_rec_elapsed(snapshot.elapsed_secs)
                    ));
                    let details = match (&snapshot.backend, &snapshot.encoder) {
                        (Some(backend), Some(encoder)) => {
                            format!("{backend} / {encoder}")
                        }
                        _ => String::new(),
                    };
                    self.primary_button.set_tooltip_text(
                        (!details.is_empty()).then_some(details.as_str()),
                    );
                    self.primary_button.set_sensitive(true);
                    set_active_button(&self.primary_button, false);
                } else if snapshot.stopping {
                    self.primary_button.set_label("Stopping Recording…");
                    self.primary_button.set_sensitive(false);
                    set_active_button(&self.primary_button, true);
                } else {
                    self.primary_button.set_label("Start Recording");
                    self.primary_button.set_sensitive(true);
                    self.primary_button
                        .set_tooltip_text(Some("Start or stop recording (Super+Shift+R toggles)"));
                    set_active_button(&self.primary_button, true);
                }
            }
            Mode::Screenshot => {
                self.primary_button.set_label(if self.region_target.get() {
                    "Take Region Screenshot"
                } else {
                    "Take Screenshot"
                });
                self.primary_button.set_sensitive(true);
                set_active_button(&self.primary_button, true);
            }
        }
    }
}

fn set_active_button(button: &Button, active: bool) {
    if active {
        button.remove_css_class(style::SECONDARY);
        button.remove_css_class(style::DESTRUCTIVE);
        button.add_css_class(style::PRIMARY);
    } else {
        button.remove_css_class(style::PRIMARY);
        button.add_css_class(style::DESTRUCTIVE);
    }
}

fn setting_row(label_text: &str, control: &impl IsA<gtk::Widget>) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 10);
    row.set_valign(Align::Center);
    let label = Label::new(Some(label_text));
    label.set_hexpand(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.add_css_class("tupai-caption");
    row.append(&label);
    control.set_halign(Align::End);
    row.append(control);
    row
}

fn activate(application: &gtk::Application, _theme: &ThemeManager) {
    let existing = CONTROLLER.with(|slot| slot.borrow().clone());
    if let Some(controller) = existing {
        controller.window.window().present();
        return;
    }
    let controller = CaptureController::new(application);
    controller.wire(&Rc::downgrade(&controller));
    CONTROLLER.with(|slot| *slot.borrow_mut() = Some(controller.clone()));
    controller.window.window().present();
}

#[cfg(test)]
mod tests {
    use super::{
        APP_ID, DEFAULT_WINDOW_SIZE, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
    };

    #[test]
    fn compact_window_defaults_fit_the_reference_layout() {
        assert_eq!(DEFAULT_WINDOW_SIZE, (404, 541));
        assert!(MIN_WINDOW_WIDTH <= DEFAULT_WINDOW_SIZE.0);
        assert!(MIN_WINDOW_HEIGHT <= DEFAULT_WINDOW_SIZE.1);
    }

    #[test]
    fn capture_app_id_matches_its_desktop_entry() {
        assert!(delima_ipc::app_ids_match(APP_ID, "delima-capture"));
    }
}

fn main() -> glib::ExitCode {
    glib::set_prgname(Some("delima-capture"));
    glib::set_application_name(APP_NAME);
    let app = initialize_application();
    app.connect_activate(activate);
    // Hand GTK only the program name; keep the binary's own argument surface.
    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "delima-capture".to_string());
    app.application().run_with_args(&[program])
}
