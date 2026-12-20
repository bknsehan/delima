//! The image viewer window: toolbar, empty state, canvas, status strip and
//! every file/view action.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tupai::{
    TupaiDialog, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode, TupaiWindow,
    ThemeManager,
};
use delima_viewer::{
    APP_NAME, ExifData, IMAGE_EXTENSIONS, InfoPanelState, Library, SLIDESHOW_INTERVAL_MS,
    SlideshowState, TimerGuard, Transform, format_aspect_ratio, format_file_size,
    format_megapixels, image_format_label, orientation_label, read_exif, resolve_save_target,
    save_format_for_path, slider_to_zoom, zoom_to_slider,
};
use gtk::gdk;
use gtk::gdk_pixbuf::{Pixbuf, PixbufAnimation, PixbufAnimationIter};
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DropTarget, EventControllerKey, Image, Label, Orientation,
    Overlay, PolicyType, PropagationPhase, Revealer, RevealerTransitionType, Scale,
    ScrolledWindow, Stack,
};

use crate::ui::canvas::Canvas;
use crate::ui::install_style;
use crate::ui::raster;

const FILMSTRIP_THUMB_WIDTH: i32 = 64;
const FILMSTRIP_THUMB_HEIGHT: i32 = 48;
const VISUAL_TOAST_MS: u64 = 2_400;

struct AnimationPlayback {
    _animation: PixbufAnimation,
    iter: PixbufAnimationIter,
    frame: u32,
}

/// The decoded image plus its non-destructive orientation state.
struct LoadedImage {
    source: Pixbuf,
    oriented: Pixbuf,
    transform: Transform,
    raster: bool,
    file_size: u64,
    exif: ExifData,
    animation: Option<AnimationPlayback>,
}

impl LoadedImage {
    fn is_animated(&self) -> bool {
        self.animation.is_some()
    }
}

/// One-shot GLib timer that never removes an already-fired `SourceId`.
struct ManagedTimer {
    id: RefCell<Option<glib::SourceId>>,
    guard: Cell<TimerGuard>,
}

impl ManagedTimer {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            id: RefCell::new(None),
            guard: Cell::new(TimerGuard::default()),
        })
    }

    fn is_armed(&self) -> bool {
        self.guard.get().is_armed()
    }

    fn cancel(&self) {
        let mut guard = self.guard.get();
        guard.disarm();
        self.guard.set(guard);
        if let Some(id) = self.id.borrow_mut().take() {
            id.remove();
        }
    }

    fn schedule(self: &Rc<Self>, delay: Duration, callback: impl FnOnce() + 'static) {
        self.cancel();
        let mut guard = self.guard.get();
        let token = guard.arm();
        self.guard.set(guard);
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(delay, move || {
            let Some(timer) = weak.upgrade() else {
                return;
            };
            // A once timer removes itself when it fires; clear the stale id
            // without calling `remove()` on it again.
            let _ = timer.id.borrow_mut().take();
            let mut guard = timer.guard.get();
            let current = guard.accept(token);
            timer.guard.set(guard);
            if current {
                callback();
            }
        });
        *self.id.borrow_mut() = Some(id);
    }
}

