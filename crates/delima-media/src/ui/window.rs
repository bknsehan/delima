//! The Media Player window: cinema stage, transport bar, queue sidebar and
//! MPRIS wiring.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gtk::gdk;
use gtk::glib;
use gtk::glib::Propagation;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, ContentFit, DropDown, EventControllerKey, EventControllerMotion,
    GestureClick, Image, Label, ListBox, ListBoxRow, Orientation, Overlay, Picture, PolicyType,
    PropagationPhase, Revealer, RevealerTransitionType, Scale, ScrolledWindow, SelectionMode,
    Stack,
};
use tupai::{ThemeManager, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode, TupaiWindow};

use crate::mpris_service::{
    Action, MprisService, MprisState, NO_TRACK_PATH, TrackInfo, track_path,
};
use crate::player::{
    PlaybackStatus, PlayerState, clamp_speed, clamp_volume, format_time_pair, format_timestamp,
    speed_from_index, speed_index,
};
use crate::playlist::{self, MEDIA_EXTENSIONS, Playlist, RepeatMode, track_title};

use super::install_style;

const CONTROLS_IDLE_TIMEOUT: Duration = Duration::from_millis(2500);
const TICK_INTERVAL: Duration = Duration::from_millis(120);
const SEEK_STEP_MS: i64 = 5_000;
const VOLUME_STEP: f64 = 0.05;

fn icon_button(icon_name: &str, tooltip: &str) -> Button {
    let button = Button::from_icon_name(icon_name);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.set_focus_on_click(false);
    button.add_css_class("media-tool");
    button.add_css_class(tupai::style::FLAT);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn session_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(1)
}

/// Whether the playback controls should stay visible.
///
/// Idle auto-hide applies in both windowed and fullscreen modes, but only
/// while video is actively playing. Paused, stopped, error, empty and
/// audio-only states always show the controls, as do active interactions and recent input.
fn controls_should_be_visible(
    playing: bool,
    has_video: bool,
    interacting: bool,
    elapsed: Duration,
) -> bool {
    !playing || !has_video || interacting || elapsed < CONTROLS_IDLE_TIMEOUT
}

/// Keep menus and held buttons or sliders usable even when the pointer stops.
fn controls_in_use(widget: &gtk::Widget) -> bool {
    if (widget.is::<gtk::Popover>() && widget.is_mapped())
        || widget.state_flags().contains(gtk::StateFlags::ACTIVE)
    {
        return true;
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if controls_in_use(&current) {
            return true;
        }
        child = current.next_sibling();
    }
    false
}

/// The main Media Player window.
pub struct MediaWindow {
    window: TupaiWindow,
    media_file: gtk::MediaFile,
    playlist: RefCell<Playlist>,
    player: RefCell<PlayerState>,

    stack: Stack,
    audio_title: Label,
    audio_subtitle: Label,
    audio_duration: Label,
    error_filename: Label,
    error_detail: Label,

    open_button: Button,
    empty_open_button: Button,
    play_button: Button,
    stop_button: Button,
    prev_button: Button,
    next_button: Button,
    shuffle_button: Button,
    repeat_button: Button,
    seek_scale: Scale,
    time_label: Label,
    volume_button: Button,
    volume_scale: Scale,
    speed_dropdown: DropDown,
    fullscreen_button: Button,

    queue_button: Button,
    queue_add_button: Button,
    queue_panel: GtkBox,
    queue_clear_button: Button,
    queue_list: ListBox,
    queue_count_label: Label,

    controls_revealer: Revealer,
    syncing: Cell<bool>,
    fullscreen: Cell<bool>,
    controls_motion: EventControllerMotion,
    cursor_hidden: Cell<bool>,
    last_activity: Cell<Instant>,
    tick_source: RefCell<Option<glib::SourceId>>,
    mpris: RefCell<Option<MprisService>>,
    closing: Cell<bool>,
    ended_handled: Cell<bool>,
}