fn icon_button(icon_name: &str, tooltip: &str) -> Button {
    let button = Button::from_icon_name(icon_name);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.add_css_class("viewer-tool");
    button.add_css_class(tupai::style::FLAT);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn text_button(label: &str, tooltip: &str) -> Button {
    let button = Button::with_label(label);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.add_css_class("viewer-tool");
    button.add_css_class(tupai::style::FLAT);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn drag_handle() -> GtkBox {
    let handle = GtkBox::new(Orientation::Horizontal, 4);
    handle.set_valign(Align::Center);
    handle.set_focusable(false);
    handle.add_css_class("viewer-tool");
    handle.add_css_class("viewer-drag-handle");
    handle.set_cursor_from_name(Some("grab"));
    let icon = Image::from_icon_name("list-drag-handle-symbolic");
    icon.set_pixel_size(16);
    let label = Label::new(Some("Drag"));
    handle.append(&icon);
    handle.append(&label);
    let tooltip = "Drag to copy the current image file";
    handle.set_tooltip_text(Some(tooltip));
    handle.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    handle
}

fn toolbar_separator() -> gtk::Separator {
    let separator = gtk::Separator::new(Orientation::Vertical);
    separator.add_css_class("viewer-tool-separator");
    separator.set_valign(Align::Center);
    separator
}

/// The main viewer window.
pub struct ViewerWindow {
    window: TupaiWindow,
    canvas: Canvas,
    stack: Stack,
    status_bar: GtkBox,
    status_filename: Label,
    status_dimensions: Label,
    status_size: Label,
    status_zoom: Label,
    status_index: Label,
    empty_title: Label,
    empty_subtitle: Label,
    library: RefCell<Library>,
    image: RefCell<Option<LoadedImage>>,
    prev_button: Button,
    next_button: Button,
    zoom_out_button: Button,
    zoom_in_button: Button,
    zoom_slider: Scale,
    fit_button: Button,
    actual_button: Button,
    rotate_left_button: Button,
    rotate_right_button: Button,
    flip_horizontal_button: Button,
    flip_vertical_button: Button,
    save_button: Button,
    save_copy_button: Button,
    copy_button: Button,
    drag_handle: GtkBox,
    trash_button: Button,
    fullscreen_button: Button,
    wallpaper_button: Button,
    info_button: Button,
    info_revealer: Revealer,
    info_box: GtkBox,
    info_open_button: Button,
    info_state: Cell<InfoPanelState>,
    filmstrip_button: Button,
    filmstrip_revealer: Revealer,
    filmstrip_box: GtkBox,
    filmstrip_buttons: RefCell<Vec<Button>>,
    filmstrip_pending: RefCell<VecDeque<(PathBuf, Image)>>,
    filmstrip_loader: Rc<ManagedTimer>,
    filmstrip_generation: Cell<u64>,
    filmstrip_visible: Cell<bool>,
    play_pause_button: Button,
    status_animation: Label,
    status_slideshow: Label,
    toast_revealer: Revealer,
    toast_label: Label,
    toast_timer: Rc<ManagedTimer>,
    animation_timer: Rc<ManagedTimer>,
    animation_playing: Cell<bool>,
    slideshow: Cell<SlideshowState>,
    slideshow_timer: Rc<ManagedTimer>,
    theme: ThemeManager,
    syncing_slider: Cell<bool>,
}

impl ViewerWindow {
    /// Builds the window, optionally opening `initial` immediately.
    pub fn new(
        application: &gtk::Application,
        theme: &ThemeManager,
        initial: Option<&Path>,
    ) -> Rc<Self> {
        install_style();
        let dark = theme.is_dark();
        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_default_size(1000, 680);
        window.window().set_size_request(720, 480);
        window.window().add_css_class("viewer-window");
        window.set_header_title_visible(false);
        window.content().set_spacing(0);

        let canvas = Canvas::new(dark);

        // Header toolbar: navigation, zoom and orientation on the start side;
        // file actions and fullscreen on the end side.
        let prev_button = icon_button("go-previous-symbolic", "Previous image (Left)");
        let next_button = icon_button("go-next-symbolic", "Next image (Right)");
        let nav_group = GtkBox::new(Orientation::Horizontal, 2);
        nav_group.set_valign(Align::Center);
        nav_group.append(&prev_button);
        nav_group.append(&next_button);

        let zoom_out_button = icon_button("zoom-out-symbolic", "Zoom out (-)");
        let zoom_in_button = icon_button("zoom-in-symbolic", "Zoom in (+)");
        let zoom_slider = Scale::with_range(Orientation::Horizontal, 0.0, 100.0, 1.0);
        zoom_slider.set_draw_value(false);
        zoom_slider.set_digits(0);
        zoom_slider.set_size_request(88, -1);
        zoom_slider.set_valign(Align::Center);
        zoom_slider.set_tooltip_text(Some("Zoom"));
        zoom_slider.add_css_class("viewer-zoom-slider");
        let fit_button = text_button("Fit", "Fit to window (F)");
        let actual_button = text_button("1:1", "Actual size (0)");
        let zoom_group = GtkBox::new(Orientation::Horizontal, 2);
        zoom_group.set_valign(Align::Center);
        zoom_group.append(&zoom_out_button);
        zoom_group.append(&zoom_slider);
        zoom_group.append(&zoom_in_button);
        zoom_group.append(&fit_button);
        zoom_group.append(&actual_button);

        let rotate_left_button =
            icon_button("object-rotate-left-symbolic", "Rotate left (Shift+R)");
        let rotate_right_button = icon_button("object-rotate-right-symbolic", "Rotate right (R)");
        let flip_horizontal_button =
            icon_button("object-flip-horizontal-symbolic", "Flip horizontal");
        let flip_vertical_button = icon_button("object-flip-vertical-symbolic", "Flip vertical");
        let transform_group = GtkBox::new(Orientation::Horizontal, 2);
        transform_group.set_valign(Align::Center);
        transform_group.append(&rotate_left_button);
        transform_group.append(&rotate_right_button);
        transform_group.append(&flip_horizontal_button);
        transform_group.append(&flip_vertical_button);

        let play_pause_button =
            icon_button("media-playback-pause-symbolic", "Pause animation (Space)");
        play_pause_button.set_visible(false);

        let start_group = GtkBox::new(Orientation::Horizontal, 4);
        start_group.set_valign(Align::Center);
        start_group.append(&nav_group);
        start_group.append(&toolbar_separator());
        start_group.append(&zoom_group);
        start_group.append(&toolbar_separator());
        start_group.append(&transform_group);
        start_group.append(&play_pause_button);
        window.header().pack_start(&start_group);

        let open_button = icon_button("document-open-symbolic", "Open image (Ctrl+O)");
        let save_button = icon_button("document-save-symbolic", "Save image");
        let save_copy_button = icon_button("document-save-as-symbolic", "Save a copy…");
        let copy_button = icon_button("edit-copy-symbolic", "Copy image (Ctrl+C)");
        let drag_handle = drag_handle();
        let trash_button = icon_button("user-trash-symbolic", "Move to trash (Delete)");
        let wallpaper_button =
            icon_button("preferences-desktop-wallpaper-symbolic", "Set as Wallpaper");
        let info_button = icon_button("dialog-information-symbolic", "Image info (I)");
        let filmstrip_button = icon_button("view-grid-symbolic", "Filmstrip (T)");
        let fullscreen_button = icon_button("view-fullscreen-symbolic", "Fullscreen (F11)");
        let file_group = GtkBox::new(Orientation::Horizontal, 2);
        file_group.set_valign(Align::Center);
        file_group.append(&open_button);
        file_group.append(&save_button);
        file_group.append(&save_copy_button);
        file_group.append(&copy_button);
        file_group.append(&trash_button);
        file_group.append(&toolbar_separator());
        file_group.append(&wallpaper_button);
        file_group.append(&info_button);
        file_group.append(&filmstrip_button);
        file_group.append(&toolbar_separator());
        file_group.append(&fullscreen_button);
        window.header().pack_end(&file_group);

        // Empty state page.
        let empty_page = GtkBox::new(Orientation::Vertical, 12);
        empty_page.set_halign(Align::Center);
        empty_page.set_valign(Align::Center);
        empty_page.set_vexpand(true);
        empty_page.set_hexpand(true);
        empty_page.set_margin_top(24);
        empty_page.set_margin_bottom(24);
        empty_page.set_margin_start(24);
        empty_page.set_margin_end(24);
        let empty_icon = Image::from_icon_name("image-x-generic-symbolic");
        empty_icon.set_pixel_size(96);
        empty_icon.add_css_class("viewer-empty-icon");
        let empty_title = Label::new(Some("Open an Image"));
        empty_title.add_css_class("viewer-empty-title");
        empty_title.set_justify(gtk::Justification::Center);
        let empty_subtitle =
            Label::new(Some("Drop an image here or choose a file to start viewing"));
        empty_subtitle.add_css_class("viewer-empty-subtitle");
        empty_subtitle.set_justify(gtk::Justification::Center);
        empty_subtitle.set_wrap(true);
        empty_subtitle.set_max_width_chars(48);
        let empty_open_button = Button::with_label("Open Image…");
        empty_open_button.add_css_class(tupai::style::PRIMARY);
        empty_open_button.set_halign(Align::Center);
        empty_open_button.set_tooltip_text(Some("Open an image (Ctrl+O)"));
        empty_page.append(&empty_icon);
        empty_page.append(&empty_title);
        empty_page.append(&empty_subtitle);
        empty_page.append(&empty_open_button);

        let stack = Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        stack.set_transition_type(gtk::StackTransitionType::None);
        stack.add_named(&empty_page, Some("empty"));
        stack.add_named(canvas.widget(), Some("viewer"));
        stack.set_visible_child_name("empty");

        // Subtle bottom status strip.
        let status_bar = GtkBox::new(Orientation::Horizontal, 12);
        status_bar.add_css_class("viewer-status");
        status_bar.set_valign(Align::End);
        let status_filename = Label::new(None);
        status_filename.add_css_class("viewer-status-filename");
        status_filename.set_hexpand(true);
        status_filename.set_halign(Align::Start);
        status_filename.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let status_dimensions = Label::new(None);
        status_dimensions.add_css_class("viewer-status-item");
        let status_size = Label::new(None);
        status_size.add_css_class("viewer-status-item");
        let status_animation = Label::new(None);
        status_animation.add_css_class("viewer-status-item");
        status_animation.set_visible(false);
        let status_slideshow = Label::new(None);
        status_slideshow.add_css_class("viewer-status-item");
        status_slideshow.add_css_class("viewer-status-active");
        status_slideshow.set_visible(false);
        let status_zoom = Label::new(None);
        status_zoom.add_css_class("viewer-status-item");
        let status_index = Label::new(None);
        status_index.add_css_class("viewer-status-item");
        status_bar.append(&drag_handle);
        status_bar.append(&status_filename);
        status_bar.append(&status_dimensions);
        status_bar.append(&status_size);
        status_bar.append(&status_animation);
        status_bar.append(&status_slideshow);
        status_bar.append(&status_zoom);
        status_bar.append(&status_index);
        status_bar.set_visible(false);

        // Right-side properties drawer.
        let info_panel = GtkBox::new(Orientation::Vertical, 8);
        info_panel.add_css_class("viewer-info");
        info_panel.set_size_request(292, -1);
        let info_title = Label::new(Some("Properties"));
        info_title.add_css_class("viewer-info-title");
        info_title.set_halign(Align::Start);
        info_panel.append(&info_title);
        let info_box = GtkBox::new(Orientation::Vertical, 8);
        info_box.add_css_class("viewer-info-rows");
        info_box.set_margin_top(2);
        info_box.set_margin_bottom(2);
        info_box.set_margin_start(4);
        info_box.set_margin_end(4);
        let info_scroll = ScrolledWindow::new();
        info_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        info_scroll.set_vexpand(true);
        info_scroll.set_hexpand(true);
        info_scroll.set_child(Some(&info_box));
        info_panel.append(&info_scroll);
        let info_open_button = Button::with_label("Open in Files");
        info_open_button.add_css_class(tupai::style::SECONDARY);
        info_open_button.set_tooltip_text(Some("Reveal this image in Files"));
        info_panel.append(&info_open_button);
        let info_revealer = Revealer::new();
        info_revealer.set_transition_type(RevealerTransitionType::SlideLeft);
        info_revealer.set_transition_duration(180);
        info_revealer.set_reveal_child(false);
        info_revealer.set_visible(false);
        info_revealer.set_child(Some(&info_panel));
        info_revealer.connect_notify_local(Some("child-revealed"), |revealer, _| {
            if !revealer.reveals_child() && !revealer.is_child_revealed() {
                revealer.set_visible(false);
            }
        });

        let content_row = GtkBox::new(Orientation::Horizontal, 0);
        content_row.set_vexpand(true);
        content_row.set_hexpand(true);
        content_row.append(&stack);
        content_row.append(&info_revealer);

        // Optional bottom filmstrip, empty until toggled on.
        let filmstrip_box = GtkBox::new(Orientation::Horizontal, 6);
        filmstrip_box.add_css_class("viewer-filmstrip-track");
        filmstrip_box.set_margin_top(4);
        filmstrip_box.set_margin_bottom(4);
        filmstrip_box.set_margin_start(8);
        filmstrip_box.set_margin_end(8);
        let filmstrip_scroll = ScrolledWindow::new();
        filmstrip_scroll.set_policy(PolicyType::Automatic, PolicyType::Never);
        filmstrip_scroll.set_propagate_natural_height(true);
        filmstrip_scroll.set_size_request(-1, 70);
        filmstrip_scroll.set_child(Some(&filmstrip_box));
        let filmstrip_revealer = Revealer::new();
        filmstrip_revealer.add_css_class("viewer-filmstrip");
        filmstrip_revealer.set_transition_type(RevealerTransitionType::SlideUp);
        filmstrip_revealer.set_transition_duration(160);
        filmstrip_revealer.set_reveal_child(false);
        filmstrip_revealer.set_visible(false);
        filmstrip_revealer.set_child(Some(&filmstrip_scroll));
        filmstrip_revealer.connect_notify_local(Some("child-revealed"), |revealer, _| {
            if !revealer.reveals_child() && !revealer.is_child_revealed() {
                revealer.set_visible(false);
            }
        });

        // Toast overlay for short confirmations.
        let toast_revealer = Revealer::new();
        toast_revealer.set_transition_type(RevealerTransitionType::SlideUp);
        toast_revealer.set_transition_duration(160);
        toast_revealer.set_halign(Align::Center);
        toast_revealer.set_valign(Align::End);
        toast_revealer.set_reveal_child(false);
        let toast_box = GtkBox::new(Orientation::Horizontal, 0);
        toast_box.add_css_class("viewer-toast");
        let toast_label = Label::new(None);
        toast_label.add_css_class("viewer-toast-label");
        toast_box.append(&toast_label);
        toast_revealer.set_child(Some(&toast_box));

        let main_box = GtkBox::new(Orientation::Vertical, 0);
        main_box.set_vexpand(true);
        main_box.set_hexpand(true);
        main_box.append(&content_row);
        main_box.append(&filmstrip_revealer);
        main_box.append(&status_bar);
        let overlay = Overlay::new();
        overlay.set_vexpand(true);
        overlay.set_hexpand(true);
        overlay.set_child(Some(&main_box));
        overlay.add_overlay(&toast_revealer);
        window.content().append(&overlay);

        let this = Rc::new(Self {
            window,
            canvas,
            stack,
            status_bar,
            status_filename,
            status_dimensions,
            status_size,
            status_zoom,
            status_index,
            empty_title,
            empty_subtitle,
            library: RefCell::new(Library::default()),
            image: RefCell::new(None),
            prev_button,
            next_button,
            zoom_out_button,
            zoom_in_button,
            zoom_slider,
            fit_button,
            actual_button,
            rotate_left_button,
            rotate_right_button,
            flip_horizontal_button,
            flip_vertical_button,
            save_button,
            save_copy_button,
            copy_button,
            drag_handle,
            trash_button,
            fullscreen_button,
            wallpaper_button,
            info_button,
            info_revealer,
            info_box,
            info_open_button,
            info_state: Cell::new(InfoPanelState::new()),
            filmstrip_button,
            filmstrip_revealer,
            filmstrip_box,
            filmstrip_buttons: RefCell::new(Vec::new()),
            filmstrip_pending: RefCell::new(VecDeque::new()),
            filmstrip_loader: ManagedTimer::new(),
            filmstrip_generation: Cell::new(0),
            filmstrip_visible: Cell::new(false),
            play_pause_button,
            status_animation,
            status_slideshow,
            toast_revealer,
            toast_label,
            toast_timer: ManagedTimer::new(),
            animation_timer: ManagedTimer::new(),
            animation_playing: Cell::new(false),
            slideshow: Cell::new(SlideshowState::new()),
            slideshow_timer: ManagedTimer::new(),
            theme: theme.clone(),
            syncing_slider: Cell::new(false),
        });
        this.wire(theme, &open_button, &empty_open_button);
        if let Some(path) = initial {
            this.open_path(path);
        } else {
            this.sync_ui();
        }
        this
    }

    /// Shows the window.
    pub fn present(&self) {
        self.window.present();
    }

    /// Opens `path` and scans its folder for sibling images.
    pub fn open_path(self: &Rc<Self>, path: &Path) {
        self.stop_slideshow_for_user();
        *self.library.borrow_mut() = Library::open(path);
        self.load_current();
        if self.filmstrip_visible.get() {
            self.rebuild_filmstrip();
        }
    }

    /// The currently selected path, if any.
    #[cfg(test)]
    pub(crate) fn current_path(&self) -> Option<std::path::PathBuf> {
        self.library.borrow().current().map(Path::to_path_buf)
    }

    /// The current image's orientation state, if an image is loaded.
    #[cfg(test)]
    fn current_transform(&self) -> Option<Transform> {
        self.image.borrow().as_ref().map(|image| image.transform)
    }

    /// The current image's displayed pixel dimensions, if loaded.
    #[cfg(test)]
    fn current_dimensions(&self) -> Option<(i32, i32)> {
        self.image
            .borrow()
            .as_ref()
            .map(|image| (image.oriented.width(), image.oriented.height()))
    }

    /// Number of images in the current sibling library.
    #[cfg(test)]
    fn library_len(&self) -> usize {
        self.library.borrow().len()
    }

    fn wire(self: &Rc<Self>, theme: &ThemeManager, open_button: &Button, empty_open: &Button) {
        {
            let weak = Rc::downgrade(self);
            self.canvas.connect_changed(move || {
                if let Some(window) = weak.upgrade() {
                    window.sync_ui();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.canvas.connect_double_click(move || {
                if let Some(window) = weak.upgrade() {
                    window.toggle_fit_actual();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            theme.connect_changed(move |dark| {
                if let Some(window) = weak.upgrade() {
                    window.canvas.set_dark(dark);
                }
            });
        }

        {
            let weak = Rc::downgrade(self);
            self.prev_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.step(-1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.next_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.step(1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_image();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            empty_open.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.choose_image();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.zoom_out_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.canvas.zoom_out();
                    window.sync_ui();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.zoom_in_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.canvas.zoom_in();
                    window.sync_ui();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.zoom_slider.connect_value_changed(move |slider| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_slider.get() || window.image.borrow().is_none() {
                    return;
                }
                window.canvas.set_zoom(slider_to_zoom(slider.value()));
                window.sync_ui();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.fit_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.canvas.set_fit();
                    window.sync_ui();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.actual_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.canvas.set_actual();
                    window.sync_ui();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.rotate_left_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.rotate_left();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.rotate_right_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.rotate_right();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.flip_horizontal_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.flip_horizontal();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.flip_vertical_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.flip_vertical();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.save_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.save_current();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.save_copy_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.save_copy_dialog();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.copy_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.copy_image();
                }
            });
        }
        {
            let source = gtk::DragSource::new();
            source.set_actions(gdk::DragAction::COPY);
            let weak = Rc::downgrade(self);
            source.connect_prepare(move |_, _, _| {
                let window = weak.upgrade()?;
                let path = window.current_local_path()?;
                Some(file_drag_provider(&path))
            });
            self.drag_handle.add_controller(source);
        }
        {
            let weak = Rc::downgrade(self);
            self.trash_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.confirm_trash();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.fullscreen_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_fullscreen();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.wallpaper_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.set_wallpaper();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.info_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_info();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.info_open_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.open_current_in_files();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.filmstrip_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_filmstrip();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.play_pause_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_animation_playback();
                }
            });
        }

        // Keyboard shortcuts (capture phase so focused header buttons do not
        // swallow navigation keys).
        {
            let key = EventControllerKey::new();
            key.set_propagation_phase(PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            key.connect_key_pressed(move |_, keyval, _, state| {
                let Some(window) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                window.handle_key(keyval, state)
            });
            self.window.window().add_controller(key);
        }

        // Stop timers cleanly when the window leaves the screen or closes.
        {
            let weak = Rc::downgrade(self);
            self.window.window().connect_unmap(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.animation_timer.cancel();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.window.window().connect_map(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.resume_animation_if_needed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.window.window().connect_close_request(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.stop_slideshow();
                    window.animation_timer.cancel();
                    window.toast_timer.cancel();
                    window.clear_filmstrip();
                }
                glib::Propagation::Proceed
            });
        }

        // Drag-and-drop images anywhere on the window.
        {
            let drop = DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
            let weak = Rc::downgrade(self);
            drop.connect_drop(move |_, value, _, _| {
                let Some(window) = weak.upgrade() else {
                    return false;
                };
                let Some(path) = dropped_image_path(value) else {
                    return false;
                };
                window.open_path(&path);
                true
            });
            self.window.window().add_controller(drop);
        }
    }

    fn load_current(self: &Rc<Self>) {
        self.animation_timer.cancel();
        let Some(path) = self.library.borrow().current().map(Path::to_path_buf) else {
            self.clear_image();
            self.reset_empty_message();
            self.window.set_title(APP_NAME);
            self.sync_ui();
            if self.filmstrip_visible.get() {
                self.rebuild_filmstrip();
            }
            return;
        };
        match self.load_file(&path) {
            Ok(()) => {
                self.stack.set_visible_child_name("viewer");
                self.reset_empty_message();
                let name = file_label(&path);
                self.window.set_title(&format!("{name} — {APP_NAME}"));
                self.sync_ui();
                self.resume_animation_if_needed();
                self.update_filmstrip_active();
                if self.info_state.get().is_open() {
                    self.refresh_info();
                }
            }
            Err(error) => {
                self.clear_image();
                let name = file_label(&path);
                self.empty_title.set_text(&format!("Could Not Open {name}"));
                self.empty_subtitle.set_text(&error);
                self.window.set_title(APP_NAME);
                self.sync_ui();
                if self.filmstrip_visible.get() {
                    self.rebuild_filmstrip();
                }
            }
        }
    }

    fn load_file(&self, path: &Path) -> Result<(), String> {
        self.animation_timer.cancel();
        self.animation_playing.set(false);
        let file_size = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        let transform = Transform::default();
        let (source, animation) = match raster::load_source(path)? {
            raster::ImageSource::Animated(animation) => {
                let (source, iter) = raster::animation_first_frame(&animation);
                (
                    source,
                    Some(AnimationPlayback {
                        _animation: animation,
                        iter,
                        frame: 1,
                    }),
                )
            }
            raster::ImageSource::Static(source) => (source, None),
        };
        let animated = animation.is_some();
        let oriented = raster::orient_pixbuf(&source, transform)
            .ok_or_else(|| "Unsupported pixel format".to_string())?;
        let surface = raster::pixbuf_to_surface(&oriented)
            .ok_or_else(|| "Unsupported pixel format".to_string())?;
        let has_alpha = oriented.has_alpha();
        let raster = save_format_for_path(path).is_some();
        let is_jpeg = path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg"));
        let exif = if is_jpeg {
            read_exif(path)
        } else {
            ExifData::default()
        };
        *self.image.borrow_mut() = Some(LoadedImage {
            source,
            oriented,
            transform,
            raster,
            file_size,
            exif,
            animation,
        });
        self.animation_playing.set(animated);
        self.canvas.set_surface(surface, has_alpha);
        self.status_bar.set_visible(true);
        Ok(())
    }

    fn clear_image(&self) {
        self.animation_timer.cancel();
        self.animation_playing.set(false);
        *self.image.borrow_mut() = None;
        self.canvas.clear();
        self.stack.set_visible_child_name("empty");
        self.status_bar.set_visible(false);
        let mut state = self.info_state.get();
        if state.set_open(false) {
            self.info_state.set(state);
            self.info_revealer.set_reveal_child(false);
        }
        while let Some(child) = self.info_box.first_child() {
            self.info_box.remove(&child);
        }
        self.info_open_button.set_sensitive(false);
    }

    fn reset_empty_message(&self) {
        self.empty_title.set_text("Open an Image");
        self.empty_subtitle
            .set_text("Drop an image here or choose a file to start viewing");
    }

    fn advance_library(self: &Rc<Self>, delta: i32) {
        let changed = self.library.borrow_mut().step(delta);
        if changed {
            self.load_current();
        }
    }

    fn step(self: &Rc<Self>, delta: i32) {
        let was_active = self.stop_slideshow_for_user();
        self.advance_library(delta);
        if was_active {
            self.sync_ui();
        }
    }

    fn select_index(self: &Rc<Self>, index: usize) {
        let was_active = self.stop_slideshow_for_user();
        let changed = {
            let mut library = self.library.borrow_mut();
            if library.index() == index {
                false
            } else {
                library.select(index)
            }
        };
        if changed {
            self.load_current();
        } else {
            self.update_filmstrip_active();
            if was_active {
                self.sync_ui();
            }
        }
    }

    fn resume_animation_if_needed(self: &Rc<Self>) {
        if !self.animation_playing.get() || self.animation_timer.is_armed() {
            return;
        }
        let animated = self
            .image
            .borrow()
            .as_ref()
            .is_some_and(LoadedImage::is_animated);
        if animated {
            self.schedule_animation_frame();
        }
    }

    fn schedule_animation_frame(self: &Rc<Self>) {
        if !self.animation_playing.get() || self.animation_timer.is_armed() {
            return;
        }
        let delay = {
            let slot = self.image.borrow();
            let Some(image) = slot.as_ref() else {
                return;
            };
            let Some(playback) = image.animation.as_ref() else {
                return;
            };
            raster::frame_delay(playback.iter.delay_time())
        };
        let weak = Rc::downgrade(self);
        self.animation_timer.schedule(delay, move || {
            if let Some(window) = weak.upgrade() {
                window.on_animation_tick();
            }
        });
    }

    fn on_animation_tick(self: &Rc<Self>) {
        if !self.animation_playing.get() {
            return;
        }
        let (surface, has_alpha) = {
            let mut slot = self.image.borrow_mut();
            let Some(image) = slot.as_mut() else {
                return;
            };
            let Some(playback) = image.animation.as_mut() else {
                return;
            };
            let frame = raster::advance_animation(&playback.iter);
            let Some(oriented) = raster::orient_pixbuf(&frame, image.transform) else {
                return;
            };
            let Some(surface) = raster::pixbuf_to_surface(&oriented) else {
                return;
            };
            let has_alpha = oriented.has_alpha();
            image.source = frame;
            image.oriented = oriented;
            playback.frame = playback.frame.wrapping_add(1);
            (surface, has_alpha)
        };
        self.canvas.replace_surface(surface, has_alpha);
        self.schedule_animation_frame();
    }

    fn toggle_animation_playback(self: &Rc<Self>) {
        let animated = self
            .image
            .borrow()
            .as_ref()
            .is_some_and(LoadedImage::is_animated);
        if !animated {
            return;
        }
        let playing = !self.animation_playing.get();
        self.animation_playing.set(playing);
        if playing {
            self.schedule_animation_frame();
        } else {
            self.animation_timer.cancel();
        }
        self.sync_ui();
        if self.info_state.get().is_open() {
            self.refresh_info();
        }
    }

    fn toggle_fit_actual(&self) {
        self.canvas.toggle_fit_actual();
        self.sync_ui();
    }

    fn toggle_slideshow(self: &Rc<Self>) {
        if self.library.borrow().is_empty() || self.image.borrow().is_none() {
            return;
        }
        let mut state = self.slideshow.get();
        if state.is_active() {
            state.stop_for_user_action();
            self.slideshow.set(state);
            self.slideshow_timer.cancel();
        } else {
            state.start();
            self.slideshow.set(state);
            self.schedule_slideshow_tick();
        }
        self.sync_ui();
    }

    fn stop_slideshow(&self) {
        let mut state = self.slideshow.get();
        if state.stop() {
            self.slideshow.set(state);
        }
        self.slideshow_timer.cancel();
    }

    fn stop_slideshow_for_user(&self) -> bool {
        let mut state = self.slideshow.get();
        let was_active = state.stop_for_user_action();
        self.slideshow.set(state);
        self.slideshow_timer.cancel();
        was_active
    }

    fn schedule_slideshow_tick(self: &Rc<Self>) {
        if !self.slideshow.get().is_active() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.slideshow_timer
            .schedule(Duration::from_millis(SLIDESHOW_INTERVAL_MS), move || {
                if let Some(window) = weak.upgrade() {
                    window.on_slideshow_tick();
                }
            });
    }

    fn on_slideshow_tick(self: &Rc<Self>) {
        if !self.slideshow.get().is_active() {
            return;
        }
        self.advance_library(1);
        if self.slideshow.get().is_active() {
            self.schedule_slideshow_tick();
        }
    }

    fn set_wallpaper(&self) {
        if self.image.borrow().is_none() {
            return;
        }
        let Some(path) = self.library.borrow().current().map(Path::to_path_buf) else {
            return;
        };
        let path = path.canonicalize().unwrap_or(path);
        self.theme.set_wallpaper(Some(path));
        self.toast("Wallpaper updated");
    }

    fn toast(&self, message: &str) {
        self.toast_label.set_text(message);
        self.toast_revealer.set_reveal_child(true);
        let revealer = self.toast_revealer.clone();
        self.toast_timer
            .schedule(Duration::from_millis(VISUAL_TOAST_MS), move || {
                revealer.set_reveal_child(false);
            });
    }

    fn toggle_info(&self) {
        if self.image.borrow().is_none() {
            return;
        }
        let mut state = self.info_state.get();
        let open = state.toggle();
        self.info_state.set(state);
        if open {
            self.info_revealer.set_visible(true);
            self.info_revealer.set_reveal_child(true);
            self.refresh_info();
        } else {
            self.info_revealer.set_reveal_child(false);
        }
        self.sync_ui();
    }

    fn refresh_info(&self) {
        while let Some(child) = self.info_box.first_child() {
            self.info_box.remove(&child);
        }
        let Some(path) = self.library.borrow().current().map(Path::to_path_buf) else {
            return;
        };
        let Some((width, height, has_alpha, animated, playing, file_size, exif)) =
            self.image.borrow().as_ref().map(|image| {
                (
                    image.oriented.width(),
                    image.oriented.height(),
                    image.oriented.has_alpha(),
                    image.is_animated(),
                    self.animation_playing.get(),
                    image.file_size,
                    image.exif.clone(),
                )
            })
        else {
            return;
        };
        let modified = fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .map(format_modified_time)
            .unwrap_or_else(|| "Unknown".to_string());
        let name = file_label(&path);
        let folder = path
            .parent()
            .map(|parent| parent.display().to_string())
            .unwrap_or_default();
        add_info_section(&self.info_box, "File");
        add_info_row(&self.info_box, "Name", &name);
        add_info_row(&self.info_box, "Folder", &folder);
        add_info_row(&self.info_box, "Size", &format_file_size(file_size));
        add_info_row(&self.info_box, "Modified", &modified);

        let width_u32 = u32::try_from(width).unwrap_or(0);
        let height_u32 = u32::try_from(height).unwrap_or(0);
        add_info_section(&self.info_box, "Image");
        add_info_row(
            &self.info_box,
            "Dimensions",
            &format!("{width} × {height} px"),
        );
        add_info_row(
            &self.info_box,
            "Megapixels",
            &format_megapixels(width_u32, height_u32),
        );
        add_info_row(
            &self.info_box,
            "Aspect ratio",
            &format_aspect_ratio(width_u32, height_u32),
        );
        add_info_row(&self.info_box, "Format", &image_format_label(&path));
        add_info_row(
            &self.info_box,
            "Alpha channel",
            if has_alpha { "Yes" } else { "No" },
        );
        let animation_text = if animated {
            format!("Yes ({})", if playing { "playing" } else { "paused" })
        } else {
            "No".to_string()
        };
        add_info_row(&self.info_box, "Animated", &animation_text);

        if !exif.is_empty() {
            add_info_section(&self.info_box, "Camera");
            if let Some(make) = exif.make.as_deref() {
                add_info_row(&self.info_box, "Make", make);
            }
            if let Some(model) = exif.model.as_deref() {
                add_info_row(&self.info_box, "Model", model);
            }
            if let Some(date) = exif.date_time_original.as_deref() {
                add_info_row(&self.info_box, "Taken", date);
            }
            if let Some(orientation) = exif.orientation {
                let value = match orientation_label(orientation) {
                    Some(label) => format!("{orientation} · {label}"),
                    None => orientation.to_string(),
                };
                add_info_row(&self.info_box, "Orientation", &value);
            }
            if let Some(exposure) = exif.exposure_time.as_deref() {
                add_info_row(&self.info_box, "Exposure", exposure);
            }
            if let Some(f_number) = exif.f_number.as_deref() {
                add_info_row(&self.info_box, "Aperture", f_number);
            }
            if let Some(iso) = exif.iso {
                add_info_row(&self.info_box, "ISO", &iso.to_string());
            }
        }
    }

    fn open_current_in_files(&self) {
        let Some(path) = self.library.borrow().current().map(Path::to_path_buf) else {
            return;
        };
        glib::spawn_future_local(async move {
            launch_in_files(&path);
        });
    }

    fn toggle_filmstrip(self: &Rc<Self>) {
        if self.library.borrow().is_empty() && !self.filmstrip_visible.get() {
            return;
        }
        let visible = !self.filmstrip_visible.get();
        self.filmstrip_visible.set(visible);
        if visible {
            self.filmstrip_revealer.set_visible(true);
            self.filmstrip_revealer.set_reveal_child(true);
            self.rebuild_filmstrip();
        } else {
            self.filmstrip_revealer.set_reveal_child(false);
            self.clear_filmstrip();
        }
        self.sync_ui();
    }

    fn clear_filmstrip(&self) {
        self.filmstrip_generation
            .set(self.filmstrip_generation.get().wrapping_add(1));
        self.filmstrip_loader.cancel();
        self.filmstrip_pending.borrow_mut().clear();
        self.filmstrip_buttons.borrow_mut().clear();
        while let Some(child) = self.filmstrip_box.first_child() {
            self.filmstrip_box.remove(&child);
        }
    }

    fn rebuild_filmstrip(self: &Rc<Self>) {
        self.clear_filmstrip();
        if !self.filmstrip_visible.get() {
            return;
        }
        let (files, active) = {
            let library = self.library.borrow();
            (library.files().to_vec(), library.index())
        };
        if files.is_empty() {
            return;
        }
        let mut buttons = Vec::with_capacity(files.len());
        let mut pending = VecDeque::with_capacity(files.len());
        for (index, path) in files.into_iter().enumerate() {
            let button = Button::new();
            button.add_css_class("viewer-thumb");
            if index == active {
                button.add_css_class("viewer-thumb-active");
            }
            button.set_tooltip_text(Some(&file_label(&path)));
            button.set_valign(Align::Center);
            button.set_focus_on_click(false);
            let image = Image::new();
            image.set_size_request(FILMSTRIP_THUMB_WIDTH, FILMSTRIP_THUMB_HEIGHT);
            image.set_halign(Align::Center);
            image.set_valign(Align::Center);
            button.set_child(Some(&image));
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.select_index(index);
                }
            });
            self.filmstrip_box.append(&button);
            buttons.push(button);
            pending.push_back((path, image));
        }
        *self.filmstrip_buttons.borrow_mut() = buttons;
        *self.filmstrip_pending.borrow_mut() = pending;
        self.schedule_filmstrip_thumb();
    }

    fn schedule_filmstrip_thumb(self: &Rc<Self>) {
        if !self.filmstrip_visible.get() || self.filmstrip_pending.borrow().is_empty() {
            return;
        }
        let generation = self.filmstrip_generation.get();
        let weak = Rc::downgrade(self);
        self.filmstrip_loader.schedule(Duration::ZERO, move || {
            if let Some(window) = weak.upgrade() {
                window.load_next_filmstrip_thumb(generation);
            }
        });
    }

    fn load_next_filmstrip_thumb(self: &Rc<Self>, generation: u64) {
        if !self.filmstrip_visible.get() || self.filmstrip_generation.get() != generation {
            return;
        }
        let job = self.filmstrip_pending.borrow_mut().pop_front();
        let Some((path, image)) = job else {
            return;
        };
        if let Some(pixbuf) =
            raster::load_thumbnail(&path, FILMSTRIP_THUMB_WIDTH, FILMSTRIP_THUMB_HEIGHT)
            && let Some(texture) = raster::pixbuf_to_memory_texture(&pixbuf)
        {
            image.set_paintable(Some(&texture));
        }
        self.schedule_filmstrip_thumb();
    }

    fn update_filmstrip_active(&self) {
        let active = self.library.borrow().index();
        for (index, button) in self.filmstrip_buttons.borrow().iter().enumerate() {
            if index == active {
                button.add_css_class("viewer-thumb-active");
            } else {
                button.remove_css_class("viewer-thumb-active");
            }
        }
    }

    fn sync_ui(&self) {
        let has_image = self.image.borrow().is_some();
        let count = self.library.borrow().len();
        self.prev_button.set_sensitive(count > 1);
        self.next_button.set_sensitive(count > 1);
        for button in [
            &self.zoom_out_button,
            &self.zoom_in_button,
            &self.fit_button,
            &self.actual_button,
            &self.rotate_left_button,
            &self.rotate_right_button,
            &self.flip_horizontal_button,
            &self.flip_vertical_button,
            &self.save_copy_button,
            &self.copy_button,
            &self.trash_button,
            &self.wallpaper_button,
            &self.info_button,
            &self.filmstrip_button,
            &self.fullscreen_button,
        ] {
            button.set_sensitive(has_image);
        }
        self.save_button.set_sensitive(
            has_image
                && self
                    .image
                    .borrow()
                    .as_ref()
                    .is_some_and(|image| image.raster),
        );
        self.drag_handle.set_sensitive(has_image);
        self.zoom_slider.set_sensitive(has_image);
        self.info_open_button.set_sensitive(has_image);
        if self.info_state.get().is_open() {
            self.info_button.add_css_class("viewer-tool-active");
        } else {
            self.info_button.remove_css_class("viewer-tool-active");
        }
        if self.filmstrip_visible.get() {
            self.filmstrip_button.add_css_class("viewer-tool-active");
        } else {
            self.filmstrip_button.remove_css_class("viewer-tool-active");
        }

        let animated = self
            .image
            .borrow()
            .as_ref()
            .is_some_and(LoadedImage::is_animated);
        let playing = self.animation_playing.get();
        self.play_pause_button.set_visible(animated);
        self.play_pause_button.set_sensitive(animated);
        if animated {
            if playing {
                self.play_pause_button
                    .set_icon_name("media-playback-pause-symbolic");
                self.play_pause_button
                    .set_tooltip_text(Some("Pause animation (Space)"));
                self.status_animation.set_text("Playing");
            } else {
                self.play_pause_button
                    .set_icon_name("media-playback-start-symbolic");
                self.play_pause_button
                    .set_tooltip_text(Some("Play animation (Space)"));
                self.status_animation.set_text("Paused");
            }
            self.status_animation.set_visible(true);
        } else {
            self.status_animation.set_text("");
            self.status_animation.set_visible(false);
        }
        let slideshow_active = self.slideshow.get().is_active() && has_image;
        self.status_slideshow.set_visible(slideshow_active);
        self.status_slideshow
            .set_text(if slideshow_active { "Slideshow" } else { "" });

        if has_image {
            let scale = self.canvas.scale();
            let filename = self
                .library
                .borrow()
                .current()
                .map(file_label)
                .unwrap_or_default();
            let index = {
                let library = self.library.borrow();
                format!("{} / {}", library.index() + 1, library.len())
            };
            if let Some(image) = self.image.borrow().as_ref() {
                self.status_filename.set_text(&filename);
                self.status_dimensions.set_text(&format!(
                    "{} × {} px",
                    image.oriented.width(),
                    image.oriented.height()
                ));
                self.status_size
                    .set_text(&format_file_size(image.file_size));
            }
            self.status_zoom
                .set_text(&format!("{}%", (scale * 100.0).round() as i64));
            self.status_index.set_text(&index);
            self.status_bar.set_visible(true);

            self.syncing_slider.set(true);
            self.zoom_slider.set_value(zoom_to_slider(scale));
            self.syncing_slider.set(false);
        } else {
            self.status_bar.set_visible(false);
            self.status_filename.set_text("");
            self.status_dimensions.set_text("");
            self.status_size.set_text("");
            self.status_zoom.set_text("");
            self.status_index.set_text("");
            self.syncing_slider.set(true);
            self.zoom_slider.set_value(0.0);
            self.syncing_slider.set(false);
        }
    }

    fn update_transform(&self, change: impl FnOnce(Transform) -> Transform) {
        let (surface, has_alpha) = {
            let mut slot = self.image.borrow_mut();
            let Some(image) = slot.as_mut() else {
                return;
            };
            let next_transform = change(image.transform);
            if next_transform == image.transform {
                return;
            }
            let Some(oriented) = raster::orient_pixbuf(&image.source, next_transform) else {
                return;
            };
            let Some(surface) = raster::pixbuf_to_surface(&oriented) else {
                return;
            };
            let has_alpha = oriented.has_alpha();
            image.oriented = oriented;
            image.transform = next_transform;
            (surface, has_alpha)
        };
        self.canvas.replace_surface(surface, has_alpha);
        self.sync_ui();
        if self.info_state.get().is_open() {
            self.refresh_info();
        }
    }

    fn rotate_left(&self) {
        self.update_transform(Transform::rotate_left);
    }

    fn rotate_right(&self) {
        self.update_transform(Transform::rotate_right);
    }

    fn flip_horizontal(&self) {
        self.update_transform(Transform::flip_horizontal);
    }

    fn flip_vertical(&self) {
        self.update_transform(Transform::flip_vertical);
    }

    fn current_pixbuf(&self) -> Option<Pixbuf> {
        self.image
            .borrow()
            .as_ref()
            .map(|image| image.oriented.clone())
    }

    fn copy_image(&self) {
        let Some(pixbuf) = self.current_pixbuf() else {
            return;
        };
        let _ = raster::copy_to_clipboard(&pixbuf);
    }

    fn save_current(&self) {
        let Some(path) = self.library.borrow().current().map(Path::to_path_buf) else {
            return;
        };
        let Some(format) = save_format_for_path(&path) else {
            self.show_error_dialog(
                "Save Unavailable",
                "Saving is only available for raster image formats.",
            );
            return;
        };
        let Some(pixbuf) = self.current_pixbuf() else {
            return;
        };
        match raster::save_pixbuf(&pixbuf, &path, format) {
            Ok(()) => {
                if let Some(image) = self.image.borrow_mut().as_mut() {
                    image.file_size = fs::metadata(&path)
                        .map(|meta| meta.len())
                        .unwrap_or(image.file_size);
                }
                self.sync_ui();
                if self.info_state.get().is_open() {
                    self.refresh_info();
                }
            }
            Err(error) => self.show_error_dialog("Could Not Save Image", &error),
        }
    }

    fn save_copy_to(&self, chosen: &Path) {
        let Some(pixbuf) = self.current_pixbuf() else {
            return;
        };
        let (target, format) = resolve_save_target(chosen);
        if let Err(error) = raster::save_pixbuf(&pixbuf, &target, format) {
            self.show_error_dialog("Could Not Save Copy", &error);
        }
    }

    fn choose_image(self: &Rc<Self>) {
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::OpenFiles);
        picker.set_title("Open Image");
        let patterns = IMAGE_EXTENSIONS
            .iter()
            .map(|ext| format!("*.{ext}"))
            .collect();
        picker.set_filters(&[TupaiFileFilter {
            label: "Images".to_string(),
            patterns,
        }]);
        if let Some(parent) = self
            .library
            .borrow()
            .current()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
        {
            picker.set_initial_folder(&parent);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            if let Some(window) = weak.upgrade() {
                window.open_path(&path);
            }
        });
        picker.present();
    }

    fn save_copy_dialog(self: &Rc<Self>) {
        if self.image.borrow().is_none() {
            return;
        }
        let Some(path) = self.library.borrow().current().map(Path::to_path_buf) else {
            return;
        };
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::SaveFile);
        picker.set_title("Save a Copy");
        picker.set_filters(&[TupaiFileFilter {
            label: "PNG image".to_string(),
            patterns: vec!["*.png".to_string()],
        }]);
        if let Some(parent) = path.parent() {
            picker.set_initial_folder(parent);
        }
        if let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        {
            picker.set_initial_name(&name);
        }
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(chosen) = paths.into_iter().next() else {
                return;
            };
            if let Some(window) = weak.upgrade() {
                window.save_copy_to(&chosen);
            }
        });
        picker.present();
    }

    fn confirm_trash(self: &Rc<Self>) {
        if self.image.borrow().is_none() {
            return;
        }
        let Some(path) = self.library.borrow().current().map(Path::to_path_buf) else {
            return;
        };
        let name = file_label(&path);
        let dialog = TupaiDialog::new(Some(self.window.window()), "Move to Trash", 420, 200);
        dialog.set_min_size(380, 170);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 12);
        body.set_margin_top(8);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let label = Label::new(Some(&format!("Move “{name}” to the trash?")));
        label.set_wrap(true);
        label.set_halign(Align::Start);
        label.set_xalign(0.0);
        body.append(&label);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(tupai::style::SECONDARY);
        let accept = Button::with_label("Move to Trash");
        accept.add_css_class(tupai::style::DESTRUCTIVE);
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        {
            let dialog = dialog.clone();
            let weak = Rc::downgrade(self);
            let path = path.clone();
            accept.connect_clicked(move |_| {
                dialog.close();
                if let Some(window) = weak.upgrade() {
                    window.trash_path(&path);
                }
            });
        }
        {
            let key_dialog = dialog.clone();
            let key = EventControllerKey::new();
            key.set_propagation_phase(PropagationPhase::Capture);
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gdk::Key::Escape {
                    key_dialog.close();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            dialog.window().add_controller(key);
        }
        dialog.add_action(&cancel);
        dialog.add_action(&accept);
        dialog.present();
    }

    fn trash_path(self: &Rc<Self>, path: &Path) {
        match gio::File::for_path(path).trash(gio::Cancellable::NONE) {
            Ok(()) => {
                self.stop_slideshow_for_user();
                {
                    let mut library = self.library.borrow_mut();
                    if library.current() == Some(path) {
                        let _ = library.remove_current();
                    } else if let Some(index) = library
                        .files()
                        .iter()
                        .position(|candidate| candidate == path)
                        && library.select(index)
                    {
                        let _ = library.remove_current();
                    }
                }
                self.load_current();
                if self.filmstrip_visible.get() {
                    self.rebuild_filmstrip();
                }
            }
            Err(error) => self.show_error_dialog("Could Not Move to Trash", &error.to_string()),
        }
    }

    fn show_error_dialog(&self, title: &str, body_text: &str) {
        let dialog = TupaiDialog::new(Some(self.window.window()), title, 420, 190);
        dialog.set_min_size(360, 160);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 12);
        body.set_margin_top(8);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let label = Label::new(Some(body_text));
        label.set_wrap(true);
        label.set_halign(Align::Start);
        label.set_xalign(0.0);
        body.append(&label);
        dialog.content().append(&body);

        let close = Button::with_label("Close");
        close.add_css_class(tupai::style::PRIMARY);
        {
            let dialog = dialog.clone();
            close.connect_clicked(move |_| dialog.close());
        }
        {
            let key_dialog = dialog.clone();
            let key = EventControllerKey::new();
            key.set_propagation_phase(PropagationPhase::Capture);
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gdk::Key::Escape {
                    key_dialog.close();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            dialog.window().add_controller(key);
        }
        dialog.add_action(&close);
        dialog.present();
    }

    fn set_fullscreen(&self, fullscreen: bool) {
        if fullscreen {
            self.window.window().fullscreen();
            self.fullscreen_button
                .set_icon_name("view-restore-symbolic");
            self.fullscreen_button
                .set_tooltip_text(Some("Exit fullscreen (F11)"));
        } else {
            self.window.window().unfullscreen();
            self.fullscreen_button
                .set_icon_name("view-fullscreen-symbolic");
            self.fullscreen_button
                .set_tooltip_text(Some("Fullscreen (F11)"));
        }
    }

    fn toggle_fullscreen(&self) {
        let active = !self.window.window().is_fullscreen();
        self.set_fullscreen(active);
    }

    fn handle_key(
        self: &Rc<Self>,
        keyval: gdk::Key,
        state: gdk::ModifierType,
    ) -> glib::Propagation {
        use gdk::Key;
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let handled = match keyval {
            Key::o | Key::O if ctrl => {
                self.choose_image();
                true
            }
            Key::c | Key::C if ctrl => {
                self.copy_image();
                true
            }
            Key::Left | Key::KP_Left | Key::Page_Up | Key::KP_Page_Up if !ctrl => {
                self.step(-1);
                true
            }
            Key::Right | Key::KP_Right | Key::Page_Down | Key::KP_Page_Down if !ctrl => {
                self.step(1);
                true
            }
            Key::plus | Key::equal | Key::KP_Add => {
                self.canvas.zoom_in();
                self.sync_ui();
                true
            }
            Key::minus | Key::KP_Subtract => {
                self.canvas.zoom_out();
                self.sync_ui();
                true
            }
            Key::_0 | Key::KP_0 => {
                self.canvas.set_actual();
                self.sync_ui();
                true
            }
            Key::f | Key::F if !ctrl => {
                self.canvas.set_fit();
                self.sync_ui();
                true
            }
            Key::r | Key::R if !ctrl => {
                if shift || keyval == Key::R {
                    self.rotate_left();
                } else {
                    self.rotate_right();
                }
                true
            }
            Key::F5 => {
                self.toggle_slideshow();
                true
            }
            Key::space if !ctrl => {
                if self.slideshow.get().is_active() {
                    self.stop_slideshow_for_user();
                    self.sync_ui();
                    true
                } else if self
                    .image
                    .borrow()
                    .as_ref()
                    .is_some_and(LoadedImage::is_animated)
                {
                    self.toggle_animation_playback();
                    true
                } else {
                    false
                }
            }
            Key::i | Key::I if !ctrl => {
                self.toggle_info();
                true
            }
            Key::t | Key::T if !ctrl => {
                self.toggle_filmstrip();
                true
            }
            Key::F11 => {
                self.toggle_fullscreen();
                true
            }
            Key::Delete | Key::KP_Delete => {
                self.confirm_trash();
                true
            }
            Key::Escape => {
                if self.slideshow.get().is_active() {
                    self.stop_slideshow_for_user();
                    self.sync_ui();
                } else if self.window.window().is_fullscreen() {
                    self.set_fullscreen(false);
                } else {
                    self.window.window().close();
                }
                true
            }
            _ => false,
        };
        if handled {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    }
}

/// The current image as an absolute local path, if it still exists.
impl ViewerWindow {
    fn current_local_path(&self) -> Option<PathBuf> {
        if self.image.borrow().is_none() {
            return None;
        }
        let path = self.library.borrow().current().map(Path::to_path_buf)?;
        let path = if path.is_absolute() {
            path
        } else {
            std::path::absolute(&path).ok()?
        };
        path.is_file().then_some(path)
    }
}

/// Builds the clipboard/drag payload for one local image file.
///
/// The primary flavour is a `GdkFileList` file payload so Files and other GTK
/// apps receive the actual file, with `text/uri-list` for URI-only targets.
fn file_drag_provider(path: &Path) -> gdk::ContentProvider {
    let file = gio::File::for_path(path);
    let list = gdk::FileList::from_array(&[file.clone()]);
    let uri = file.uri();
    let uri_list = glib::Bytes::from_owned(format!("{uri}\r\n").into_bytes());
    gdk::ContentProvider::new_union(&[
        gdk::ContentProvider::for_value(&list.to_value()),
        gdk::ContentProvider::for_bytes("text/uri-list", &uri_list),
    ])
}

/// First existing local file in a dropped `GdkFileList` value.
fn dropped_image_path(value: &glib::Value) -> Option<PathBuf> {
    let list = value.get::<gdk::FileList>().ok()?;
    list.files()
        .into_iter()
        .filter_map(|file| file.path())
        .find(|path| path.is_file())
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn format_modified_time(time: SystemTime) -> String {
    let Ok(duration) = time.duration_since(UNIX_EPOCH) else {
        return "Unknown".to_string();
    };
    let Ok(seconds) = i64::try_from(duration.as_secs()) else {
        return "Unknown".to_string();
    };
    glib::DateTime::from_unix_local(seconds)
        .ok()
        .and_then(|datetime| datetime.format("%Y-%m-%d %H:%M").ok())
        .map(|text| text.to_string())
        .unwrap_or_else(|| "Unknown".to_string())
}

fn add_info_section(container: &GtkBox, title: &str) {
    let label = Label::new(Some(title));
    label.add_css_class("viewer-info-section");
    label.set_halign(Align::Start);
    container.append(&label);
}

fn add_info_row(container: &GtkBox, key: &str, value: &str) {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.add_css_class("viewer-info-row");
    let key_label = Label::new(Some(key));
    key_label.add_css_class("viewer-info-key");
    key_label.set_halign(Align::Start);
    key_label.set_valign(Align::Start);
    key_label.set_size_request(92, -1);
    let value_label = Label::new(Some(value));
    value_label.add_css_class("viewer-info-value");
    value_label.set_halign(Align::Start);
    value_label.set_hexpand(true);
    value_label.set_wrap(true);
    value_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    value_label.set_selectable(true);
    value_label.set_xalign(0.0);
    row.append(&key_label);
    row.append(&value_label);
    container.append(&row);
}

fn launch_in_files(path: &Path) {
    let files_program = OsString::from("delima-files");
    let select = OsString::from("--select");
    let target = path.as_os_str().to_os_string();
    let argv = [
        files_program.as_os_str(),
        select.as_os_str(),
        target.as_os_str(),
    ];
    let flags = gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE;
    if gio::SubprocessLauncher::new(flags).spawn(&argv).is_ok() {
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    let xdg_program = OsString::from("xdg-open");
    let parent_target = parent.as_os_str().to_os_string();
    let fallback = [xdg_program.as_os_str(), parent_target.as_os_str()];
    let _ = gio::SubprocessLauncher::new(flags).spawn(&fallback);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gdk_pixbuf::{Colorspace, Pixbuf};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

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
            let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "delima-viewer-ui-{tag}-{}-{nanos}-{count}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create fixture dir");
            let config = dir.join("appearance.conf");
            Self { dir, config }
        }

        fn png(&self, name: &str, width: i32, height: i32) -> PathBuf {
            let pixbuf =
                Pixbuf::new(Colorspace::Rgb, true, 8, width, height).expect("create pixbuf");
            pixbuf.fill(0x3366ccff);
            let bytes = pixbuf
                .save_to_bufferv("png", &[])
                .expect("encode fixture png");
            let path = self.dir.join(name);
            fs::write(&path, bytes).expect("write fixture png");
            path
        }

        fn animated_gif(&self, name: &str) -> PathBuf {
            // A 1x1 GIF89a with two 100 ms frames.
            const GIF: &[u8] = &[
                0x47, 0x49, 0x46, 0x38, 0x39, 0x61, // GIF89a
                0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, // logical screen
                0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, // global palette
                0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0',
                0x03, 0x01, 0x00, 0x00, 0x00, // loop forever
                0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00, // frame 1 delay
                0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, // image 1
                0x02, 0x02, 0x44, 0x01, 0x00, 0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x2C,
                0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, // image 2
                0x02, 0x02, 0x4C, 0x01, 0x00, 0x3B,
            ];
            let path = self.dir.join(name);
            fs::write(&path, GIF).expect("write fixture gif");
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn build_window(tag: &str, initial: Option<&Path>) -> (Rc<ViewerWindow>, Fixture) {
        let fixture = Fixture::new(tag);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaViewerTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);
        let window = ViewerWindow::new(&application, &theme, initial);
        (window, fixture)
    }

    #[gtk::test]
    fn empty_window_shows_open_state() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let (window, _fixture) = build_window("empty", None);
        assert_eq!(window.stack.visible_child_name().as_deref(), Some("empty"));
        assert!(!window.status_bar.is_visible());
        assert!(!window.prev_button.is_sensitive());
        assert!(!window.next_button.is_sensitive());
        assert!(!window.save_button.is_sensitive());
        assert!(!window.copy_button.is_sensitive());
        assert!(!window.wallpaper_button.is_sensitive());
        assert!(!window.info_button.is_sensitive());
        assert!(!window.filmstrip_button.is_sensitive());
        assert!(!window.info_revealer.reveals_child());
        assert!(!window.filmstrip_revealer.reveals_child());
        assert!(!window.play_pause_button.is_visible());
        assert!(!window.status_animation.is_visible());
        assert_eq!(window.empty_title.text(), "Open an Image");
        assert_eq!(window.library_len(), 0);
    }

    #[gtk::test]
    fn opening_image_updates_view_status_and_transforms() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("image");
        let first = fixture.png("a.png", 4, 4);
        let second = fixture.png("b.png", 2, 3);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaViewerTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);

        let window = ViewerWindow::new(&application, &theme, Some(&second));
        window.present();
        assert_eq!(window.stack.visible_child_name().as_deref(), Some("viewer"));
        assert!(window.status_bar.is_visible());
        assert_eq!(window.library_len(), 2);
        assert_eq!(window.current_path(), Some(second.clone()));
        assert_eq!(window.current_dimensions(), Some((2, 3)));
        assert_eq!(window.status_filename.text(), "b.png");
        assert_eq!(window.status_dimensions.text(), "2 × 3 px");
        assert!(window.status_size.text().ends_with(" B"));
        assert_eq!(window.status_index.text(), "2 / 2");
        assert!(window.prev_button.is_sensitive());
        assert!(window.next_button.is_sensitive());
        assert!(window.rotate_right_button.is_sensitive());
        assert!(window.copy_button.is_sensitive());
        assert_eq!(window.status_zoom.text(), "100%");

        // Non-destructive rotation swaps the reported dimensions.
        window.rotate_right();
        assert_eq!(
            window.current_transform(),
            Some(Transform::default().rotate_right())
        );
        assert_eq!(window.current_dimensions(), Some((3, 2)));
        assert_eq!(window.status_dimensions.text(), "3 × 2 px");
        window.rotate_left();
        assert_eq!(window.current_dimensions(), Some((2, 3)));
        window.flip_horizontal();
        assert_eq!(
            window.current_transform(),
            Some(Transform::default().flip_horizontal())
        );
        window.flip_vertical();
        let transform = window.current_transform().expect("transform");
        assert_eq!(transform.rotation(), 2);
        assert!(!transform.flipped());

        // Navigation wraps to the sibling image and updates the status strip.
        window.step(1);
        assert_eq!(window.current_path(), Some(first));
        assert_eq!(window.status_filename.text(), "a.png");
        assert_eq!(window.status_dimensions.text(), "4 × 4 px");
        assert_eq!(window.status_index.text(), "1 / 2");
        assert_eq!(window.current_transform(), Some(Transform::default()));
    }

    #[gtk::test]
    fn unreadable_file_shows_error_state() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("error");
        let broken = fixture.dir.join("broken.png");
        fs::write(&broken, b"not an image").expect("write broken fixture");
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaViewerTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);

        let window = ViewerWindow::new(&application, &theme, Some(&broken));
        assert_eq!(window.stack.visible_child_name().as_deref(), Some("empty"));
        assert!(!window.status_bar.is_visible());
        assert!(window.empty_title.text().starts_with("Could Not Open"));
        assert!(!window.copy_button.is_sensitive());
    }

    #[gtk::test]
    fn wallpaper_info_filmstrip_and_slideshow_behave() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("features");
        let first = fixture.png("a.png", 4, 3);
        let second = fixture.png("b.png", 2, 2);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaViewerTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);

        let window = ViewerWindow::new(&application, &theme, Some(&second));
        window.present();
        assert!(window.wallpaper_button.is_sensitive());
        assert!(window.info_button.is_sensitive());
        assert!(window.filmstrip_button.is_sensitive());
        assert!(!window.info_revealer.reveals_child());
        assert!(!window.filmstrip_revealer.reveals_child());
        assert!(window.filmstrip_buttons.borrow().is_empty());
        assert!(!window.play_pause_button.is_visible());
        assert!(!window.status_animation.is_visible());

        // Wallpaper updates the shared theme and shows the toast.
        window.set_wallpaper();
        assert_eq!(
            window.theme.wallpaper(),
            Some(second.canonicalize().expect("canonical path"))
        );
        assert_eq!(window.toast_label.text(), "Wallpaper updated");
        assert!(window.toast_revealer.reveals_child());

        // Info drawer toggles and fills the properties rows.
        window.toggle_info();
        assert!(window.info_revealer.reveals_child());
        assert!(window.info_state.get().is_open());
        let first_row = window.info_box.first_child().expect("info section");
        let section = first_row.downcast::<Label>().expect("section label");
        assert_eq!(section.text(), "File");
        window.toggle_info();
        assert!(!window.info_revealer.reveals_child());
        assert!(!window.info_state.get().is_open());

        // Filmstrip is built only when toggled on, highlights the current
        // image and jumps to the clicked sibling.
        window.toggle_filmstrip();
        assert!(window.filmstrip_revealer.reveals_child());
        assert_eq!(window.filmstrip_buttons.borrow().len(), 2);
        assert_eq!(window.filmstrip_box.observe_children().n_items(), 2);
        {
            let buttons = window.filmstrip_buttons.borrow();
            assert!(!buttons[0].has_css_class("viewer-thumb-active"));
            assert!(buttons[1].has_css_class("viewer-thumb-active"));
        }
        window.select_index(0);
        assert_eq!(window.current_path(), Some(first.clone()));
        assert!(window.filmstrip_buttons.borrow()[0].has_css_class("viewer-thumb-active"));
        window.toggle_filmstrip();
        assert!(!window.filmstrip_revealer.reveals_child());
        assert!(window.filmstrip_buttons.borrow().is_empty());
        assert_eq!(window.filmstrip_box.observe_children().n_items(), 0);

        // Slideshow F5 starts it; navigation, Space and Escape stop it.
        assert_eq!(
            window.handle_key(gdk::Key::F5, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        assert!(window.slideshow.get().is_active());
        assert!(window.status_slideshow.is_visible());
        window.handle_key(gdk::Key::Right, gdk::ModifierType::empty());
        assert!(!window.slideshow.get().is_active());
        assert!(!window.status_slideshow.is_visible());

        window.toggle_slideshow();
        assert!(window.slideshow.get().is_active());
        window.handle_key(gdk::Key::space, gdk::ModifierType::empty());
        assert!(!window.slideshow.get().is_active());

        window.toggle_slideshow();
        assert!(window.slideshow.get().is_active());
        window.handle_key(gdk::Key::Escape, gdk::ModifierType::empty());
        assert!(!window.slideshow.get().is_active());
    }

    #[gtk::test]
    fn animated_gif_plays_pauses_and_cancels_on_image_switch() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("animated");
        let gif = fixture.animated_gif("anim.gif");
        let png = fixture.png("z.png", 2, 2);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaViewerTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);

        let window = ViewerWindow::new(&application, &theme, Some(&gif));
        window.present();
        assert_eq!(window.current_path(), Some(gif));
        assert!(window.play_pause_button.is_visible());
        assert!(window.status_animation.is_visible());
        assert_eq!(window.status_animation.text(), "Playing");
        assert!(window.animation_playing.get());
        assert!(window.animation_timer.is_armed());

        window.handle_key(gdk::Key::space, gdk::ModifierType::empty());
        assert!(!window.animation_playing.get());
        assert!(!window.animation_timer.is_armed());
        assert_eq!(window.status_animation.text(), "Paused");

        window.handle_key(gdk::Key::space, gdk::ModifierType::empty());
        assert!(window.animation_playing.get());
        assert!(window.animation_timer.is_armed());

        window.step(1);
        assert_eq!(window.current_path(), Some(png));
        assert!(!window.animation_playing.get());
        assert!(!window.animation_timer.is_armed());
        assert!(!window.play_pause_button.is_visible());
        assert!(!window.status_animation.is_visible());
    }

    #[gtk::test]
    fn closed_info_panel_does_not_reserve_horizontal_space() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("layout");
        let image = fixture.png("layout.png", 64, 48);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaViewerTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);
        let window = ViewerWindow::new(&application, &theme, Some(&image));
        window.window.window().set_default_size(900, 600);
        window.present();

        let context = glib::MainContext::default();
        let pump_until = |ready: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                while context.pending() {
                    let _ = context.iteration(false);
                }
                if ready() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            ready()
        };

        assert!(pump_until(&|| {
            window.window.window().width() > 0
                && window.canvas.widget().width() >= window.window.window().width() - 48
        }));
        let window_width = window.window.window().width();
        let closed_width = window.canvas.widget().width();
        assert!(!window.info_revealer.is_visible());
        assert!(!window.info_revealer.reveals_child());
        assert!(
            closed_width >= window_width - 48,
            "closed canvas {closed_width} does not fill window {window_width}"
        );

        window.toggle_info();
        assert!(window.info_revealer.is_visible());
        assert!(window.info_revealer.reveals_child());
        assert!(pump_until(&|| {
            window.info_revealer.is_child_revealed()
                && window.canvas.widget().width() <= closed_width - 200
        }));
        let open_width = window.canvas.widget().width();
        assert!(
            open_width <= closed_width - 200,
            "open canvas {open_width} did not shrink from {closed_width}"
        );

        window.toggle_info();
        assert!(!window.info_revealer.reveals_child());
        assert!(pump_until(&|| {
            !window.info_revealer.is_visible()
                && window.canvas.widget().width() >= window_width - 48
        }));
        let reclosed_width = window.canvas.widget().width();
        assert!(
            reclosed_width >= window_width - 48,
            "reclosed canvas {reclosed_width} did not reclaim window {window_width}"
        );
    }

    #[gtk::test]
    fn drag_handle_offers_copy_only_file_payload_for_current_image() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("drag-out");
        let image = fixture.png("image with space ü.png", 8, 6);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaViewerTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);

        let window = ViewerWindow::new(&application, &theme, Some(&image));
        assert!(window.drag_handle.is_sensitive());
        assert_eq!(window.current_local_path(), Some(image.clone()));

        let controllers = window.drag_handle.observe_controllers();
        let mut drag_sources = Vec::new();
        for index in 0..controllers.n_items() {
            if let Some(controller) = controllers.item(index)
                && let Ok(source) = controller.downcast::<gtk::DragSource>()
            {
                drag_sources.push(source);
            }
        }
        assert_eq!(drag_sources.len(), 1, "drag handle owns one DragSource");
        let actions = drag_sources[0].actions();
        assert_eq!(actions, gdk::DragAction::COPY);
        assert_eq!(actions & gdk::DragAction::MOVE, gdk::DragAction::empty());

        let provider = file_drag_provider(&image);
        let formats = provider.formats();
        assert!(formats.contains_type(gdk::FileList::static_type()));
        assert!(formats.contain_mime_type("text/uri-list"));

        let list = gdk::FileList::from_array(&[gio::File::for_path(&image)]);
        let value = list.to_value();
        assert_eq!(dropped_image_path(&value), Some(image.clone()));

        // Without an image the handle is disabled and yields no payload.
        window.clear_image();
        window.sync_ui();
        assert!(!window.drag_handle.is_sensitive());
        assert_eq!(window.current_local_path(), None);
    }

    #[gtk::test]
    fn canvas_pan_gesture_still_pans_a_zoomed_image_without_a_drag_source() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let fixture = Fixture::new("pan");
        let image = fixture.png("pan.png", 400, 300);
        let theme = ThemeManager::install_with_path(fixture.config.clone());
        let count = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let application = gtk::Application::builder()
            .application_id(format!("io.delima.DelimaViewerTest{count}"))
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = application.register(gio::Cancellable::NONE);
        let window = ViewerWindow::new(&application, &theme, Some(&image));
        window.present();

        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while window.canvas.viewport_size().0 <= 0.0 && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(window.canvas.viewport_size().0 > 0.0, "canvas must draw");

        window.canvas.set_zoom(4.0);
        let mut drag = None;
        let controllers = window.canvas.widget().observe_controllers();
        for index in 0..controllers.n_items() {
            if let Some(controller) = controllers.item(index) {
                assert!(
                    !controller.is::<gtk::DragSource>(),
                    "canvas must not carry an outbound DragSource"
                );
                if let Ok(gesture) = controller.downcast::<gtk::GestureDrag>() {
                    drag = Some(gesture);
                }
            }
        }
        let drag = drag.expect("canvas pan gesture controller");
        drag.emit_by_name::<()>("drag-begin", &[&0.0_f64, &0.0_f64]);
        drag.emit_by_name::<()>("drag-update", &[&120.0_f64, &80.0_f64]);
        let pan = window.canvas.pan_offset();
        assert_eq!(pan, (120.0, 80.0), "dragging the canvas must still pan");
    }

    #[gtk::test]
    fn managed_timer_cancellation_never_removes_a_fired_source() {
        if gtk::init().is_err() {
            return;
        }
        let timer = ManagedTimer::new();
        let fired = Rc::new(Cell::new(0u32));
        let fired_callback = Rc::clone(&fired);
        timer.schedule(Duration::ZERO, move || {
            fired_callback.set(fired_callback.get() + 1);
        });
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while fired.get() == 0 && std::time::Instant::now() < deadline {
            let _ = context.iteration(false);
        }
        assert_eq!(fired.get(), 1);
        // The fired one-shot source must already be forgotten.
        timer.cancel();
        timer.cancel();
        assert!(!timer.is_armed());

        // Cancelling an active timer removes it cleanly and never fires.
        let later = Rc::new(Cell::new(0u32));
        let later_callback = Rc::clone(&later);
        timer.schedule(Duration::from_millis(10), move || {
            later_callback.set(later_callback.get() + 1);
        });
        assert!(timer.is_armed());
        timer.cancel();
        let deadline = std::time::Instant::now() + Duration::from_millis(60);
        while std::time::Instant::now() < deadline {
            let _ = context.iteration(false);
        }
        assert_eq!(later.get(), 0);
        assert!(!timer.is_armed());
    }
}