impl MediaWindow {
    /// Builds the window, optionally loading `initial` paths immediately.
    pub fn new(
        application: &gtk::Application,
        _theme: &ThemeManager,
        initial: &[PathBuf],
    ) -> Rc<Self> {
        install_style();
        let window = TupaiWindow::new(application, crate::APP_NAME);
        window.window().add_css_class("media-window");
        window.window().set_default_size(1040, 680);
        window.window().set_size_request(640, 420);
        window.content().set_spacing(0);

        // Header: file/queue actions on the start side, fullscreen on the end.
        let open_button = icon_button("document-open-symbolic", "Open media files (Ctrl+O)");
        let queue_button = icon_button("view-list-symbolic", "Toggle queue (Q)");
        let fullscreen_button = icon_button("view-fullscreen-symbolic", "Fullscreen (F11)");
        let header_start = GtkBox::new(Orientation::Horizontal, 4);
        header_start.set_valign(Align::Center);
        header_start.append(&open_button);
        header_start.append(&queue_button);
        window.header().pack_start(&header_start);
        window.header().pack_end(&fullscreen_button);

        let media_file = gtk::MediaFile::new();
        media_file.set_loop(false);

        // Empty page.
        let empty_page = GtkBox::new(Orientation::Vertical, 12);
        empty_page.set_halign(Align::Center);
        empty_page.set_valign(Align::Center);
        empty_page.set_hexpand(true);
        empty_page.set_vexpand(true);
        empty_page.set_margin_top(24);
        empty_page.set_margin_bottom(100);
        empty_page.set_margin_start(24);
        empty_page.set_margin_end(24);
        let empty_icon = Image::from_icon_name("media-playback-start-symbolic");
        empty_icon.set_pixel_size(32);
        empty_icon.set_halign(Align::Center);
        empty_icon.add_css_class("media-empty-icon");
        let empty_title = Label::new(Some("No Media Loaded"));
        empty_title.add_css_class("media-empty-title");
        let empty_subtitle = Label::new(Some("Drop video or audio files here"));
        empty_subtitle.add_css_class("media-empty-subtitle");
        empty_subtitle.set_justify(gtk::Justification::Center);
        empty_subtitle.set_wrap(true);
        empty_subtitle.set_max_width_chars(48);
        let empty_open_button = Button::with_label("Open Media…");
        empty_open_button.add_css_class(tupai::style::PRIMARY);
        empty_open_button.set_halign(Align::Center);
        empty_open_button.set_tooltip_text(Some("Open media files (Ctrl+O)"));
        empty_page.append(&empty_icon);
        empty_page.append(&empty_title);
        empty_page.append(&empty_subtitle);
        empty_page.append(&empty_open_button);

        // Video page: aspect-preserving picture bound to the media stream.
        let video_page = GtkBox::new(Orientation::Vertical, 0);
        video_page.add_css_class("media-video-page");
        video_page.set_hexpand(true);
        video_page.set_vexpand(true);
        let picture = Picture::new();
        picture.set_paintable(Some(&media_file));
        picture.set_content_fit(ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        video_page.append(&picture);

        // Audio-only page: calm centered track card.
        let audio_page = GtkBox::new(Orientation::Vertical, 8);
        audio_page.set_margin_bottom(76);
        audio_page.add_css_class("media-audio-card");
        audio_page.set_halign(Align::Center);
        audio_page.set_valign(Align::Center);
        audio_page.set_hexpand(true);
        audio_page.set_vexpand(true);
        let album = GtkBox::new(Orientation::Horizontal, 4);
        album.add_css_class("media-album");
        album.set_halign(Align::Center);
        album.set_margin_bottom(6);
        for height in [10, 20, 36, 16, 44, 64, 38, 22, 50, 30, 14, 24, 10] {
            let bar = GtkBox::new(Orientation::Vertical, 0);
            bar.add_css_class("media-wave");
            bar.set_size_request(4, height);
            bar.set_valign(Align::Center);
            album.append(&bar);
        }
        let audio_title = Label::new(None);
        audio_title.add_css_class("media-audio-title");
        audio_title.set_justify(gtk::Justification::Center);
        audio_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        audio_title.set_max_width_chars(44);
        let audio_subtitle = Label::new(None);
        audio_subtitle.add_css_class("media-audio-subtitle");
        audio_subtitle.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        audio_subtitle.set_max_width_chars(48);
        let audio_duration = Label::new(Some("00:00"));
        audio_duration.add_css_class("media-audio-duration");
        audio_duration.set_halign(Align::Center);
        audio_page.append(&album);
        audio_page.append(&audio_title);
        audio_page.append(&audio_subtitle);
        audio_page.append(&audio_duration);

        // Decode-error page.
        let error_page = GtkBox::new(Orientation::Vertical, 10);
        error_page.set_halign(Align::Center);
        error_page.set_valign(Align::Center);
        error_page.set_hexpand(true);
        error_page.set_vexpand(true);
        error_page.set_margin_top(24);
        error_page.set_margin_bottom(24);
        error_page.set_margin_start(24);
        error_page.set_margin_end(24);
        let error_icon = Image::from_icon_name("dialog-error-symbolic");
        error_icon.set_pixel_size(64);
        error_icon.add_css_class("media-error-icon");
        let error_title = Label::new(Some("Cannot Play File"));
        error_title.add_css_class("media-error-title");
        let error_filename = Label::new(None);
        error_filename.add_css_class("media-error-file");
        error_filename.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        error_filename.set_max_width_chars(48);
        let error_detail = Label::new(None);
        error_detail.add_css_class("media-error-detail");
        error_detail.set_wrap(true);
        error_detail.set_justify(gtk::Justification::Center);
        error_detail.set_max_width_chars(52);
        error_page.append(&error_icon);
        error_page.append(&error_title);
        error_page.append(&error_filename);
        error_page.append(&error_detail);

        let stack = Stack::new();
        stack.add_css_class("media-stage");
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.add_named(&empty_page, Some("empty"));
        stack.add_named(&video_page, Some("video"));
        stack.add_named(&audio_page, Some("audio"));
        stack.add_named(&error_page, Some("error"));
        stack.set_visible_child_name("empty");

        // Transport controls overlaid at the bottom of the stage.
        let prev_button = icon_button("media-skip-backward-symbolic", "Previous track (P)");
        let play_button = Button::from_icon_name("media-playback-start-symbolic");
        play_button.set_tooltip_text(Some("Play (Space)"));
        play_button.set_valign(Align::Center);
        play_button.set_focus_on_click(false);
        play_button.add_css_class("media-play-button");
        play_button.update_property(&[gtk::accessible::Property::Label("Play (Space)")]);
        let stop_button = icon_button("media-playback-stop-symbolic", "Stop");
        let next_button = icon_button("media-skip-forward-symbolic", "Next track (N)");
        let shuffle_button = icon_button("media-playlist-shuffle-symbolic", "Shuffle: Off");
        let repeat_button = icon_button("media-playlist-repeat-symbolic", "Repeat: Off");

        let transport_start = GtkBox::new(Orientation::Horizontal, 2);
        transport_start.set_valign(Align::Center);
        transport_start.append(&prev_button);
        transport_start.append(&play_button);
        transport_start.append(&stop_button);
        transport_start.append(&next_button);
        transport_start.append(&shuffle_button);
        transport_start.append(&repeat_button);

        let speed_dropdown = DropDown::from_strings(&["0.5x", "1x", "1.25x", "1.5x", "2x"]);
        speed_dropdown.set_selected(1);
        speed_dropdown.set_valign(Align::Center);
        speed_dropdown.set_tooltip_text(Some("Playback speed"));
        speed_dropdown.add_css_class("media-speed");

        let volume_button = icon_button("audio-volume-high-symbolic", "Mute (M)");
        let volume_scale = Scale::with_range(Orientation::Horizontal, 0.0, 1.0, 0.05);
        volume_scale.set_draw_value(false);
        volume_scale.set_digits(2);
        volume_scale.set_size_request(64, -1);
        volume_scale.set_valign(Align::Center);
        volume_scale.set_value(1.0);
        volume_scale.set_tooltip_text(Some("Volume"));
        volume_scale.add_css_class("media-slider");

        let transport_end = GtkBox::new(Orientation::Horizontal, 3);
        transport_end.set_valign(Align::Center);
        transport_end.append(&speed_dropdown);
        transport_end.append(&volume_button);
        transport_end.append(&volume_scale);

        let spacer = GtkBox::new(Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let transport_row = GtkBox::new(Orientation::Horizontal, 2);
        transport_row.set_valign(Align::Center);
        transport_row.append(&transport_start);
        transport_row.append(&spacer);
        transport_row.append(&transport_end);

        let seek_scale = Scale::with_range(Orientation::Horizontal, 0.0, 1.0, 1.0);
        seek_scale.set_draw_value(false);
        seek_scale.set_digits(0);
        seek_scale.set_hexpand(true);
        seek_scale.set_valign(Align::Center);
        seek_scale.set_tooltip_text(Some("Seek"));
        seek_scale.add_css_class("media-slider");
        let time_label = Label::new(Some("00:00 / 00:00"));
        time_label.add_css_class("media-time");
        time_label.set_valign(Align::Center);
        time_label.set_halign(Align::End);
        let progress_row = GtkBox::new(Orientation::Horizontal, 10);
        progress_row.set_valign(Align::Center);
        progress_row.append(&seek_scale);
        progress_row.append(&time_label);

        let transport_box = GtkBox::new(Orientation::Vertical, 2);
        transport_box.add_css_class("media-transport");
        transport_box.append(&progress_row);
        transport_box.append(&transport_row);

        let controls_revealer = Revealer::new();
        controls_revealer.set_transition_type(RevealerTransitionType::SlideUp);
        controls_revealer.set_transition_duration(160);
        controls_revealer.set_reveal_child(true);
        controls_revealer.set_halign(Align::Fill);
        controls_revealer.set_valign(Align::End);
        controls_revealer.set_hexpand(true);
        controls_revealer.set_child(Some(&transport_box));

        let stage_overlay = Overlay::new();
        stage_overlay.set_child(Some(&stack));
        stage_overlay.add_overlay(&controls_revealer);
        stage_overlay.set_measure_overlay(&controls_revealer, true);
        stage_overlay.set_hexpand(true);
        stage_overlay.set_vexpand(true);

        // Collapsible queue sidebar.
        let queue_panel = GtkBox::new(Orientation::Vertical, 0);
        queue_panel.add_css_class("media-queue-panel");
        queue_panel.set_size_request(272, -1);
        // Do not inherit hexpand from the list or header. Only the stage
        // should receive extra width, including the entire collapsed panel.
        queue_panel.set_hexpand(false);
        queue_panel.set_visible(false);
        queue_panel.set_vexpand(true);
        let queue_header = GtkBox::new(Orientation::Horizontal, 8);
        queue_header.add_css_class("media-queue-header");
        let queue_heading = Label::new(Some("Queue"));
        queue_heading.add_css_class("media-queue-heading");
        let queue_count_label = Label::new(Some("0 tracks"));
        queue_count_label.add_css_class("media-queue-count");
        queue_count_label.set_hexpand(true);
        queue_count_label.set_halign(Align::End);
        queue_header.append(&queue_heading);
        queue_header.append(&queue_count_label);
        let queue_clear_button = Button::with_label("Clear");
        queue_clear_button.add_css_class(tupai::style::FLAT);
        queue_clear_button.set_tooltip_text(Some("Clear queue"));
        queue_header.append(&queue_clear_button);
        let queue_list = ListBox::new();
        queue_list.add_css_class("media-queue-list");
        queue_list.set_selection_mode(SelectionMode::None);
        queue_list.set_activate_on_single_click(true);
        let queue_scroller = ScrolledWindow::new();
        queue_scroller.set_policy(PolicyType::External, PolicyType::Automatic);
        queue_scroller.set_vexpand(true);
        queue_scroller.set_child(Some(&queue_list));
        let queue_add_button = Button::with_label("Add Files…");
        queue_add_button.set_hexpand(true);
        queue_add_button.add_css_class(tupai::style::PRIMARY);
        queue_add_button.set_tooltip_text(Some("Add media files to the queue"));
        let queue_footer = GtkBox::new(Orientation::Horizontal, 0);
        queue_footer.add_css_class("media-queue-footer");
        queue_footer.append(&queue_add_button);
        queue_panel.append(&queue_header);
        queue_panel.append(&queue_scroller);
        queue_panel.append(&queue_footer);

        let body = GtkBox::new(Orientation::Horizontal, 0);
        body.set_hexpand(true);
        body.set_vexpand(true);
        body.append(&stage_overlay);
        body.append(&queue_panel);
        window.content().append(&body);

        let window = Rc::new(Self {
            window,
            media_file,
            playlist: RefCell::new(Playlist::with_seed(session_seed())),
            player: RefCell::new(PlayerState::new()),
            stack,
            audio_title,
            audio_subtitle,
            audio_duration,
            error_filename,
            error_detail,
            open_button,
            empty_open_button,
            play_button,
            stop_button,
            prev_button,
            next_button,
            shuffle_button,
            repeat_button,
            seek_scale,
            time_label,
            volume_button,
            volume_scale,
            speed_dropdown,
            fullscreen_button,
            queue_button,
            queue_add_button,
            queue_panel,
            queue_clear_button,
            queue_list,
            queue_count_label,
            controls_revealer,
            syncing: Cell::new(false),
            fullscreen: Cell::new(false),
            controls_motion: EventControllerMotion::new(),
            cursor_hidden: Cell::new(false),
            last_activity: Cell::new(Instant::now()),
            tick_source: RefCell::new(None),
            mpris: RefCell::new(None),
            closing: Cell::new(false),
            ended_handled: Cell::new(false),
        });

        window.install_handlers();
        window.start_tick();

        let weak = Rc::downgrade(&window);
        let service = MprisService::start(move |action| {
            if let Some(window) = weak.upgrade() {
                window.handle_mpris_action(action);
            }
        });
        *window.mpris.borrow_mut() = service;

        window.update_transport_buttons();
        window.update_audio_card();
        window.update_stage_page();
        window.update_progress_ui();
        window.rebuild_queue();
        window.sync_mpris(true);

        if !initial.is_empty() {
            window.add_media_paths(initial.to_vec(), false);
        }
        window
    }

    /// The underlying Tupai window.
    pub fn window(&self) -> &TupaiWindow {
        &self.window
    }

    /// Number of tracks currently queued.
    #[must_use]
    pub fn playlist_len(&self) -> usize {
        self.playlist.borrow().len()
    }

    /// Path of the selected track, if any.
    #[must_use]
    pub fn current_path(&self) -> Option<PathBuf> {
        self.playlist.borrow().current_path().map(PathBuf::from)
    }

    /// Name of the visible stage page (`empty`, `video`, `audio`, `error`).
    #[must_use]
    pub fn stage_name(&self) -> Option<String> {
        self.stack.visible_child_name().map(|name| name.to_string())
    }

    fn install_handlers(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.play_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.toggle_play_pause();
            }
        });
        let weak = Rc::downgrade(self);
        self.stop_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.stop();
            }
        });
        let weak = Rc::downgrade(self);
        self.prev_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.previous_track();
            }
        });
        let weak = Rc::downgrade(self);
        self.next_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.next_track();
            }
        });
        let weak = Rc::downgrade(self);
        self.shuffle_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.toggle_shuffle();
            }
        });
        let weak = Rc::downgrade(self);
        self.repeat_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.cycle_repeat();
            }
        });
        let weak = Rc::downgrade(self);
        self.volume_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.toggle_mute();
            }
        });
        let weak = Rc::downgrade(self);
        self.fullscreen_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.toggle_fullscreen();
            }
        });
        let weak = Rc::downgrade(self);
        self.queue_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.toggle_queue();
            }
        });
        for button in [
            &self.open_button,
            &self.empty_open_button,
            &self.queue_add_button,
        ] {
            let weak = Rc::downgrade(self);
            let button = button.clone();
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_files();
                }
            });
        }

        let weak = Rc::downgrade(self);
        self.seek_scale.connect_value_changed(move |scale| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.syncing.get() {
                return;
            }
            if window.player.borrow().duration_ms() <= 0 {
                return;
            }
            window.seek_to_ms(scale.value().round() as i64, true);
        });
        let weak = Rc::downgrade(self);
        self.volume_scale.connect_value_changed(move |scale| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.syncing.get() {
                return;
            }
            window.set_volume(scale.value());
        });
        let weak = Rc::downgrade(self);
        self.speed_dropdown
            .connect_selected_notify(move |dropdown| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing.get() {
                    return;
                }
                window.set_speed(speed_from_index(dropdown.selected() as usize));
            });
        let weak = Rc::downgrade(self);
        self.queue_clear_button.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.playlist.borrow_mut().clear();
                window.load_current(false);
            }
        });

        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            let (Some(window), Ok(files)) = (weak.upgrade(), value.get::<gdk::FileList>()) else {
                return false;
            };
            let paths: Vec<_> = files
                .files()
                .iter()
                .filter_map(|file| file.path())
                .filter(|path| path.is_dir() || playlist::is_media_path(path))
                .collect();
            if paths.is_empty() {
                return false;
            }
            window.add_media_paths(paths, false);
            true
        });
        self.stack.add_controller(drop);

        let weak = Rc::downgrade(self);
        self.queue_list.connect_row_activated(move |_, row| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let index = row.index();
            if index >= 0 {
                window.play_index(index as usize);
            }
        });

        let weak = Rc::downgrade(self);
        self.media_file.connect_prepared_notify(move |_| {
            if let Some(window) = weak.upgrade() {
                window.on_prepared();
            }
        });
        let weak = Rc::downgrade(self);
        self.media_file.connect_has_video_notify(move |_| {
            if let Some(window) = weak.upgrade() {
                window.on_stream_properties();
            }
        });
        let weak = Rc::downgrade(self);
        self.media_file.connect_seekable_notify(move |_| {
            if let Some(window) = weak.upgrade() {
                window.on_stream_properties();
            }
        });
        let weak = Rc::downgrade(self);
        self.media_file.connect_duration_notify(move |_| {
            if let Some(window) = weak.upgrade() {
                window.on_duration();
            }
        });
        let weak = Rc::downgrade(self);
        self.media_file.connect_playing_notify(move |_| {
            if let Some(window) = weak.upgrade() {
                window.on_playing();
            }
        });
        let weak = Rc::downgrade(self);
        self.media_file.connect_ended_notify(move |_| {
            if let Some(window) = weak.upgrade() {
                window.on_ended();
            }
        });
        let weak = Rc::downgrade(self);
        self.media_file.connect_error_notify(move |_| {
            if let Some(window) = weak.upgrade() {
                window.on_error();
            }
        });

        let weak = Rc::downgrade(self);
        self.stack.add_controller({
            let click = GestureClick::new();
            click.set_button(gdk::BUTTON_PRIMARY);
            click.connect_pressed(move |_, n_press, _, _| {
                if n_press == 2
                    && let Some(window) = weak.upgrade()
                {
                    window.toggle_fullscreen();
                }
            });
            click
        });

        let weak = Rc::downgrade(self);
        let keys = EventControllerKey::new();
        keys.set_propagation_phase(PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, keyval, _, state| match weak.upgrade() {
            Some(window) => window.handle_key(keyval, state),
            None => Propagation::Proceed,
        });
        self.window.window().add_controller(keys);

        let weak = Rc::downgrade(self);
        let motion = EventControllerMotion::new();
        motion.set_propagation_phase(PropagationPhase::Capture);
        // GTK can re-pick the pointer as video frames and controls redraw.
        // Only a position change should restart the inactivity timer.
        let last_position = Cell::new(None);
        motion.connect_motion(move |_, x, y| {
            if last_position.replace(Some((x, y))) != Some((x, y))
                && let Some(window) = weak.upgrade()
            {
                window.touch_activity();
            }
        });
        self.window.window().add_controller(motion);
        self.controls_revealer
            .add_controller(self.controls_motion.clone());

        let weak = Rc::downgrade(self);
        self.window.window().connect_close_request(move |_| {
            if let Some(window) = weak.upgrade() {
                window.shutdown();
            }
            Propagation::Proceed
        });
    }

    fn start_tick(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local(TICK_INTERVAL, move || match weak.upgrade() {
            Some(window) => {
                window.tick();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        *self.tick_source.borrow_mut() = Some(id);
    }

    /// Removes timers and releases the D-Bus service; called on close.
    pub fn shutdown(&self) {
        if self.closing.replace(true) {
            return;
        }
        if let Some(id) = self.tick_source.borrow_mut().take() {
            id.remove();
        }
        self.media_file.pause();
        self.media_file.clear();
        self.mpris.borrow_mut().take();
    }

    /// Opens files or directories: adds them to the queue and starts the first
    /// newly added track (or the first track when the queue was empty).
    pub fn open_paths(self: &Rc<Self>, paths: &[PathBuf]) {
        self.add_media_paths(paths.to_vec(), true);
    }

    fn add_media_paths(self: &Rc<Self>, paths: Vec<PathBuf>, play_first_new: bool) {
        let expanded = playlist::expand_inputs(&paths);
        if expanded.is_empty() {
            return;
        }
        let mut started = false;
        {
            let mut queue = self.playlist.borrow_mut();
            let before = queue.len();
            let added = queue.add_paths(expanded);
            if added > 0 {
                let should_play = play_first_new || queue.current_index().is_none();
                if should_play {
                    let target = if play_first_new { before } else { 0 };
                    started = queue.set_current(target).is_some();
                }
            }
        }
        self.rebuild_queue();
        if started {
            self.load_current(true);
        } else {
            self.update_transport_buttons();
            self.sync_mpris(true);
        }
    }

    fn play_index(self: &Rc<Self>, index: usize) {
        let selected = self.playlist.borrow_mut().play_index(index).is_some();
        if selected {
            self.load_current(true);
        }
    }

    fn load_current(self: &Rc<Self>, autoplay: bool) {
        let path = self.playlist.borrow().current_path().map(PathBuf::from);
        let Some(path) = path else {
            self.ended_handled.set(true);
            self.media_file.pause();
            self.media_file.clear();
            self.player.borrow_mut().begin_track();
            self.update_audio_card();
            self.update_stage_page();
            self.update_progress_ui();
            self.update_transport_buttons();
            self.rebuild_queue();
            self.sync_mpris(true);
            return;
        };

        // Suppress any stale `ended` state from the previous stream until the
        // new file is prepared.
        self.ended_handled.set(true);
        {
            let mut player = self.player.borrow_mut();
            player.begin_track();
            if autoplay {
                player.play();
            } else {
                player.pause();
            }
        }
        self.media_file.set_filename(Some(&path));
        self.apply_stream_settings();
        if autoplay {
            self.media_file.play();
        } else {
            self.media_file.pause();
        }
        self.update_audio_card();
        self.update_stage_page();
        self.update_progress_ui();
        self.update_transport_buttons();
        self.rebuild_queue();
        self.sync_mpris(true);
    }

    fn apply_stream_settings(&self) {
        if !self.media_file.is_prepared() {
            return;
        }
        let (volume, muted) = {
            let player = self.player.borrow();
            (player.volume(), player.muted())
        };
        self.media_file.set_loop(false);
        self.media_file.set_volume(volume);
        self.media_file.set_muted(muted);
    }

    fn update_audio_card(&self) {
        let (title, subtitle) = {
            let queue = self.playlist.borrow();
            match queue.current_path() {
                Some(path) => (
                    track_title(path),
                    [
                        path.extension()
                            .map(|ext| ext.to_string_lossy().to_uppercase()),
                        path.parent()
                            .and_then(|dir| dir.file_name())
                            .map(|name| name.to_string_lossy().into_owned()),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("  ·  "),
                ),
                None => ("No Media Loaded".to_string(), String::new()),
            }
        };
        self.audio_title.set_text(&title);
        self.audio_subtitle.set_text(&subtitle);
        let duration = self.player.borrow().duration_ms();
        self.audio_duration.set_text(&format_timestamp(duration));
    }

    fn remove_track(self: &Rc<Self>, index: usize) {
        let replacing = {
            let mut queue = self.playlist.borrow_mut();
            let replacing = queue.current_index() == Some(index);
            queue.remove(index);
            replacing
        };
        if replacing {
            let playing = self.player.borrow().status() == PlaybackStatus::Playing;
            self.load_current(playing);
        } else {
            self.rebuild_queue();
            self.update_transport_buttons();
            self.sync_mpris(true);
        }
    }

    fn rebuild_queue(self: &Rc<Self>) {
        while let Some(child) = self.queue_list.first_child() {
            self.queue_list.remove(&child);
        }
        let (paths, current) = {
            let queue = self.playlist.borrow();
            (queue.paths().to_vec(), queue.current_index())
        };
        self.queue_count_label.set_text(&format!(
            "{} {}",
            paths.len(),
            if paths.len() == 1 { "track" } else { "tracks" }
        ));
        self.queue_clear_button.set_sensitive(!paths.is_empty());
        if paths.is_empty() {
            let label = Label::new(Some("Queue is empty"));
            label.add_css_class("media-queue-empty");
            let row = ListBoxRow::new();
            row.set_activatable(false);
            row.set_selectable(false);
            row.set_child(Some(&label));
            self.queue_list.append(&row);
            return;
        }
        for (index, path) in paths.iter().enumerate() {
            let row = ListBoxRow::new();
            row.add_css_class("media-queue-row");
            if Some(index) == current {
                row.add_css_class("media-queue-row-active");
            }
            let content = GtkBox::new(Orientation::Horizontal, 8);
            content.set_valign(Align::Center);
            let number = Label::new(Some(&format!("{:02}", index + 1)));
            number.add_css_class("media-queue-row-index");
            number.set_valign(Align::Center);
            let title = Label::new(Some(&playlist::track_title(path)));
            title.add_css_class("media-queue-row-title");
            title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            title.set_hexpand(true);
            title.set_halign(Align::Start);
            content.append(&number);
            content.append(&title);
            let remove = icon_button("window-close-symbolic", "Remove from queue");
            remove.add_css_class("media-remove");
            let weak = Rc::downgrade(self);
            remove.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.remove_track(index);
                }
            });
            content.append(&remove);
            row.set_child(Some(&content));
            row.set_tooltip_text(Some(&path.display().to_string()));
            self.queue_list.append(&row);
        }
    }

    fn update_stage_page(&self) {
        let page = {
            let player = self.player.borrow();
            let queue = self.playlist.borrow();
            if player.error().is_some() {
                "error"
            } else if queue.current_index().is_none() {
                "empty"
            } else if player.has_video() && self.media_file.is_prepared() {
                "video"
            } else {
                "audio"
            }
        };
        if self.stack.visible_child_name().as_deref() != Some(page) {
            self.stack.set_visible_child_name(page);
        }
    }

    fn update_progress_ui(&self) {
        let (position, duration, seekable) = {
            let player = self.player.borrow();
            (
                player.position_ms(),
                player.duration_ms(),
                player.seekable() && player.duration_ms() > 0,
            )
        };
        let upper = duration.max(1) as f64;
        let target = position.clamp(0, duration.max(1) as i64) as f64;
        self.syncing.set(true);
        self.time_label
            .set_text(&format_time_pair(position, duration));
        if (self.seek_scale.adjustment().upper() - upper).abs() > 0.5 {
            self.seek_scale.set_range(0.0, upper);
        }
        if (self.seek_scale.value() - target).abs() > 0.5 {
            self.seek_scale.set_value(target);
        }
        self.syncing.set(false);
        self.seek_scale.set_sensitive(seekable);
        self.audio_duration.set_text(&format_timestamp(duration));
    }

    fn update_transport_buttons(&self) {
        let (status, has_error, muted, volume) = {
            let player = self.player.borrow();
            (
                player.status(),
                player.error().is_some(),
                player.muted(),
                player.volume(),
            )
        };
        let (empty, can_prev, can_next, shuffle, repeat) = {
            let queue = self.playlist.borrow();
            (
                queue.is_empty(),
                queue.can_go_previous(),
                queue.can_go_next(),
                queue.shuffle(),
                queue.repeat(),
            )
        };
        if status == PlaybackStatus::Playing && !has_error {
            self.play_button
                .set_icon_name("media-playback-pause-symbolic");
            self.play_button.set_tooltip_text(Some("Pause (Space)"));
        } else {
            self.play_button
                .set_icon_name("media-playback-start-symbolic");
            self.play_button.set_tooltip_text(Some(if has_error {
                "Retry (Space)"
            } else {
                "Play (Space)"
            }));
        }
        self.play_button.set_sensitive(!empty);
        self.prev_button.set_sensitive(can_prev);
        self.next_button.set_sensitive(can_next);
        self.stop_button
            .set_sensitive(!empty && status != PlaybackStatus::Stopped);
        self.shuffle_button.set_sensitive(!empty);
        self.repeat_button.set_sensitive(!empty);
        if shuffle {
            self.shuffle_button.add_css_class("media-tool-active");
        } else {
            self.shuffle_button.remove_css_class("media-tool-active");
        }
        self.shuffle_button.set_tooltip_text(Some(if shuffle {
            "Shuffle: On"
        } else {
            "Shuffle: Off"
        }));
        if repeat != RepeatMode::Off {
            self.repeat_button.add_css_class("media-tool-active");
        } else {
            self.repeat_button.remove_css_class("media-tool-active");
        }
        self.repeat_button
            .set_tooltip_text(Some(&format!("Repeat: {}", repeat.label())));
        let volume_icon = if muted || volume <= 0.001 {
            "audio-volume-muted-symbolic"
        } else if volume < 0.34 {
            "audio-volume-low-symbolic"
        } else if volume < 0.67 {
            "audio-volume-medium-symbolic"
        } else {
            "audio-volume-high-symbolic"
        };
        self.volume_button.set_icon_name(volume_icon);
        self.volume_button
            .set_tooltip_text(Some(if muted { "Unmute (M)" } else { "Mute (M)" }));
    }

    fn sync_mpris(&self, emit: bool) {
        let state = {
            let queue = self.playlist.borrow();
            let player = self.player.borrow();
            let track = match queue.current_index() {
                Some(index) => {
                    let title = queue.current_path().map(track_title).unwrap_or_default();
                    TrackInfo::for_track(index, title, player.duration_ms().max(0) * 1000)
                }
                None => TrackInfo::no_track(),
            };
            MprisState::from_playback(&queue, &player, track)
        };
        if let Some(service) = self.mpris.borrow().as_ref() {
            if emit {
                service.update(state);
            } else {
                service.update_position(state.position_us);
            }
        }
    }

    fn on_prepared(&self) {
        if self.closing.get() {
            return;
        }
        let (has_video, duration_ms, seekable) = {
            let stream = &self.media_file;
            (
                stream.has_video(),
                (stream.duration() / 1000).max(0),
                stream.is_seekable(),
            )
        };
        self.player
            .borrow_mut()
            .prepared(has_video, seekable, duration_ms);
        if !self.media_file.is_ended() {
            self.ended_handled.set(false);
        }
        self.apply_stream_settings();
        self.update_stage_page();
        self.update_progress_ui();
        self.update_transport_buttons();
        self.update_auto_hide_controls();
        self.sync_mpris(true);
    }

    fn on_stream_properties(&self) {
        if self.closing.get() {
            return;
        }
        let (has_video, seekable) = (self.media_file.has_video(), self.media_file.is_seekable());
        self.player
            .borrow_mut()
            .set_stream_properties(has_video, seekable);
        self.update_stage_page();
        self.update_progress_ui();
        self.update_auto_hide_controls();
        self.sync_mpris(true);
    }

    fn on_duration(&self) {
        if self.closing.get() {
            return;
        }
        let duration_ms = (self.media_file.duration() / 1000).max(0);
        if duration_ms > 0 {
            self.player.borrow_mut().set_duration(duration_ms);
        }
        self.update_progress_ui();
        self.update_transport_buttons();
        self.sync_mpris(true);
    }

    fn on_playing(self: &Rc<Self>) {
        if self.closing.get() {
            return;
        }
        let stream = &self.media_file;
        if stream.is_ended() {
            self.on_ended();
            return;
        }
        if stream.error().is_some() || !stream.is_prepared() {
            return;
        }
        let playing = stream.is_playing();
        let changed = {
            let mut player = self.player.borrow_mut();
            if player.error().is_some() {
                return;
            }
            let before = player.status();
            if playing {
                if before != PlaybackStatus::Playing {
                    player.play();
                }
            } else if before == PlaybackStatus::Playing {
                player.pause();
            }
            player.status() != before
        };
        if changed {
            self.update_stage_page();
            self.update_transport_buttons();
            self.update_auto_hide_controls();
            self.sync_mpris(true);
        }
    }

    fn on_ended(self: &Rc<Self>) {
        if self.closing.get()
            || self.ended_handled.get()
            || !self.media_file.is_ended()
            || self.media_file.file().is_none()
        {
            return;
        }
        if self.player.borrow().error().is_some() || self.media_file.error().is_some() {
            return;
        }
        self.ended_handled.set(true);
        let next = self.playlist.borrow_mut().advance_after_ended();
        match next {
            Some(_) => self.load_current(true),
            None => {
                self.player.borrow_mut().stop();
                self.media_file.pause();
                self.update_progress_ui();
                self.update_transport_buttons();
                self.sync_mpris(true);
            }
        }
    }

    fn on_error(&self) {
        if self.closing.get() {
            return;
        }
        let Some(error) = self.media_file.error() else {
            return;
        };
        let message = error.message().to_string();
        let filename = {
            let queue = self.playlist.borrow();
            queue
                .current_path()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Unknown track".to_string())
        };
        self.player.borrow_mut().fail(message.clone());
        self.error_filename.set_text(&filename);
        self.error_detail.set_text(&message);
        self.update_stage_page();
        self.update_progress_ui();
        self.update_transport_buttons();
        self.update_auto_hide_controls();
        self.sync_mpris(true);
    }

    fn tick(self: &Rc<Self>) {
        if self.closing.get() {
            return;
        }
        self.update_auto_hide_controls();
        let stream = &self.media_file;
        if stream.is_ended() {
            self.on_ended();
        } else if stream.is_prepared() {
            self.ended_handled.set(false);
        }
        if stream.error().is_some() {
            return;
        }
        let is_seeking = stream.is_seeking();
        let timestamp_ms = (stream.timestamp() / 1000).max(0);
        let duration_ms = (stream.duration() / 1000).max(0);
        let seekable = stream.is_seekable();
        let has_video = stream.has_video();
        let ended = stream.is_ended();
        let duration_changed = {
            let mut player = self.player.borrow_mut();
            let before = player.duration_ms();
            if player.error().is_none() && !ended {
                if duration_ms > 0 {
                    player.set_duration(duration_ms);
                }
                if !is_seeking {
                    player.set_position(timestamp_ms);
                }
                player.set_stream_properties(has_video, seekable);
            }
            player.duration_ms() != before
        };
        self.update_progress_ui();
        if duration_changed {
            self.sync_mpris(true);
        } else {
            let position_us = self.player.borrow().position_ms().max(0) * 1000;
            if let Some(service) = self.mpris.borrow().as_ref() {
                service.update_position(position_us);
            }
        }
    }

    fn touch_activity(&self) {
        self.last_activity.set(Instant::now());
        if !self.controls_revealer.reveals_child() {
            self.controls_revealer.set_reveal_child(true);
        }
        self.update_auto_hide_controls();
    }

    fn update_auto_hide_controls(&self) {
        let (playing, has_video) = {
            let player = self.player.borrow();
            (
                player.status() == PlaybackStatus::Playing,
                player.has_video(),
            )
        };
        let elapsed = self.last_activity.get().elapsed();
        let fullscreen = self.fullscreen.get() || self.window.window().is_fullscreen();
        let interacting = (!fullscreen && self.controls_motion.contains_pointer())
            || (elapsed >= CONTROLS_IDLE_TIMEOUT
                && controls_in_use(self.controls_revealer.upcast_ref()));
        let visible = controls_should_be_visible(playing, has_video, interacting, elapsed);
        if self.controls_revealer.reveals_child() != visible {
            self.controls_revealer.set_reveal_child(visible);
        }
        if self.controls_revealer.can_target() != visible {
            self.controls_revealer.set_can_target(visible);
        }
        let hide_cursor = !visible && playing && has_video;
        if self.cursor_hidden.replace(hide_cursor) != hide_cursor {
            self.stack
                .set_cursor_from_name(if hide_cursor { Some("none") } else { None });
        }
    }

    /// Shows or hides the queue sidebar.
    pub fn set_queue_visible(&self, visible: bool) {
        self.queue_panel.set_visible(visible);
        if visible {
            self.queue_button.add_css_class("media-tool-active");
        } else {
            self.queue_button.remove_css_class("media-tool-active");
        }
    }

    fn toggle_queue(&self) {
        self.set_queue_visible(!self.queue_panel.get_visible());
    }

    fn toggle_fullscreen(&self) {
        let fullscreen = !self.fullscreen.get();
        self.fullscreen.set(fullscreen);
        if fullscreen {
            self.window.window().fullscreen();
            self.window.set_chrome_visible(false);
            self.set_queue_visible(false);
            self.fullscreen_button
                .set_icon_name("view-restore-symbolic");
            self.fullscreen_button
                .set_tooltip_text(Some("Exit fullscreen (F11)"));
            self.touch_activity();
        } else {
            self.window.window().unfullscreen();
            self.window.set_chrome_visible(true);
            self.touch_activity();
            self.fullscreen_button
                .set_icon_name("view-fullscreen-symbolic");
            self.fullscreen_button
                .set_tooltip_text(Some("Fullscreen (F11)"));
        }
        self.update_auto_hide_controls();
    }

    fn handle_key(self: &Rc<Self>, keyval: gdk::Key, state: gdk::ModifierType) -> Propagation {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        if ctrl && (keyval == gdk::Key::o || keyval == gdk::Key::O) {
            self.choose_files();
            return Propagation::Stop;
        }
        match keyval {
            gdk::Key::space => {
                self.touch_activity();
                self.toggle_play_pause();
                Propagation::Stop
            }
            gdk::Key::m | gdk::Key::M => {
                self.toggle_mute();
                Propagation::Stop
            }
            gdk::Key::f | gdk::Key::F | gdk::Key::F11 => {
                self.toggle_fullscreen();
                Propagation::Stop
            }
            gdk::Key::Escape if self.fullscreen.get() => {
                self.toggle_fullscreen();
                Propagation::Stop
            }
            gdk::Key::Left => {
                self.touch_activity();
                self.seek_by_ms(-SEEK_STEP_MS);
                Propagation::Stop
            }
            gdk::Key::Right => {
                self.touch_activity();
                self.seek_by_ms(SEEK_STEP_MS);
                Propagation::Stop
            }
            gdk::Key::Up => {
                self.touch_activity();
                self.adjust_volume(VOLUME_STEP);
                Propagation::Stop
            }
            gdk::Key::Down => {
                self.touch_activity();
                self.adjust_volume(-VOLUME_STEP);
                Propagation::Stop
            }
            gdk::Key::q | gdk::Key::Q => {
                self.toggle_queue();
                Propagation::Stop
            }
            gdk::Key::n | gdk::Key::N => {
                self.next_track();
                Propagation::Stop
            }
            gdk::Key::p | gdk::Key::P => {
                self.previous_track();
                Propagation::Stop
            }
            _ => Propagation::Proceed,
        }
    }

    fn toggle_play_pause(self: &Rc<Self>) {
        if self.playlist.borrow().is_empty() {
            return;
        }
        let (status, has_error) = {
            let player = self.player.borrow();
            (player.status(), player.error().is_some())
        };
        if has_error {
            self.load_current(true);
            return;
        }
        match status {
            PlaybackStatus::Playing => self.pause(),
            PlaybackStatus::Paused => self.resume(),
            PlaybackStatus::Stopped => self.start_playback(),
        }
    }

    fn cmd_play(self: &Rc<Self>) {
        if self.playlist.borrow().is_empty() {
            return;
        }
        let (status, has_error) = {
            let player = self.player.borrow();
            (player.status(), player.error().is_some())
        };
        if has_error {
            self.load_current(true);
            return;
        }
        match status {
            PlaybackStatus::Playing => {}
            PlaybackStatus::Paused => self.resume(),
            PlaybackStatus::Stopped => self.start_playback(),
        }
    }

    fn pause(&self) {
        self.media_file.pause();
        self.player.borrow_mut().pause();
        self.update_transport_buttons();
        self.update_auto_hide_controls();
        self.sync_mpris(true);
    }

    fn resume(self: &Rc<Self>) {
        if self.playlist.borrow().current_index().is_none() {
            self.start_playback();
            return;
        }
        if self.media_file.is_ended() {
            self.ended_handled.set(true);
            self.media_file.seek(0);
            self.player.borrow_mut().set_position(0);
        } else {
            self.ended_handled.set(false);
        }
        self.media_file.play();
        self.player.borrow_mut().play();
        self.update_stage_page();
        self.update_transport_buttons();
        self.update_auto_hide_controls();
        self.sync_mpris(true);
    }

    fn start_playback(self: &Rc<Self>) {
        if self.playlist.borrow().is_empty() {
            return;
        }
        if self.playlist.borrow().current_index().is_none() {
            self.playlist.borrow_mut().set_current(0);
            self.rebuild_queue();
            self.load_current(true);
            return;
        }
        if self.media_file.is_ended() {
            self.ended_handled.set(true);
            self.media_file.seek(0);
            self.player.borrow_mut().set_position(0);
        } else {
            self.ended_handled.set(false);
        }
        self.media_file.play();
        self.player.borrow_mut().play();
        self.update_transport_buttons();
        self.update_auto_hide_controls();
        self.sync_mpris(true);
    }

    fn stop(&self) {
        self.ended_handled.set(true);
        self.media_file.pause();
        self.media_file.seek(0);
        self.player.borrow_mut().stop();
        self.update_progress_ui();
        self.update_transport_buttons();
        self.update_auto_hide_controls();
        self.sync_mpris(true);
    }

    fn next_track(self: &Rc<Self>) {
        let next = self.playlist.borrow_mut().next();
        if next.is_some() {
            self.load_current(true);
        }
    }

    fn previous_track(self: &Rc<Self>) {
        let previous = self.playlist.borrow_mut().previous();
        if previous.is_some() {
            self.load_current(true);
        }
    }

    fn toggle_shuffle(&self) {
        let shuffle = self.playlist.borrow_mut().toggle_shuffle();
        let _ = shuffle;
        self.update_transport_buttons();
        self.sync_mpris(true);
    }

    fn set_shuffle(&self, enabled: bool) {
        self.playlist.borrow_mut().set_shuffle(enabled);
        self.update_transport_buttons();
        self.sync_mpris(true);
    }

    fn cycle_repeat(&self) {
        let next = {
            let mut queue = self.playlist.borrow_mut();
            let next = queue.repeat().next();
            queue.set_repeat(next);
            next
        };
        let _ = next;
        self.update_transport_buttons();
        self.sync_mpris(true);
    }

    fn set_repeat(&self, mode: RepeatMode) {
        self.playlist.borrow_mut().set_repeat(mode);
        self.update_transport_buttons();
        self.sync_mpris(true);
    }

    fn toggle_mute(&self) {
        let muted = self.player.borrow_mut().toggle_muted();
        if self.media_file.is_prepared() {
            self.media_file.set_muted(muted);
        }
        self.update_transport_buttons();
        self.sync_mpris(true);
    }

    fn set_volume(&self, volume: f64) {
        let clamped = clamp_volume(volume);
        self.player.borrow_mut().set_volume(clamped);
        if self.media_file.is_prepared() {
            self.media_file.set_volume(clamped);
        }
        self.syncing.set(true);
        self.volume_scale.set_value(clamped);
        self.syncing.set(false);
        self.update_transport_buttons();
        self.sync_mpris(true);
    }

    fn adjust_volume(&self, delta: f64) {
        let (current, muted) = {
            let player = self.player.borrow();
            (player.volume(), player.muted())
        };
        if muted && delta > 0.0 {
            self.player.borrow_mut().set_muted(false);
            if self.media_file.is_prepared() {
                self.media_file.set_muted(false);
            }
        }
        self.set_volume(current + delta);
    }

    fn set_speed(&self, speed: f64) {
        let clamped = clamp_speed(speed);
        self.player.borrow_mut().set_speed(clamped);
        let index = speed_index(clamped) as u32;
        self.syncing.set(true);
        if self.speed_dropdown.selected() != index {
            self.speed_dropdown.set_selected(index);
        }
        self.syncing.set(false);
        self.sync_mpris(true);
    }

    fn seek_to_ms(&self, position_ms: i64, from_user: bool) {
        let position = self.player.borrow_mut().seek_to(position_ms);
        let can_seek = {
            let player = self.player.borrow();
            player.duration_ms() > 0 || self.media_file.is_seekable()
        };
        if can_seek {
            self.media_file.seek(position * 1000);
        }
        self.update_progress_ui();
        if let Some(service) = self.mpris.borrow().as_ref() {
            service.update_position(position * 1000);
            if from_user {
                service.emit_seeked(position * 1000);
            }
        }
    }

    fn seek_by_ms(&self, delta_ms: i64) {
        let target = {
            let player = self.player.borrow();
            player.position_ms().saturating_add(delta_ms)
        };
        self.seek_to_ms(target, true);
    }

    fn choose_files(self: &Rc<Self>) {
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::OpenFiles);
        picker.set_title("Open Media");
        picker.set_accept_label("Open");
        picker.set_select_multiple(true);
        let patterns = MEDIA_EXTENSIONS
            .iter()
            .map(|ext| format!("*.{ext}"))
            .collect();
        picker.set_filters(&[
            TupaiFileFilter {
                label: "Media Files".to_string(),
                patterns,
            },
            TupaiFileFilter {
                label: "All Files".to_string(),
                patterns: vec!["*".to_string()],
            },
        ]);
        if let Some(parent) = self
            .playlist
            .borrow()
            .current_path()
            .and_then(|path| path.parent())
            .map(PathBuf::from)
        {
            picker.set_initial_folder(&parent);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            if let Some(window) = weak.upgrade() {
                window.add_media_paths(paths, false);
            }
        });
        picker.present();
    }

    fn handle_mpris_action(self: &Rc<Self>, action: Action) {
        match action {
            Action::Play => self.cmd_play(),
            Action::Pause => self.pause(),
            Action::PlayPause => self.toggle_play_pause(),
            Action::Stop => self.stop(),
            Action::Next => self.next_track(),
            Action::Previous => self.previous_track(),
            Action::Seek(offset_us) => self.seek_by_ms(offset_us / 1000),
            Action::SetPosition {
                track_id,
                position_us,
            } => {
                let current_id = {
                    let queue = self.playlist.borrow();
                    queue
                        .current_index()
                        .map(track_path)
                        .unwrap_or_else(|| NO_TRACK_PATH.to_string())
                };
                if track_id == current_id && self.playlist.borrow().current_index().is_some() {
                    self.seek_to_ms(position_us / 1000, true);
                }
            }
            Action::SetVolume(volume) => self.set_volume(volume),
            Action::SetRate(rate) => self.set_speed(rate),
            Action::SetShuffle(enabled) => self.set_shuffle(enabled),
            Action::SetLoopStatus(mode) => self.set_repeat(mode),
            Action::Raise => self.window.present(),
            Action::Quit => self.window.window().close(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gio;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct Fixture {
        dir: PathBuf,
        config: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "delima-media-window-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create fixture dir");
            let config = dir.join("appearance.conf");
            Self { dir, config }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn build_window(tag: &str) -> (Rc<MediaWindow>, Fixture) {
        let fixture = Fixture::new(tag);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!(
                "io.delima.DelimaMediaTest{}{count}",
                std::process::id()
            ))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);
        let window = MediaWindow::new(&application, &theme, &[]);
        (window, fixture)
    }

    fn wait_for_layout(ready: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let start = Instant::now();
        while !ready() && start.elapsed() < Duration::from_secs(3) {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[gtk::test]
    fn stage_and_transport_allocations_follow_queue_visibility() {
        let (window, _fixture) = build_window("layout");
        let stage = window.stack.parent().unwrap();
        let body = stage.parent().unwrap();
        window.window.window().set_default_size(640, 420);
        {
            let mut queue = window.playlist.borrow_mut();
            queue.add_paths([
                PathBuf::from("Music/Blue in Green.flac"),
                PathBuf::from("Music/All Blues.flac"),
            ]);
            queue.set_current(0);
        }
        window.stack.set_transition_duration(0);
        window.update_audio_card();
        window.update_stage_page();
        window.rebuild_queue();
        window.update_transport_buttons();
        window.tick();
        assert_eq!(window.playlist.borrow().current_index(), Some(0));
        assert_eq!(window.stage_name().as_deref(), Some("audio"));
        window.window.window().present();
        for (step, open) in [false, true, false, true, false].into_iter().enumerate() {
            if step == 2 {
                window.queue_clear_button.emit_clicked();
                assert_eq!(window.stage_name().as_deref(), Some("empty"));
            }
            if step >= 3 {
                assert_eq!(
                    window.handle_key(gdk::Key::q, gdk::ModifierType::empty()),
                    Propagation::Stop
                );
            } else if step > 0 {
                window.queue_button.emit_clicked();
            }
            let sidebar = if open { 272 } else { 0 };
            wait_for_layout(|| stage.width() > 0 && stage.width() + sidebar == body.width());
            assert!(stage.width() > 0);
            assert_eq!(window.queue_panel.get_visible(), open);
            assert_eq!(body.width(), window.window.content().width());
            assert_eq!(stage.width(), body.width() - sidebar);
            assert_eq!(window.stack.width(), stage.width());
            if open {
                assert_eq!(
                    window.queue_panel.compute_bounds(&body).unwrap().width(),
                    sidebar as f32
                );
                let (minimum, _, _, _) = window
                    .controls_revealer
                    .measure(Orientation::Horizontal, -1);
                assert!(
                    minimum <= stage.width(),
                    "dock {minimum}, stage {}",
                    stage.width()
                );
            }
        }
        assert_eq!(
            (window.play_button.width(), window.play_button.height()),
            (36, 36)
        );
        for button in [
            &window.prev_button,
            &window.stop_button,
            &window.next_button,
            &window.shuffle_button,
            &window.repeat_button,
            &window.volume_button,
        ] {
            assert_eq!((button.width(), button.height()), (28, 28));
        }
        window.volume_scale.set_value(0.4);
        assert!((window.player.borrow().volume() - 0.4).abs() < 1e-6);
        window.speed_dropdown.set_selected(3);
        assert_eq!(window.player.borrow().speed(), 1.5);
        window.shutdown();
        window.window.window().close();
    }

    #[test]
    fn auto_hide_predicate_requires_active_video_playback() {
        let idle = CONTROLS_IDLE_TIMEOUT + Duration::from_secs(1);
        let recent = Duration::ZERO;
        // Windowed and fullscreen share the same rule: playing video hides
        // once idle, but every other state keeps the transport visible.
        assert!(!controls_should_be_visible(true, true, false, idle));
        assert!(controls_should_be_visible(true, true, true, idle));
        assert!(controls_should_be_visible(false, true, false, idle));
        assert!(controls_should_be_visible(true, false, false, idle));
        assert!(controls_should_be_visible(true, true, false, recent));
    }

    #[gtk::test]
    fn fullscreen_idle_hides_until_real_motion_or_pause() {
        let (window, _fixture) = build_window("fullscreen-idle");
        window.player.borrow_mut().prepared(true, true, 60_000);
        window.player.borrow_mut().play();
        window.toggle_fullscreen();
        let motion = window
            .window
            .window()
            .observe_controllers()
            .iter::<glib::Object>()
            .flatten()
            .find_map(|c| c.downcast::<EventControllerMotion>().ok())
            .unwrap();
        motion.emit_by_name::<()>("motion", &[&30.0_f64, &42.0_f64]);
        window
            .last_activity
            .set(Instant::now() - CONTROLS_IDLE_TIMEOUT);
        motion.emit_by_name::<()>("motion", &[&30.0_f64, &42.0_f64]);
        window.update_auto_hide_controls();
        assert!(!window.controls_revealer.reveals_child());
        assert!(!window.controls_revealer.can_target());
        motion.emit_by_name::<()>("motion", &[&31.0_f64, &42.0_f64]);
        assert!(window.controls_revealer.reveals_child());
        window
            .last_activity
            .set(Instant::now() - CONTROLS_IDLE_TIMEOUT);
        window.player.borrow_mut().pause();
        window.update_auto_hide_controls();
        assert!(window.controls_revealer.reveals_child());
        window.shutdown();
        window.window.window().close();
    }

    #[gtk::test]
    fn empty_window_smoke_construction_and_controls() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let (window, _fixture) = build_window("empty");
        assert_eq!(window.stage_name().as_deref(), Some("empty"));
        assert_eq!(window.playlist_len(), 0);
        assert_eq!(window.current_path(), None);
        assert_eq!(window.time_label.text(), "00:00 / 00:00");
        assert!(!window.queue_panel.get_visible());
        assert!(!window.play_button.is_sensitive());
        assert!(!window.prev_button.is_sensitive());
        assert!(!window.next_button.is_sensitive());
        assert!(!window.stop_button.is_sensitive());
        assert_eq!(window.speed_dropdown.selected(), 1);
        assert!((window.volume_scale.value() - 1.0).abs() < 1e-6);
        assert_eq!(window.audio_title.text(), "No Media Loaded");

        window.set_queue_visible(true);
        assert!(window.queue_panel.get_visible());
        window.set_queue_visible(false);
        assert!(!window.queue_panel.get_visible());

        window.cycle_repeat();
        assert_eq!(window.playlist.borrow().repeat(), RepeatMode::All);
        window.toggle_shuffle();
        assert!(window.playlist.borrow().shuffle());
        window.set_speed(9.0);
        assert_eq!(window.player.borrow().speed(), 2.0);
        window.set_volume(4.0);
        assert_eq!(window.player.borrow().volume(), 1.0);
        window.toggle_mute();
        assert!(window.player.borrow().muted());
        assert_eq!(window.player.borrow().effective_volume(), 0.0);
        window.shutdown();
    }

    #[gtk::test]
    fn queue_paths_render_without_starting_playback() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let (window, fixture) = build_window("queue");
        let first = fixture.dir.join("01-intro.mp3");
        let second = fixture.dir.join("02-theme.flac");
        fs::write(&first, b"not real media").expect("write first");
        fs::write(&second, b"not real media").expect("write second");
        {
            let mut queue = window.playlist.borrow_mut();
            queue.add_paths([first.clone(), second.clone()]);
            queue.set_current(0);
        }
        window.rebuild_queue();
        window.update_audio_card();
        window.update_transport_buttons();
        assert_eq!(window.playlist_len(), 2);
        assert_eq!(window.current_path(), Some(first.clone()));
        assert_eq!(window.queue_count_label.text(), "2 tracks");
        assert_eq!(window.audio_title.text(), "01-intro");
        assert!(window.audio_subtitle.text().starts_with("MP3  ·  "));
        assert!(window.next_button.is_sensitive());
        assert!(!window.prev_button.is_sensitive());
        window.shuffle_button.emit_clicked();
        assert!(window.playlist.borrow().shuffle());
        window.repeat_button.emit_clicked();
        assert_eq!(window.playlist.borrow().repeat(), RepeatMode::All);
        let row = window.queue_list.row_at_index(1).unwrap();
        let remove = row
            .child()
            .unwrap()
            .last_child()
            .unwrap()
            .downcast::<Button>()
            .unwrap();
        remove.emit_clicked();
        assert_eq!(window.current_path(), Some(first));
        assert_eq!(window.queue_count_label.text(), "1 track");
        window.queue_clear_button.emit_clicked();
        assert_eq!(window.playlist_len(), 0);
        assert_eq!(window.stage_name().as_deref(), Some("empty"));
        assert!(!window.queue_clear_button.is_sensitive());
        assert!(!window.play_button.is_sensitive());
        window.shutdown();
    }
}
