//! GTK4/Tupai window for DELIMA Paint: toolbar, canvas, layer inspector,
//! pointer/stylus input, dirty-tile rendering and file workflows.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use delima_paint::document::{BlendMode, Document, LayerId, MAX_DIMENSION};
use delima_paint::draft::DraftStore;
use delima_paint::effects::ImageEffects;
use delima_paint::model::{
    APP_NAME, BRUSH_PRESETS, DirtyChoice, FillReference, GradientMode, MOUSE_PRESSURE,
    PNG_EXTENSION, PROJECT_EXTENSION, PaintError, PaintState, PendingAction,
    STYLUS_FALLBACK_PRESSURE, StrokeUpdate, TOOL_BRUSH, TOOL_ERASER, TOOL_EYEDROPPER, TOOL_FILL,
    TOOL_GRADIENT, TOOL_PAN, TOOL_SELECT_FREEHAND, TOOL_SELECT_RECT, TOOL_TRANSFORM, Tool,
    resolve_png_path, resolve_project_path,
};
use delima_paint::png::ExportOptions;
use delima_paint::renderer::{DirtyTileTracker, TileCache};
use delima_paint::selection::SelectionShape;
use delima_paint::stroke::StabilizationMode;
use delima_paint::tile::{TILE_BYTES, TILE_SIZE, TileCoord};
use delima_paint::view::{ViewTransform, ZOOM_STEP};
use gtk::cairo;
use gtk::gdk;
use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib::{self, Propagation};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, CssProvider, DrawingArea, DropDown, DropTarget,
    Entry, EventControllerKey, EventControllerMotion, EventControllerScroll,
    EventControllerScrollFlags, GestureDrag, GestureStylus, Image, Label, Orientation, PolicyType,
    Popover, Scale, ScrolledWindow, Separator, Stack, Window,
};
use tupai::{
    DrawingColor, ThemeManager, TupaiColorButton, TupaiColorPicker, TupaiDialog, TupaiFileFilter,
    TupaiFilePicker, TupaiFilePickerMode, TupaiInspector, TupaiPalette, TupaiToolRail, TupaiWindow,
    context_menu, style,
};

const APP_CSS: &str = include_str!("style.css");
const DRAFT_DELAY_MS: u64 = 900;
const DEFAULT_DOC_WIDTH: f64 = 1024.0;
const DEFAULT_DOC_HEIGHT: f64 = 640.0;

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

fn install_style() {
    STYLE_INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let provider = CssProvider::new();
        provider.load_from_string(APP_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 12,
        );
        installed.set(true);
    });
}

fn trace_enabled() -> bool {
    std::env::var_os("DELIMA_PAINT_TRACE").is_some()
}

fn trace_line(line: &str) {
    if trace_enabled() {
        eprintln!("DELIMA_PAINT {line}");
    }
}

fn drawing_color(color: delima_paint::Rgba8) -> DrawingColor {
    DrawingColor::from_rgba(color.r, color.g, color.b, color.a)
}

fn rgba8(color: DrawingColor) -> delima_paint::Rgba8 {
    delima_paint::Rgba8::new(color.r, color.g, color.b, color.a)
}

fn tool_cursor(tool: Tool) -> &'static str {
    match tool {
        Tool::Pan => "grab",
        _ => "crosshair",
    }
}

const PALETTE_COLORS: [delima_paint::Rgba8; 16] = [
    delima_paint::Rgba8::new(24, 26, 32, 255),
    delima_paint::Rgba8::new(31, 37, 51, 255),
    delima_paint::Rgba8::new(76, 86, 110, 255),
    delima_paint::Rgba8::new(148, 156, 172, 255),
    delima_paint::Rgba8::new(255, 255, 255, 255),
    delima_paint::Rgba8::new(221, 51, 85, 255),
    delima_paint::Rgba8::new(244, 132, 95, 255),
    delima_paint::Rgba8::new(250, 204, 92, 255),
    delima_paint::Rgba8::new(108, 190, 122, 255),
    delima_paint::Rgba8::new(54, 156, 161, 255),
    delima_paint::Rgba8::new(68, 125, 201, 255),
    delima_paint::Rgba8::new(126, 92, 196, 255),
    delima_paint::Rgba8::new(214, 88, 160, 255),
    delima_paint::Rgba8::new(160, 112, 78, 255),
    delima_paint::Rgba8::new(238, 224, 204, 255),
    delima_paint::Rgba8::new(64, 48, 42, 255),
];

// --------------------------------------------------------------- dialogs

fn show_message_dialog(parent: &impl IsA<Window>, title: &str, message: &str, error: bool) {
    let parent: Window = parent.as_ref().clone().upcast();
    let title = title.to_owned();
    let message = message.to_owned();
    glib::timeout_add_local_once(Duration::from_millis(60), move || {
        show_message_dialog_now(&parent, &title, &message, error);
    });
}

fn show_message_dialog_now(parent: &Window, title: &str, message: &str, error: bool) {
    let dialog = TupaiDialog::new(Some(parent), title, 480, 210);
    dialog.window().set_modal(true);
    dialog.set_min_size(420, 170);
    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let label = Label::new(Some(message));
    label.set_wrap(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.add_css_class("paint-dialog-message");
    if error {
        label.add_css_class("paint-dialog-error");
    }
    body.append(&label);
    dialog.content().append(&body);
    let close = Button::with_label("Close");
    close.add_css_class(style::PRIMARY);
    dialog.add_action(&close);
    let handle = DialogRef::new(dialog, 420, 170);
    {
        let handle = handle.clone();
        close.connect_clicked(move |_| handle.close());
    }
    parent.present();
    present_dialog_deferred(handle);
}

fn show_error_dialog(parent: &impl IsA<Window>, title: &str, message: &str) {
    show_message_dialog(parent, title, message, true);
}

fn confirm_overwrite(
    parent: &impl IsA<Window>,
    filename: &str,
    callback: impl FnOnce(bool) + 'static,
) {
    let parent: Window = parent.as_ref().clone().upcast();
    let filename = filename.to_owned();
    glib::timeout_add_local_once(Duration::from_millis(60), move || {
        confirm_overwrite_now(&parent, &filename, callback);
    });
}

fn confirm_overwrite_now(parent: &Window, filename: &str, callback: impl FnOnce(bool) + 'static) {
    let dialog = TupaiDialog::new(Some(parent), "Replace File?", 470, 210);
    dialog.window().set_modal(true);
    dialog.set_min_size(420, 170);
    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let label = Label::new(Some(&format!(
        "A file named “{filename}” already exists. Replace it?"
    )));
    label.set_wrap(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.add_css_class("paint-dialog-message");
    body.append(&label);
    dialog.content().append(&body);

    let cancel = Button::with_label("Cancel");
    cancel.add_css_class(style::SECONDARY);
    let replace = Button::with_label("Replace");
    replace.add_css_class(style::DESTRUCTIVE);
    dialog.add_action(&cancel);
    dialog.add_action(&replace);

    let handle = DialogRef::new(dialog, 420, 170);
    let cb: Rc<RefCell<Option<Box<dyn FnOnce(bool)>>>> =
        Rc::new(RefCell::new(Some(Box::new(callback))));
    {
        let handle = handle.clone();
        let cb = Rc::clone(&cb);
        cancel.connect_clicked(move |_| {
            handle.close();
            if let Some(cb) = cb.borrow_mut().take() {
                glib::timeout_add_local_once(Duration::from_millis(60), move || cb(false));
            }
        });
    }
    {
        let handle = handle.clone();
        let cb = Rc::clone(&cb);
        replace.connect_clicked(move |_| {
            handle.close();
            if let Some(cb) = cb.borrow_mut().take() {
                glib::timeout_add_local_once(Duration::from_millis(60), move || cb(true));
            }
        });
    }
    present_dialog_deferred(handle);
}

fn ask_dirty_choice(
    parent: &impl IsA<Window>,
    filename: &str,
    callback: impl FnOnce(DirtyChoice) + 'static,
) {
    let parent: Window = parent.as_ref().clone().upcast();
    let filename = filename.to_owned();
    glib::timeout_add_local_once(Duration::from_millis(60), move || {
        ask_dirty_choice_now(&parent, &filename, callback);
    });
}

fn ask_dirty_choice_now(
    parent: &Window,
    filename: &str,
    callback: impl FnOnce(DirtyChoice) + 'static,
) {
    let dialog = TupaiDialog::new(Some(parent), "Unsaved Changes", 480, 210);
    dialog.window().set_modal(true);
    dialog.set_min_size(420, 170);
    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(8);
    body.set_margin_bottom(8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let label = Label::new(Some(&format!(
        "Save changes to “{filename}” before continuing?"
    )));
    label.set_wrap(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.add_css_class("paint-dialog-message");
    body.append(&label);
    dialog.content().append(&body);

    let cancel = Button::with_label("Cancel");
    cancel.add_css_class(style::SECONDARY);
    let discard = Button::with_label("Discard");
    discard.add_css_class(style::DESTRUCTIVE);
    let save = Button::with_label("Save");
    save.add_css_class(style::PRIMARY);
    dialog.add_action(&cancel);
    dialog.add_action(&discard);
    dialog.add_action(&save);

    let handle = DialogRef::new(dialog, 420, 170);
    let cb: Rc<RefCell<Option<Box<dyn FnOnce(DirtyChoice)>>>> =
        Rc::new(RefCell::new(Some(Box::new(callback))));
    for (button, choice) in [
        (&cancel, DirtyChoice::Cancel),
        (&discard, DirtyChoice::Discard),
        (&save, DirtyChoice::Save),
    ] {
        let handle = handle.clone();
        let cb = Rc::clone(&cb);
        button.connect_clicked(move |_| {
            handle.close();
            if let Some(cb) = cb.borrow_mut().take() {
                glib::timeout_add_local_once(Duration::from_millis(60), move || cb(choice));
            }
        });
    }
    present_dialog_deferred(handle);
}

fn parse_positive_u32(text: &str) -> Option<u32> {
    text.trim().parse::<u32>().ok()
}

fn ask_export_options(
    parent: &impl IsA<Window>,
    width: u32,
    height: u32,
    callback: impl FnOnce(ExportOptions) + 'static,
) {
    let parent: Window = parent.as_ref().clone().upcast();
    glib::timeout_add_local_once(Duration::from_millis(60), move || {
        let dialog = TupaiDialog::new(Some(&parent), "Export PNG", 430, 280);
        dialog.window().set_modal(true);
        dialog.set_min_size(390, 230);
        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(8);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let hint = Label::new(Some("Set explicit pixel dimensions and transparency."));
        hint.set_halign(Align::Start);
        hint.set_xalign(0.0);
        hint.add_css_class("paint-dialog-message");
        body.append(&hint);
        let width_entry = Entry::new();
        width_entry.set_text(&width.to_string());
        width_entry.set_placeholder_text(Some("Width"));
        width_entry.update_property(&[gtk::accessible::Property::Label("Export width in pixels")]);
        let height_entry = Entry::new();
        height_entry.set_text(&height.to_string());
        height_entry.set_placeholder_text(Some("Height"));
        height_entry
            .update_property(&[gtk::accessible::Property::Label("Export height in pixels")]);
        let transparent = CheckButton::with_label("Preserve transparency");
        transparent.set_active(true);
        let size_row = GtkBox::new(Orientation::Horizontal, 8);
        for (caption, entry) in [("Width", &width_entry), ("Height", &height_entry)] {
            let label = Label::new(Some(caption));
            label.add_css_class("paint-option-label");
            size_row.append(&label);
            size_row.append(entry);
        }
        body.append(&size_row);
        body.append(&transparent);
        let error_label = Label::new(None);
        error_label.set_halign(Align::Start);
        error_label.set_xalign(0.0);
        error_label.add_css_class("paint-dialog-error");
        body.append(&error_label);
        dialog.content().append(&body);
        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(style::SECONDARY);
        let export = Button::with_label("Export");
        export.add_css_class(style::PRIMARY);
        dialog.add_action(&cancel);
        dialog.add_action(&export);
        let handle = DialogRef::new(dialog, 390, 230);
        {
            let handle = handle.clone();
            cancel.connect_clicked(move |_| handle.close());
        }
        {
            let handle = handle.clone();
            let cb: Rc<RefCell<Option<Box<dyn FnOnce(ExportOptions)>>>> =
                Rc::new(RefCell::new(Some(Box::new(callback))));
            let width_entry = width_entry.clone();
            let height_entry = height_entry.clone();
            let error_label = error_label.clone();
            export.connect_clicked(move |_| {
                let Some(w) = parse_positive_u32(&width_entry.text()) else {
                    error_label.set_label("Width must be a positive whole number.");
                    return;
                };
                let Some(h) = parse_positive_u32(&height_entry.text()) else {
                    error_label.set_label("Height must be a positive whole number.");
                    return;
                };
                if w > MAX_DIMENSION
                    || h > MAX_DIMENSION
                    || u64::from(w) * u64::from(h) > 64 * 1024 * 1024
                {
                    error_label.set_label("Dimensions exceed the paint export limit.");
                    return;
                }
                let options = ExportOptions {
                    width: w,
                    height: h,
                    transparent: transparent.is_active(),
                };
                handle.close();
                if let Some(cb) = cb.borrow_mut().take() {
                    glib::timeout_add_local_once(Duration::from_millis(60), move || cb(options));
                }
            });
        }
        present_dialog_deferred(handle);
    });
}

fn ask_crop_options(
    parent: &impl IsA<Window>,
    doc_width: u32,
    doc_height: u32,
    initial: (u32, u32, u32, u32),
    callback: impl FnOnce(u32, u32, u32, u32) + 'static,
) {
    let parent: Window = parent.as_ref().clone().upcast();
    glib::timeout_add_local_once(Duration::from_millis(60), move || {
        let dialog = TupaiDialog::new(Some(&parent), "Crop Canvas", 460, 310);
        dialog.window().set_modal(true);
        dialog.set_min_size(420, 260);
        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(8);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let hint = Label::new(Some(&format!(
            "Document is {doc_width}×{doc_height}. Crop region uses document pixels."
        )));
        hint.set_halign(Align::Start);
        hint.set_xalign(0.0);
        hint.set_wrap(true);
        hint.add_css_class("paint-dialog-message");
        body.append(&hint);
        let x_entry = Entry::new();
        let y_entry = Entry::new();
        let w_entry = Entry::new();
        let h_entry = Entry::new();
        for (entry, value, label) in [
            (&x_entry, initial.0, "Crop X"),
            (&y_entry, initial.1, "Crop Y"),
            (&w_entry, initial.2, "Crop width"),
            (&h_entry, initial.3, "Crop height"),
        ] {
            entry.set_text(&value.to_string());
            entry.update_property(&[gtk::accessible::Property::Label(label)]);
        }
        for (caption, entry) in [
            ("X", &x_entry),
            ("Y", &y_entry),
            ("Width", &w_entry),
            ("Height", &h_entry),
        ] {
            let row = GtkBox::new(Orientation::Horizontal, 8);
            let label = Label::new(Some(caption));
            label.add_css_class("paint-option-label");
            label.set_width_chars(6);
            row.append(&label);
            row.append(entry);
            body.append(&row);
        }
        let error_label = Label::new(None);
        error_label.set_halign(Align::Start);
        error_label.set_xalign(0.0);
        error_label.add_css_class("paint-dialog-error");
        body.append(&error_label);
        dialog.content().append(&body);
        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(style::SECONDARY);
        let apply = Button::with_label("Crop");
        apply.add_css_class(style::PRIMARY);
        dialog.add_action(&cancel);
        dialog.add_action(&apply);
        let handle = DialogRef::new(dialog, 420, 260);
        {
            let handle = handle.clone();
            cancel.connect_clicked(move |_| handle.close());
        }
        {
            let handle = handle.clone();
            let cb: Rc<RefCell<Option<Box<dyn FnOnce(u32, u32, u32, u32)>>>> =
                Rc::new(RefCell::new(Some(Box::new(callback))));
            let x_entry = x_entry.clone();
            let y_entry = y_entry.clone();
            let w_entry = w_entry.clone();
            let h_entry = h_entry.clone();
            let error_label = error_label.clone();
            apply.connect_clicked(move |_| {
                let Some(x) = parse_positive_u32(&x_entry.text())
                    .or_else(|| x_entry.text().trim().parse::<u32>().ok())
                else {
                    error_label.set_label("X must be a non-negative whole number.");
                    return;
                };
                let Some(y) = y_entry.text().trim().parse::<u32>().ok() else {
                    error_label.set_label("Y must be a non-negative whole number.");
                    return;
                };
                let Some(w) = parse_positive_u32(&w_entry.text()) else {
                    error_label.set_label("Width must be a positive whole number.");
                    return;
                };
                let Some(h) = parse_positive_u32(&h_entry.text()) else {
                    error_label.set_label("Height must be a positive whole number.");
                    return;
                };
                if x.checked_add(w).is_none_or(|right| right > doc_width)
                    || y.checked_add(h).is_none_or(|bottom| bottom > doc_height)
                {
                    error_label.set_label("Crop region must stay inside the current canvas.");
                    return;
                }
                handle.close();
                if let Some(cb) = cb.borrow_mut().take() {
                    glib::timeout_add_local_once(Duration::from_millis(60), move || cb(x, y, w, h));
                }
            });
        }
        present_dialog_deferred(handle);
    });
}

fn ask_resize_options(
    parent: &impl IsA<Window>,
    doc_width: u32,
    doc_height: u32,
    callback: impl FnOnce(u32, u32) + 'static,
) {
    let parent: Window = parent.as_ref().clone().upcast();
    glib::timeout_add_local_once(Duration::from_millis(60), move || {
        let dialog = TupaiDialog::new(Some(&parent), "Resize Image", 430, 270);
        dialog.window().set_modal(true);
        dialog.set_min_size(390, 220);
        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(8);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let hint = Label::new(Some(&format!(
            "Document is {doc_width}×{doc_height}. Resize scales all paint layers."
        )));
        hint.set_wrap(true);
        hint.set_halign(Align::Start);
        hint.set_xalign(0.0);
        hint.add_css_class("paint-dialog-message");
        body.append(&hint);
        let width_entry = Entry::new();
        width_entry.set_text(&doc_width.to_string());
        width_entry.update_property(&[gtk::accessible::Property::Label("New width in pixels")]);
        let height_entry = Entry::new();
        height_entry.set_text(&doc_height.to_string());
        height_entry.update_property(&[gtk::accessible::Property::Label("New height in pixels")]);
        for (caption, entry) in [("Width", &width_entry), ("Height", &height_entry)] {
            let row = GtkBox::new(Orientation::Horizontal, 8);
            let label = Label::new(Some(caption));
            label.add_css_class("paint-option-label");
            label.set_width_chars(6);
            row.append(&label);
            row.append(entry);
            body.append(&row);
        }
        let error_label = Label::new(None);
        error_label.set_halign(Align::Start);
        error_label.set_xalign(0.0);
        error_label.add_css_class("paint-dialog-error");
        body.append(&error_label);
        dialog.content().append(&body);
        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(style::SECONDARY);
        let apply = Button::with_label("Resize");
        apply.add_css_class(style::PRIMARY);
        dialog.add_action(&cancel);
        dialog.add_action(&apply);
        let handle = DialogRef::new(dialog, 390, 220);
        {
            let handle = handle.clone();
            cancel.connect_clicked(move |_| handle.close());
        }
        {
            let handle = handle.clone();
            let cb: Rc<RefCell<Option<Box<dyn FnOnce(u32, u32)>>>> =
                Rc::new(RefCell::new(Some(Box::new(callback))));
            let width_entry = width_entry.clone();
            let height_entry = height_entry.clone();
            let error_label = error_label.clone();
            apply.connect_clicked(move |_| {
                let Some(w) = parse_positive_u32(&width_entry.text()) else {
                    error_label.set_label("Width must be a positive whole number.");
                    return;
                };
                let Some(h) = parse_positive_u32(&height_entry.text()) else {
                    error_label.set_label("Height must be a positive whole number.");
                    return;
                };
                if w > MAX_DIMENSION
                    || h > MAX_DIMENSION
                    || u64::from(w) * u64::from(h) > 64 * 1024 * 1024
                {
                    error_label.set_label("Dimensions exceed the paint canvas limit.");
                    return;
                }
                handle.close();
                if let Some(cb) = cb.borrow_mut().take() {
                    glib::timeout_add_local_once(Duration::from_millis(60), move || cb(w, h));
                }
            });
        }
        present_dialog_deferred(handle);
    });
}

/// Strong handle for a dialog whose button closures form the usual cycle
/// through the window. Taking the dialog out on close breaks that cycle so a
/// later modal window is not blocked by the previous one.
#[derive(Clone)]
struct DialogRef {
    slot: Rc<RefCell<Option<TupaiDialog>>>,
    width: i32,
    height: i32,
}

impl DialogRef {
    fn new(dialog: TupaiDialog, width: i32, height: i32) -> Self {
        Self {
            slot: Rc::new(RefCell::new(Some(dialog))),
            width,
            height,
        }
    }

    fn close(&self) {
        let dialog = self.slot.borrow_mut().take();
        if let Some(dialog) = dialog {
            dialog.close();
        }
    }

    fn present(&self) {
        let Some(dialog) = self.slot.borrow().as_ref().cloned() else {
            return;
        };
        dialog.present();
        let handle = self.clone();
        glib::timeout_add_local_once(Duration::from_millis(90), move || {
            let slot = handle.slot.borrow();
            if let Some(dialog) = slot.as_ref() {
                dialog
                    .window()
                    .set_size_request(handle.width, handle.height);
                dialog.window().queue_resize();
            }
        });
    }
}

fn present_dialog_deferred(handle: DialogRef) {
    glib::idle_add_local_once(move || handle.present());
}

fn present_picker_deferred(picker: TupaiFilePicker) {
    glib::timeout_add_local_once(Duration::from_millis(120), move || {
        picker.present();
        let window = picker.window().clone();
        glib::timeout_add_local_once(Duration::from_millis(90), move || {
            window.set_size_request(640, 420);
            window.queue_resize();
        });
    });
}

// --------------------------------------------------------------- renderer

struct CanvasRenderer {
    cache: TileCache,
    surfaces: HashMap<TileCoord, Option<cairo::ImageSurface>>,
    dirty: DirtyTileTracker,
}

impl CanvasRenderer {
    fn new() -> Self {
        Self {
            cache: TileCache::new(),
            surfaces: HashMap::new(),
            dirty: DirtyTileTracker::new(),
        }
    }

    fn invalidate_tiles(&mut self, coords: &[TileCoord]) {
        self.dirty.mark(coords);
    }

    fn invalidate_all(&mut self) {
        self.cache.clear();
        self.surfaces.clear();
        self.dirty.clear();
    }

    fn prepare_tile(&mut self, document: &Document, coord: TileCoord, effects: ImageEffects) {
        if self.surfaces.contains_key(&coord) && !self.dirty.is_dirty(coord) {
            return;
        }
        let _ = self.dirty.take(coord);
        let changed = match self.cache.refresh_with_effects(document, coord, effects) {
            Ok(changed) => changed,
            Err(_) => return,
        };
        if changed || !self.surfaces.contains_key(&coord) {
            let surface = self.cache.get(coord).and_then(make_surface);
            self.surfaces.insert(coord, surface);
        }
    }

    fn surface(&self, coord: &TileCoord) -> Option<&cairo::ImageSurface> {
        self.surfaces
            .get(coord)
            .and_then(|surface| surface.as_ref())
    }
}

/// Converts one straight RGBA8 tile to a premultiplied ARGB32 Cairo surface.
fn make_surface(rgba: &[u8]) -> Option<cairo::ImageSurface> {
    if rgba.len() != TILE_BYTES {
        return None;
    }
    let mut any = false;
    let mut premul = vec![0u8; TILE_BYTES];
    for (src, dst) in rgba.chunks_exact(4).zip(premul.chunks_exact_mut(4)) {
        let alpha = u32::from(src[3]);
        if alpha != 0 {
            any = true;
        }
        dst[0] = ((u32::from(src[2]) * alpha + 127) / 255) as u8;
        dst[1] = ((u32::from(src[1]) * alpha + 127) / 255) as u8;
        dst[2] = ((u32::from(src[0]) * alpha + 127) / 255) as u8;
        dst[3] = src[3];
    }
    if !any {
        return None;
    }
    let side = TILE_SIZE as i32;
    cairo::ImageSurface::create_for_data(premul, cairo::Format::ARgb32, side, side, side * 4).ok()
}

fn paint_checkerboard(
    cr: &cairo::Context,
    clip: (f64, f64, f64, f64),
    canvas: (f64, f64, f64, f64),
) {
    let cell = 12.0_f64;
    let x0 = clip.0.max(canvas.0);
    let y0 = clip.1.max(canvas.1);
    let x1 = (clip.0 + clip.2).min(canvas.0 + canvas.2);
    let y1 = (clip.1 + clip.3).min(canvas.1 + canvas.3);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    cr.save().ok();
    cr.rectangle(canvas.0, canvas.1, canvas.2, canvas.3);
    cr.clip();
    let start_col = ((x0 - canvas.0) / cell).floor() as i64;
    let end_col = ((x1 - canvas.0) / cell).ceil() as i64;
    let start_row = ((y0 - canvas.1) / cell).floor() as i64;
    let end_row = ((y1 - canvas.1) / cell).ceil() as i64;
    for row in start_row..end_row {
        for col in start_col..end_col {
            if (row + col).rem_euclid(2) == 0 {
                cr.set_source_rgb(0.93, 0.94, 0.96);
            } else {
                cr.set_source_rgb(0.84, 0.86, 0.90);
            }
            let x = canvas.0 + col as f64 * cell;
            let y = canvas.1 + row as f64 * cell;
            cr.rectangle(x, y, cell, cell);
            let _ = cr.fill();
        }
    }
    cr.restore().ok();
}

fn paint_dashed_path(cr: &cairo::Context, points: &[(f64, f64)], closed: bool) {
    if points.len() < 2 {
        return;
    }
    cr.save().ok();
    cr.set_line_join(cairo::LineJoin::Round);
    cr.set_line_cap(cairo::LineCap::Round);
    for (width, rgba, dash) in [
        (2.0, (0.0, 0.0, 0.0, 0.75), &[5.0_f64, 5.0][..]),
        (1.0, (1.0, 1.0, 1.0, 0.95), &[5.0_f64, 5.0][..]),
    ] {
        cr.set_line_width(width);
        cr.set_source_rgba(rgba.0, rgba.1, rgba.2, rgba.3);
        cr.set_dash(dash, 0.0);
        cr.move_to(points[0].0, points[0].1);
        for &(x, y) in &points[1..] {
            cr.line_to(x, y);
        }
        if closed {
            cr.close_path();
        }
        let _ = cr.stroke();
    }
    cr.restore().ok();
}

fn doc_to_widget(canvas_x: f64, canvas_y: f64, scale: f64, point: (f64, f64)) -> (f64, f64) {
    (canvas_x + point.0 * scale, canvas_y + point.1 * scale)
}

// --------------------------------------------------------------- window

#[derive(Clone, Copy)]
struct PanBase {
    view: ViewTransform,
}

#[derive(Clone)]
struct SelectionDrag {
    freehand: bool,
    start: (f64, f64),
    current: (f64, f64),
    points: Vec<(f32, f32)>,
}

#[derive(Clone, Copy)]
struct GradientDrag {
    start: (f32, f32),
    end: (f32, f32),
}

#[derive(Clone, Copy)]
struct TransformDrag {
    start_doc: (f32, f32),
    start_dx: f32,
    start_dy: f32,
}

struct EffectControls {
    brightness: Scale,
    brightness_value: Label,
    contrast: Scale,
    contrast_value: Label,
    saturation: Scale,
    saturation_value: Label,
    hue: Scale,
    hue_value: Label,
    blur: Scale,
    blur_value: Label,
    apply: Button,
    cancel: Button,
}

pub struct PaintWindow {
    window: TupaiWindow,
    state: RefCell<PaintState>,
    canvas: DrawingArea,
    renderer: RefCell<CanvasRenderer>,
    view: Cell<ViewTransform>,
    fit_mode: Cell<bool>,
    pan_drag: Cell<Option<PanBase>>,
    mouse_stroke: Cell<bool>,
    stylus_stroke: Cell<bool>,
    last_pointer: Cell<(f64, f64)>,
    window_pointer: Cell<(f64, f64)>,
    status_label: Label,
    zoom_label: Label,
    tool_label: Label,
    undo_button: Button,
    redo_button: Button,
    layer_list: GtkBox,
    tool_rail: TupaiToolRail,
    color_picker: TupaiColorPicker,
    color_button: TupaiColorButton,
    size_scale: Scale,
    size_value: Label,
    opacity_scale: Scale,
    opacity_value: Label,
    stabilizer_scale: Scale,
    stabilizer_value: Label,
    stabilization_dropdown: DropDown,
    hardness_scale: Scale,
    hardness_value: Label,
    flow_scale: Scale,
    flow_value: Label,
    pressure_curve_scale: Scale,
    pressure_curve_value: Label,
    tilt_check: CheckButton,
    tilt_strength_scale: Scale,
    tilt_strength_value: Label,
    fill_tolerance_scale: Scale,
    fill_tolerance_value: Label,
    fill_ref_active: CheckButton,
    fill_ref_visible: CheckButton,
    gradient_linear: CheckButton,
    gradient_radial: CheckButton,
    transform_scale: Scale,
    transform_scale_value: Label,
    transform_angle: Scale,
    transform_angle_value: Label,
    transform_apply_button: Button,
    transform_cancel_button: Button,
    options_stack: Stack,
    preset_buttons: Vec<(usize, Button)>,
    color_palette: TupaiPalette,
    selection_label: Label,
    selection_clear_buttons: Vec<Button>,
    layer_opacity_scale: Scale,
    layer_opacity_value: Label,
    blend_dropdown: DropDown,
    alpha_lock_check: CheckButton,
    clipping_check: CheckButton,
    effects_controls: EffectControls,
    effects_preview: RefCell<Option<ImageEffects>>,
    selection_drag: RefCell<Option<SelectionDrag>>,
    gradient_drag: Cell<Option<GradientDrag>>,
    transform_drag: Cell<Option<TransformDrag>>,
    eyedropper_active: Cell<bool>,
    syncing_controls: Cell<bool>,
    draft_timer: RefCell<Option<glib::SourceId>>,
    closing: Cell<bool>,
    last_dir: RefCell<PathBuf>,
    app_start: Instant,
    first_draw_logged: Cell<bool>,
    first_frame_logged: Cell<bool>,
    frame_clock_hooked: Cell<bool>,
    pending_input_at: Cell<Option<Instant>>,
}

fn scale_group(
    title: &str,
    tooltip: &str,
    min: f64,
    max: f64,
    step: f64,
    value: f64,
    width: i32,
) -> (GtkBox, Scale, Label) {
    let label = Label::new(Some(title));
    label.add_css_class("paint-option-label");
    let scale = Scale::with_range(Orientation::Horizontal, min, max, step);
    scale.set_draw_value(false);
    scale.set_size_request(width, -1);
    scale.set_value(value);
    scale.set_tooltip_text(Some(tooltip));
    scale.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    let value_label = Label::new(Some(""));
    value_label.add_css_class("paint-option-value");
    value_label.set_width_chars(6);
    value_label.set_xalign(0.0);
    let group = GtkBox::new(Orientation::Horizontal, 6);
    group.set_valign(Align::Center);
    group.append(&label);
    group.append(&scale);
    group.append(&value_label);
    (group, scale, value_label)
}

fn tool_glyph(tool: Tool) -> DrawingArea {
    let area = DrawingArea::new();
    area.set_content_width(20);
    area.set_content_height(20);
    area.set_can_target(false);
    area.set_draw_func(move |_, cr, width, height| {
        let w = f64::from(width);
        let h = f64::from(height);
        cr.set_line_width(1.7);
        cr.set_line_cap(cairo::LineCap::Round);
        cr.set_line_join(cairo::LineJoin::Round);
        cr.set_source_rgb(0.36, 0.39, 0.45);
        match tool {
            Tool::Brush => {
                cr.move_to(w * 0.22, h * 0.78);
                cr.curve_to(w * 0.24, h * 0.48, w * 0.52, h * 0.22, w * 0.78, h * 0.22);
                cr.curve_to(w * 0.62, h * 0.30, w * 0.52, h * 0.46, w * 0.48, h * 0.66);
                cr.curve_to(w * 0.46, h * 0.76, w * 0.34, h * 0.84, w * 0.22, h * 0.78);
                cr.close_path();
                let _ = cr.fill();
            }
            Tool::Eraser => {
                cr.save().ok();
                cr.translate(w * 0.5, h * 0.5);
                cr.rotate(-0.72);
                cr.rectangle(-w * 0.32, -h * 0.24, w * 0.64, h * 0.48);
                let _ = cr.stroke();
                cr.move_to(0.0, -h * 0.24);
                cr.line_to(0.0, h * 0.24);
                let _ = cr.stroke();
                cr.restore().ok();
            }
            Tool::Fill => {
                cr.move_to(w * 0.20, h * 0.52);
                cr.line_to(w * 0.48, h * 0.24);
                cr.line_to(w * 0.76, h * 0.52);
                cr.line_to(w * 0.50, h * 0.78);
                cr.close_path();
                let _ = cr.stroke();
                cr.move_to(w * 0.78, h * 0.56);
                cr.curve_to(w * 0.70, h * 0.68, w * 0.70, h * 0.80, w * 0.78, h * 0.80);
                cr.curve_to(w * 0.86, h * 0.80, w * 0.86, h * 0.68, w * 0.78, h * 0.56);
                let _ = cr.fill();
            }
            Tool::Eyedropper => {
                cr.move_to(w * 0.22, h * 0.80);
                cr.line_to(w * 0.66, h * 0.36);
                cr.line_to(w * 0.80, h * 0.50);
                cr.line_to(w * 0.36, h * 0.94);
                cr.close_path();
                let _ = cr.stroke();
                cr.move_to(w * 0.62, h * 0.30);
                cr.line_to(w * 0.76, h * 0.16);
                cr.line_to(w * 0.88, h * 0.28);
                cr.line_to(w * 0.74, h * 0.42);
                let _ = cr.stroke();
            }
            Tool::SelectRect => {
                cr.rectangle(w * 0.20, h * 0.22, w * 0.60, h * 0.56);
                let _ = cr.stroke();
                cr.move_to(w * 0.20, h * 0.30);
                cr.line_to(w * 0.20, h * 0.22);
                cr.move_to(w * 0.70, h * 0.78);
                cr.line_to(w * 0.80, h * 0.78);
                let _ = cr.stroke();
            }
            Tool::SelectFreehand => {
                cr.move_to(w * 0.22, h * 0.56);
                cr.curve_to(w * 0.20, h * 0.24, w * 0.62, h * 0.14, w * 0.76, h * 0.38);
                cr.curve_to(w * 0.90, h * 0.62, w * 0.62, h * 0.88, w * 0.36, h * 0.72);
                cr.curve_to(w * 0.24, h * 0.64, w * 0.30, h * 0.48, w * 0.48, h * 0.48);
                let _ = cr.stroke();
            }
            Tool::Gradient => {
                cr.rectangle(w * 0.18, h * 0.28, w * 0.64, h * 0.44);
                let _ = cr.stroke();
                cr.move_to(w * 0.26, h * 0.64);
                cr.line_to(w * 0.26, h * 0.36);
                cr.move_to(w * 0.40, h * 0.64);
                cr.line_to(w * 0.40, h * 0.36);
                cr.move_to(w * 0.56, h * 0.64);
                cr.line_to(w * 0.56, h * 0.36);
                let _ = cr.stroke();
            }
            Tool::Transform => {
                cr.rectangle(w * 0.28, h * 0.28, w * 0.44, h * 0.44);
                let _ = cr.stroke();
                cr.move_to(w * 0.50, h * 0.10);
                cr.line_to(w * 0.50, h * 0.26);
                cr.move_to(w * 0.50, h * 0.74);
                cr.line_to(w * 0.50, h * 0.90);
                cr.move_to(w * 0.10, h * 0.50);
                cr.line_to(w * 0.26, h * 0.50);
                cr.move_to(w * 0.74, h * 0.50);
                cr.line_to(w * 0.90, h * 0.50);
                let _ = cr.stroke();
            }
            Tool::Pan => {
                cr.move_to(w * 0.22, h * 0.62);
                cr.curve_to(w * 0.18, h * 0.48, w * 0.28, h * 0.34, w * 0.42, h * 0.32);
                cr.line_to(w * 0.42, h * 0.20);
                cr.line_to(w * 0.62, h * 0.36);
                cr.line_to(w * 0.78, h * 0.58);
                cr.line_to(w * 0.68, h * 0.80);
                cr.line_to(w * 0.38, h * 0.80);
                cr.close_path();
                let _ = cr.stroke();
            }
        }
    });
    area
}

fn menu_row(label: &str, accel: &str) -> Button {
    let text = Label::new(Some(label));
    text.add_css_class("paint-menu-label");
    text.set_hexpand(true);
    text.set_xalign(0.0);
    let shortcut = Label::new(Some(accel));
    shortcut.add_css_class("paint-menu-accel");
    let content = GtkBox::new(Orientation::Horizontal, 12);
    content.append(&text);
    content.append(&shortcut);
    context_menu::item(&content)
}

fn dropped_file_path(value: &glib::Value) -> Option<PathBuf> {
    let list = value.get::<gdk::FileList>().ok()?;
    list.files()
        .into_iter()
        .filter_map(|file| file.path())
        .find(|path| path.is_file())
}

fn stylus_pressure(gesture: &GestureStylus) -> f32 {
    gesture
        .axis(gdk::AxisUse::Pressure)
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0) as f32)
        .unwrap_or(STYLUS_FALLBACK_PRESSURE)
}

fn stylus_tilt(gesture: &GestureStylus, axis: gdk::AxisUse) -> f32 {
    gesture
        .axis(axis)
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(-1.0, 1.0) as f32)
        .unwrap_or(0.0)
}

fn stylus_input(gesture: &GestureStylus) -> (f32, f32, f32) {
    (
        stylus_pressure(gesture),
        stylus_tilt(gesture, gdk::AxisUse::Xtilt),
        stylus_tilt(gesture, gdk::AxisUse::Ytilt),
    )
}

fn is_stylus_event(gesture: &impl IsA<gtk::Gesture>) -> bool {
    let controller: &gtk::EventController = gesture.as_ref().upcast_ref();
    controller
        .current_event()
        .and_then(|event| event.device_tool())
        .is_some()
}

fn document_stem(state: &PaintState) -> String {
    let name = state.display_name();
    Path::new(&name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("Untitled")
        .to_string()
}

impl PaintWindow {
    pub fn new(
        application: &gtk::Application,
        theme: &ThemeManager,
        app_start: Instant,
    ) -> Rc<Self> {
        install_style();

        let state = PaintState::new().unwrap_or_else(|_| {
            // Default dimensions are valid; this only guards allocation failure.
            PaintState::blank(
                DEFAULT_DOC_WIDTH as u32,
                DEFAULT_DOC_HEIGHT as u32,
                DraftStore::new(std::env::temp_dir().join("delima-paint-drafts")),
            )
            .expect("blank document")
        });
        let initial_color = drawing_color(state.color());

        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_default_size(1080, 700);
        // Open at a comfortable editing size (matching the compositor's
        // minimum-request behaviour), then allow narrowing once mapped.
        window.window().set_size_request(920, 620);
        window.window().set_title(Some(APP_NAME));
        window.header().set_subtitle(Some("Untitled · 1024×640"));
        {
            let handle = window.window().clone();
            glib::timeout_add_local_once(Duration::from_millis(160), move || {
                handle.set_size_request(760, 480);
            });
        }

        // Header: File menu, Undo, Redo.
        let menu_body = context_menu::body();
        let menu_popover = Popover::new();
        menu_popover.set_has_arrow(false);
        menu_popover.set_child(Some(&menu_body));
        context_menu::install(&menu_popover, &menu_body);
        let menu_button = Button::with_label("File");
        menu_button.add_css_class("paint-header-button");
        menu_button.add_css_class(style::FLAT);
        menu_button.set_tooltip_text(Some("File and edit actions"));
        menu_button.update_property(&[gtk::accessible::Property::Label("File menu")]);
        menu_popover.set_parent(&menu_button);
        {
            let popover = menu_popover.clone();
            menu_button.connect_clicked(move |_| {
                if popover.is_visible() {
                    popover.popdown();
                } else {
                    popover.popup();
                }
            });
        }
        let mut menu_entries: Vec<(Button, &'static str)> = Vec::new();
        for (label, accel, action) in [
            ("New", "Ctrl+N", "new"),
            ("Open…", "Ctrl+O", "open"),
            ("Save", "Ctrl+S", "save"),
            ("Save As…", "Ctrl+Shift+S", "save-as"),
            ("Export PNG…", "Ctrl+E", "export-png"),
            ("Crop…", "Ctrl+Shift+C", "crop"),
            ("Resize…", "Ctrl+Shift+R", "resize"),
            ("Undo", "Ctrl+Z", "undo"),
            ("Redo", "Ctrl+Shift+Z", "redo"),
        ] {
            let row = menu_row(label, accel);
            menu_body.append(&row);
            menu_entries.push((row, action));
        }
        window.header().pack_start(&menu_button);

        let undo_button = icon_button("edit-undo-symbolic", "Undo (Ctrl+Z)");
        let redo_button = icon_button("edit-redo-symbolic", "Redo (Ctrl+Shift+Z)");
        window.header().pack_end(&redo_button);
        window.header().pack_end(&undo_button);

        // Tool rail.
        let tool_rail = TupaiToolRail::new();
        for (id, tool, tip) in [
            (TOOL_BRUSH, Tool::Brush, "Brush (B)"),
            (TOOL_ERASER, Tool::Eraser, "Eraser (E)"),
            (TOOL_FILL, Tool::Fill, "Fill (F)"),
            (TOOL_EYEDROPPER, Tool::Eyedropper, "Eyedropper (I)"),
            (TOOL_SELECT_RECT, Tool::SelectRect, "Rect Select (M)"),
            (
                TOOL_SELECT_FREEHAND,
                Tool::SelectFreehand,
                "Freehand Select (L)",
            ),
            (TOOL_GRADIENT, Tool::Gradient, "Gradient (G)"),
            (TOOL_TRANSFORM, Tool::Transform, "Transform (T)"),
            (TOOL_PAN, Tool::Pan, "Pan (H)"),
        ] {
            let _ = tool_rail.add_tool_widget(id, &tool_glyph(tool), tip);
        }

        // Contextual options bar.
        let tool_label = Label::new(Some("Brush"));
        tool_label.add_css_class("paint-options-title");
        let (size_group, size_scale, size_value) = scale_group(
            "Size",
            "Brush diameter in pixels",
            1.0,
            96.0,
            1.0,
            f64::from(state.brush_size()),
            80,
        );
        size_value.set_label(&format!("{:.0} px", state.brush_size()));
        let (opacity_group, opacity_scale, opacity_value) = scale_group(
            "Opacity",
            "Brush or eraser opacity percentage",
            0.0,
            100.0,
            1.0,
            f64::from(state.opacity()) * 100.0,
            68,
        );
        opacity_value.set_label(&format!("{:.0}%", state.opacity() * 100.0));
        let (stabilizer_group, stabilizer_scale, stabilizer_value) = scale_group(
            "Stabilizer",
            "Stroke stabilization strength (0 follows the pointer directly)",
            0.0,
            10.0,
            0.5,
            f64::from(state.stabilizer()),
            56,
        );
        stabilizer_value.set_label(&format!("{:.1}", state.stabilizer()));
        let stabilization_dropdown =
            DropDown::from_strings(&StabilizationMode::ALL.map(StabilizationMode::label));
        stabilization_dropdown.set_tooltip_text(Some("Stroke stabilization mode"));
        stabilization_dropdown.update_property(&[gtk::accessible::Property::Label(
            "Stroke stabilization mode",
        )]);
        stabilization_dropdown.set_selected(
            StabilizationMode::ALL
                .iter()
                .position(|mode| *mode == state.stabilization())
                .unwrap_or(0) as u32,
        );
        let stabilization_label = Label::new(Some("Smooth"));
        stabilization_label.add_css_class("paint-option-label");
        let ink_page = GtkBox::new(Orientation::Horizontal, 10);
        ink_page.set_valign(Align::Center);
        ink_page.append(&size_group);
        ink_page.append(&opacity_group);
        ink_page.append(&stabilizer_group);
        ink_page.append(&stabilization_label);
        ink_page.append(&stabilization_dropdown);

        let tol_percent = f64::from(state.fill_tolerance()) / 255.0 * 100.0;
        let (tolerance_group, fill_tolerance_scale, fill_tolerance_value) = scale_group(
            "Tolerance",
            "Fill tolerance (max channel or alpha difference)",
            0.0,
            100.0,
            1.0,
            tol_percent,
            80,
        );
        fill_tolerance_value.set_label(&format!("{tol_percent:.0}%"));
        let fill_ref_active = CheckButton::with_label("Active layer");
        let fill_ref_visible = CheckButton::with_label("All visible layers");
        fill_ref_active.set_active(true);
        let fill_page = GtkBox::new(Orientation::Horizontal, 10);
        fill_page.set_valign(Align::Center);
        fill_page.append(&tolerance_group);
        fill_page.append(&fill_ref_active);
        fill_page.append(&fill_ref_visible);

        let gradient_linear = CheckButton::with_label("Linear");
        let gradient_radial = CheckButton::with_label("Radial");
        gradient_linear.set_active(true);
        let gradient_hint = Label::new(Some("Drag start to end; fades to transparent"));
        gradient_hint.add_css_class("paint-option-label");
        let gradient_page = GtkBox::new(Orientation::Horizontal, 10);
        gradient_page.set_valign(Align::Center);
        gradient_page.append(&gradient_linear);
        gradient_page.append(&gradient_radial);
        gradient_page.append(&gradient_hint);

        let select_hint = Label::new(Some("Drag to select an area"));
        select_hint.add_css_class("paint-option-label");
        let select_clear_button = Button::with_label("Clear Selection");
        select_clear_button.add_css_class(style::SECONDARY);
        let select_page = GtkBox::new(Orientation::Horizontal, 10);
        select_page.set_valign(Align::Center);
        select_page.append(&select_hint);
        select_page.append(&select_clear_button);

        let (transform_scale_group, transform_scale, transform_scale_value) = scale_group(
            "Scale",
            "Transform scale percentage",
            10.0,
            400.0,
            1.0,
            100.0,
            78,
        );
        transform_scale_value.set_label("100%");
        let (transform_angle_group, transform_angle, transform_angle_value) = scale_group(
            "Rotate",
            "Transform rotation degrees",
            -180.0,
            180.0,
            1.0,
            0.0,
            78,
        );
        transform_angle_value.set_label("0°");
        let transform_apply_button = Button::with_label("Apply");
        transform_apply_button.add_css_class(style::PRIMARY);
        transform_apply_button.set_sensitive(false);
        let transform_cancel_button = Button::with_label("Cancel");
        transform_cancel_button.add_css_class(style::SECONDARY);
        transform_cancel_button.set_sensitive(false);
        let transform_page = GtkBox::new(Orientation::Horizontal, 10);
        transform_page.set_valign(Align::Center);
        transform_page.append(&transform_scale_group);
        transform_page.append(&transform_angle_group);
        transform_page.append(&transform_apply_button);
        transform_page.append(&transform_cancel_button);

        let simple_hint = Label::new(Some("Use the canvas to apply this tool"));
        simple_hint.add_css_class("paint-option-label");
        let simple_page = GtkBox::new(Orientation::Horizontal, 10);
        simple_page.set_valign(Align::Center);
        simple_page.append(&simple_hint);

        let options_stack = Stack::new();
        options_stack.set_transition_type(gtk::StackTransitionType::None);
        options_stack.set_valign(Align::Center);
        options_stack.add_named(&ink_page, Some("ink"));
        options_stack.add_named(&fill_page, Some("fill"));
        options_stack.add_named(&gradient_page, Some("gradient"));
        options_stack.add_named(&select_page, Some("select"));
        options_stack.add_named(&transform_page, Some("transform"));
        options_stack.add_named(&simple_page, Some("simple"));
        options_stack.set_visible_child_name("ink");

        let color_button = TupaiColorButton::new(initial_color);
        color_button.set_label_visible(false);
        let color_label = Label::new(Some("Color"));
        color_label.add_css_class("paint-option-label");
        let color_box = GtkBox::new(Orientation::Horizontal, 6);
        color_box.set_valign(Align::Center);
        color_box.append(&color_label);
        color_box.append(color_button.widget());
        let options_content = GtkBox::new(Orientation::Horizontal, 10);
        options_content.add_css_class("paint-options-content");
        options_content.set_valign(Align::Center);
        options_content.append(&tool_label);
        let separator = Separator::new(Orientation::Vertical);
        separator.add_css_class("paint-option-separator");
        options_content.append(&separator);
        options_content.append(&options_stack);
        options_content.append(&color_box);
        let options_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Automatic)
            .vscrollbar_policy(PolicyType::Never)
            .propagate_natural_height(true)
            .propagate_natural_width(false)
            .min_content_width(0)
            .kinetic_scrolling(false)
            .child(&options_content)
            .build();
        options_scroller.add_css_class("paint-options-scroll");
        let options_bar = GtkBox::new(Orientation::Vertical, 0);
        options_bar.add_css_class("paint-options-bar");
        options_bar.append(&options_scroller);

        // Canvas.
        let canvas = DrawingArea::new();
        canvas.add_css_class("paint-canvas-viewport");
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.set_focusable(true);
        canvas.set_cursor_from_name(Some(tool_cursor(state.tool())));
        canvas.set_tooltip_text(Some("Drag to paint · Scroll to zoom · H pans"));
        canvas.update_property(&[gtk::accessible::Property::Label(
            "Paint canvas: drag with the pointer or stylus to draw",
        )]);

        // Status bar.
        let status_label = Label::new(Some("Brush ready — drag on the canvas to paint."));
        status_label.add_css_class("paint-status-label");
        status_label.set_halign(Align::Start);
        status_label.set_hexpand(true);
        status_label.set_xalign(0.0);
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let zoom_out_button = Button::with_label("−");
        let zoom_out_button = compact_button(zoom_out_button, "Zoom out (−)");
        let zoom_label = Label::new(Some("Fit"));
        zoom_label.add_css_class("paint-option-value");
        zoom_label.set_width_chars(7);
        zoom_label.set_xalign(0.5);
        let zoom_in_button = compact_button(Button::with_label("+"), "Zoom in (+)");
        let fit_button = compact_button(Button::with_label("Fit"), "Fit canvas to window (0)");
        let status_bar = GtkBox::new(Orientation::Horizontal, 6);
        status_bar.add_css_class("paint-statusbar");
        status_bar.append(&status_label);
        status_bar.append(&zoom_out_button);
        status_bar.append(&zoom_label);
        status_bar.append(&zoom_in_button);
        status_bar.append(&fit_button);
        let canvas_area = GtkBox::new(Orientation::Vertical, 0);
        canvas_area.add_css_class("paint-canvas-area");
        canvas_area.set_hexpand(true);
        canvas_area.set_vexpand(true);
        canvas_area.append(&canvas);
        canvas_area.append(&status_bar);

        // Inspector: Layers, Brush, Color, Selection, Effects.
        let inspector = TupaiInspector::new("Inspector", 280);
        let layers_section = inspector.add_section("Layers");
        let add_layer_button = Button::with_label("Add Layer");
        add_layer_button.add_css_class(style::SECONDARY);
        add_layer_button.set_tooltip_text(Some("Add a paint layer above the active layer"));
        add_layer_button.update_property(&[gtk::accessible::Property::Label("Add layer")]);
        layers_section.content().append(&add_layer_button);
        let layer_list = GtkBox::new(Orientation::Vertical, 2);
        layer_list.set_hexpand(true);
        layers_section.content().append(&layer_list);
        let layer_props = GtkBox::new(Orientation::Vertical, 6);
        layer_props.set_margin_top(6);
        let (layer_opacity_group, layer_opacity_scale, layer_opacity_value) = scale_group(
            "Opacity",
            "Active layer opacity percentage",
            0.0,
            100.0,
            1.0,
            100.0,
            96,
        );
        layer_opacity_value.set_label("100%");
        layer_props.append(&layer_opacity_group);
        let blend_label = Label::new(Some("Blend mode"));
        blend_label.add_css_class("paint-option-label");
        blend_label.set_halign(Align::Start);
        let blend_dropdown = DropDown::from_strings(&BlendMode::ALL.map(BlendMode::label));
        blend_dropdown.set_tooltip_text(Some("Active layer blend mode"));
        blend_dropdown.update_property(&[gtk::accessible::Property::Label("Layer blend mode")]);
        layer_props.append(&blend_label);
        layer_props.append(&blend_dropdown);
        let alpha_lock_check = CheckButton::with_label("Alpha lock");
        alpha_lock_check.set_tooltip_text(Some("Paint and fill preserve existing transparency"));
        let clipping_check = CheckButton::with_label("Clipping mask");
        clipping_check
            .set_tooltip_text(Some("Show this layer only where the layer below has alpha"));
        layer_props.append(&alpha_lock_check);
        layer_props.append(&clipping_check);
        layers_section.content().append(&layer_props);

        let brush_section = inspector.add_section("Brush Presets");
        let preset_row = GtkBox::new(Orientation::Horizontal, 4);
        preset_row.set_homogeneous(true);
        let mut preset_buttons = Vec::new();
        for (index, preset) in BRUSH_PRESETS.iter().enumerate() {
            let button = Button::with_label(preset.name);
            button.add_css_class(style::SECONDARY);
            button.set_tooltip_text(Some(&format!(
                "{}: {:.0}px, {:.0}% opacity, {:.0}% flow, hardness {:.2}, {} {:.1}",
                preset.name,
                preset.size,
                preset.opacity * 100.0,
                preset.flow * 100.0,
                preset.hardness,
                preset.stabilization.label(),
                preset.stabilizer
            )));
            button.update_property(&[gtk::accessible::Property::Label(&format!(
                "{} brush preset",
                preset.name
            ))]);
            preset_row.append(&button);
            preset_buttons.push((index, button));
        }
        brush_section.content().append(&preset_row);

        // Brush engine settings: dab shape and pen response.
        let engine_hint = Label::new(Some("Dab and pen response"));
        engine_hint.set_halign(Align::Start);
        engine_hint.set_xalign(0.0);
        engine_hint.set_margin_top(8);
        engine_hint.add_css_class("paint-option-label");
        brush_section.content().append(&engine_hint);
        let engine_body = GtkBox::new(Orientation::Vertical, 6);
        let (hardness_group, hardness_scale, hardness_value) = scale_group(
            "Hardness",
            "Brush edge hardness (1 is crisp, lower is softer)",
            0.0,
            1.0,
            0.05,
            f64::from(state.hardness()),
            96,
        );
        hardness_value.set_label(&format!("{:.2}", state.hardness()));
        let (flow_group, flow_scale, flow_value) = scale_group(
            "Flow",
            "Base brush flow multiplied by pressure response",
            0.0,
            1.0,
            0.05,
            f64::from(state.flow()),
            96,
        );
        flow_value.set_label(&format!("{:.2}", state.flow()));
        let (pressure_curve_group, pressure_curve_scale, pressure_curve_value) = scale_group(
            "Pressure curve",
            "Pressure gamma for size and flow (0.1..8)",
            0.1,
            8.0,
            0.1,
            f64::from(state.pressure_curve()),
            96,
        );
        pressure_curve_value.set_label(&format!("{:.1}", state.pressure_curve()));
        let tilt_check = CheckButton::with_label("Pen tilt orients the dab");
        tilt_check.set_active(state.tilt_enabled());
        tilt_check.set_tooltip_text(Some("Use pen tilt to orient the dab ellipse"));
        let (tilt_strength_group, tilt_strength_scale, tilt_strength_value) = scale_group(
            "Tilt strength",
            "Pen tilt ellipse strength (0..1)",
            0.0,
            1.0,
            0.05,
            f64::from(state.tilt_strength()),
            96,
        );
        tilt_strength_value.set_label(&format!("{:.2}", state.tilt_strength()));
        for group in [
            &hardness_group,
            &flow_group,
            &pressure_curve_group,
            &tilt_strength_group,
        ] {
            engine_body.append(group);
        }
        engine_body.append(&tilt_check);
        brush_section.content().append(&engine_body);

        let color_section = inspector.add_section("Color");
        let color_picker = TupaiColorPicker::new(initial_color);
        color_section.content().append(color_picker.widget());
        let palette_label = Label::new(Some("Palette"));
        palette_label.add_css_class("paint-option-label");
        palette_label.set_halign(Align::Start);
        palette_label.set_margin_top(6);
        color_section.content().append(&palette_label);
        let palette_values: Vec<DrawingColor> = PALETTE_COLORS
            .iter()
            .map(|color| drawing_color(*color))
            .collect();
        let color_palette = TupaiPalette::new(&palette_values, Some(initial_color));
        color_section.content().append(color_palette.widget());

        let selection_section = inspector.add_section("Selection");
        let selection_label = Label::new(Some("No selection"));
        selection_label.set_halign(Align::Start);
        selection_label.set_xalign(0.0);
        selection_label.add_css_class("paint-option-label");
        selection_section.content().append(&selection_label);
        let inspector_clear_selection = Button::with_label("Clear Selection");
        inspector_clear_selection.add_css_class(style::SECONDARY);
        inspector_clear_selection.set_tooltip_text(Some("Remove the active selection"));
        selection_section
            .content()
            .append(&inspector_clear_selection);
        let selection_clear_buttons = vec![select_clear_button.clone(), inspector_clear_selection];

        let effects_section = inspector.add_section_with_state("Effects & Adjustments", false);
        let effects_body = GtkBox::new(Orientation::Vertical, 6);
        let (brightness_group, brightness, brightness_value) = scale_group(
            "Brightness",
            "Image brightness",
            -100.0,
            100.0,
            1.0,
            0.0,
            96,
        );
        brightness_value.set_label("0");
        let (contrast_group, contrast, contrast_value) =
            scale_group("Contrast", "Image contrast", -100.0, 100.0, 1.0, 0.0, 96);
        contrast_value.set_label("0");
        let (saturation_group, saturation, saturation_value) = scale_group(
            "Saturation",
            "Image saturation",
            -100.0,
            100.0,
            1.0,
            0.0,
            96,
        );
        saturation_value.set_label("0");
        let (hue_group, hue, hue_value) = scale_group(
            "Hue",
            "Hue rotation in degrees",
            -180.0,
            180.0,
            1.0,
            0.0,
            96,
        );
        hue_value.set_label("0°");
        let (blur_group, blur, blur_value) = scale_group(
            "Blur",
            "Gaussian-style blur radius in pixels",
            0.0,
            50.0,
            1.0,
            0.0,
            96,
        );
        blur_value.set_label("0 px");
        for group in [
            &brightness_group,
            &contrast_group,
            &saturation_group,
            &hue_group,
            &blur_group,
        ] {
            effects_body.append(group);
        }
        let effects_hint = Label::new(Some("Live preview — Apply saves editable parameters"));
        effects_hint.set_halign(Align::Start);
        effects_hint.set_xalign(0.0);
        effects_hint.set_wrap(true);
        effects_hint.add_css_class("paint-option-label");
        effects_body.append(&effects_hint);
        let effects_buttons = GtkBox::new(Orientation::Horizontal, 6);
        effects_buttons.set_homogeneous(true);
        let effects_apply = Button::with_label("Apply Effects");
        effects_apply.add_css_class(style::PRIMARY);
        let effects_cancel = Button::with_label("Cancel Preview");
        effects_cancel.add_css_class(style::SECONDARY);
        effects_buttons.append(&effects_apply);
        effects_buttons.append(&effects_cancel);
        effects_body.append(&effects_buttons);
        effects_section.content().append(&effects_body);
        let effects_controls = EffectControls {
            brightness,
            brightness_value,
            contrast,
            contrast_value,
            saturation,
            saturation_value,
            hue,
            hue_value,
            blur,
            blur_value,
            apply: effects_apply,
            cancel: effects_cancel,
        };

        let this = Rc::new(Self {
            window,
            state: RefCell::new(state),
            canvas: canvas.clone(),
            renderer: RefCell::new(CanvasRenderer::new()),
            view: Cell::new(ViewTransform::new(0.0, 0.0, 1.0)),
            fit_mode: Cell::new(true),
            pan_drag: Cell::new(None),
            mouse_stroke: Cell::new(false),
            stylus_stroke: Cell::new(false),
            last_pointer: Cell::new((0.0, 0.0)),
            window_pointer: Cell::new((0.0, 0.0)),
            status_label,
            zoom_label,
            tool_label,
            undo_button,
            redo_button,
            layer_list,
            tool_rail,
            color_picker,
            color_button,
            size_scale,
            size_value,
            opacity_scale,
            opacity_value,
            stabilizer_scale,
            stabilizer_value,
            stabilization_dropdown,
            hardness_scale,
            hardness_value,
            flow_scale,
            flow_value,
            pressure_curve_scale,
            pressure_curve_value,
            tilt_check,
            tilt_strength_scale,
            tilt_strength_value,
            fill_tolerance_scale,
            fill_tolerance_value,
            fill_ref_active,
            fill_ref_visible,
            gradient_linear,
            gradient_radial,
            transform_scale,
            transform_scale_value,
            transform_angle,
            transform_angle_value,
            transform_apply_button,
            transform_cancel_button,
            options_stack,
            preset_buttons,
            color_palette,
            selection_label,
            selection_clear_buttons,
            layer_opacity_scale,
            layer_opacity_value,
            blend_dropdown,
            alpha_lock_check,
            clipping_check,
            effects_controls,
            effects_preview: RefCell::new(None),
            selection_drag: RefCell::new(None),
            gradient_drag: Cell::new(None),
            transform_drag: Cell::new(None),
            eyedropper_active: Cell::new(false),
            syncing_controls: Cell::new(false),
            draft_timer: RefCell::new(None),
            closing: Cell::new(false),
            last_dir: RefCell::new(glib::home_dir()),
            app_start,
            first_draw_logged: Cell::new(false),
            first_frame_logged: Cell::new(false),
            frame_clock_hooked: Cell::new(false),
            pending_input_at: Cell::new(None),
        });

        // Wire controls and input before presenting.
        this.wire_menu(&menu_entries, &menu_popover);
        this.wire_toolbar();
        this.wire_new_controls();
        this.wire_extra_buttons(
            &zoom_out_button,
            &zoom_in_button,
            &fit_button,
            &add_layer_button,
        );
        this.wire_canvas();
        this.wire_file_drop();
        this.wire_actions();
        this.wire_close();
        this.rebuild_layer_list();
        this.sync_controls_from_state();
        this.update_document_chrome();
        this.update_history_buttons();
        this.tool_rail.select(TOOL_BRUSH);

        // Assemble window content.
        let workspace = GtkBox::new(Orientation::Horizontal, 0);
        workspace.set_hexpand(true);
        workspace.set_vexpand(true);
        workspace.append(this.tool_rail.widget());
        workspace.append(&canvas_area);
        workspace.append(inspector.widget());

        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("paint-root");
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.append(&options_bar);
        root.append(&workspace);
        this.window.content().set_spacing(0);
        this.window.content().append(&root);

        let _ = theme;
        this
    }

    pub fn window(&self) -> &TupaiWindow {
        &self.window
    }

    fn wire_menu(self: &Rc<Self>, entries: &[(Button, &'static str)], popover: &Popover) {
        for (button, action) in entries {
            let weak = Rc::downgrade(self);
            let popover = popover.clone();
            let action = *action;
            button.connect_clicked(move |_| {
                popover.popdown();
                let Some(window) = weak.upgrade() else {
                    return;
                };
                match action {
                    "new" => window.request_action(PendingAction::New),
                    "open" => window.open_picker(),
                    "save" => window.save_current(None),
                    "save-as" => window.save_as(None),
                    "export-png" => window.export_png_dialog(),
                    "crop" => window.crop_dialog(),
                    "resize" => window.resize_dialog(),
                    "undo" => window.undo_pressed(),
                    "redo" => window.redo_pressed(),
                    _ => {}
                }
            });
        }
    }

    fn wire_toolbar(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.undo_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.undo_pressed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.redo_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.redo_pressed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.tool_rail.connect_changed(move |id| {
                if let Some(window) = weak.upgrade() {
                    if let Some(tool) = Tool::from_id(id) {
                        window.set_tool(tool);
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.size_scale.connect_value_changed(move |scale| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let size = scale.value();
                window.state.borrow_mut().set_radius((size * 0.5) as f32);
                window.size_value.set_label(&format!("{size:.0} px"));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.opacity_scale.connect_value_changed(move |scale| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let value = scale.value();
                window
                    .state
                    .borrow_mut()
                    .set_opacity((value / 100.0) as f32);
                window.opacity_value.set_label(&format!("{value:.0}%"));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.color_picker.connect_changed(move |color| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.state.borrow_mut().set_color(rgba8(color));
                if !window.syncing_controls.get() {
                    window.syncing_controls.set(true);
                    window.color_button.set_color(color);
                    window.color_palette.set_color(color);
                    window.syncing_controls.set(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.color_button.connect_changed(move |color| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.state.borrow_mut().set_color(rgba8(color));
                if !window.syncing_controls.get() {
                    window.syncing_controls.set(true);
                    window.color_picker.set_color(color);
                    window.color_palette.set_color(color);
                    window.syncing_controls.set(false);
                }
            });
        }
    }

    fn wire_new_controls(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.stabilizer_scale.connect_value_changed(move |scale| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let value = scale.value();
                window.state.borrow_mut().set_stabilizer(value as f32);
                window.stabilizer_value.set_label(&format!("{value:.1}"));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.stabilization_dropdown
                .connect_selected_notify(move |dropdown| {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    if window.syncing_controls.get() {
                        return;
                    }
                    let Some(mode) = StabilizationMode::from_u8(dropdown.selected() as u8) else {
                        return;
                    };
                    window.state.borrow_mut().set_stabilization(mode);
                    window.set_status(format!("Stabilization: {}.", mode.label()));
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.hardness_scale.connect_value_changed(move |scale| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let value = scale.value();
                window.state.borrow_mut().set_hardness(value as f32);
                window.hardness_value.set_label(&format!("{value:.2}"));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.flow_scale.connect_value_changed(move |scale| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let value = scale.value();
                window.state.borrow_mut().set_flow(value as f32);
                window.flow_value.set_label(&format!("{value:.2}"));
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.pressure_curve_scale
                .connect_value_changed(move |scale| {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    if window.syncing_controls.get() {
                        return;
                    }
                    let value = scale.value();
                    window.state.borrow_mut().set_pressure_curve(value as f32);
                    window
                        .pressure_curve_value
                        .set_label(&format!("{value:.1}"));
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.tilt_check.connect_toggled(move |check| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window
                    .state
                    .borrow_mut()
                    .set_tilt_enabled(check.is_active());
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.tilt_strength_scale
                .connect_value_changed(move |scale| {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    if window.syncing_controls.get() {
                        return;
                    }
                    let value = scale.value();
                    window.state.borrow_mut().set_tilt_strength(value as f32);
                    window.tilt_strength_value.set_label(&format!("{value:.2}"));
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.fill_tolerance_scale
                .connect_value_changed(move |scale| {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    if window.syncing_controls.get() {
                        return;
                    }
                    let value = scale.value();
                    let tolerance = (value / 100.0 * 255.0).round().clamp(0.0, 255.0) as u8;
                    window.state.borrow_mut().set_fill_tolerance(tolerance);
                    window
                        .fill_tolerance_value
                        .set_label(&format!("{value:.0}%"));
                });
        }
        {
            let weak = Rc::downgrade(self);
            let visible = self.fill_ref_visible.clone();
            self.fill_ref_active.connect_toggled(move |active| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                if active.is_active() {
                    window
                        .state
                        .borrow_mut()
                        .set_fill_reference(FillReference::ActiveLayer);
                    window.syncing_controls.set(true);
                    visible.set_active(false);
                    window.syncing_controls.set(false);
                } else if !visible.is_active() {
                    window.syncing_controls.set(true);
                    active.set_active(true);
                    window.syncing_controls.set(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let active = self.fill_ref_active.clone();
            self.fill_ref_visible.connect_toggled(move |visible| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                if visible.is_active() {
                    window
                        .state
                        .borrow_mut()
                        .set_fill_reference(FillReference::VisibleLayers);
                    window.syncing_controls.set(true);
                    active.set_active(false);
                    window.syncing_controls.set(false);
                } else if !active.is_active() {
                    window.syncing_controls.set(true);
                    visible.set_active(true);
                    window.syncing_controls.set(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let radial = self.gradient_radial.clone();
            self.gradient_linear.connect_toggled(move |linear| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                if linear.is_active() {
                    window
                        .state
                        .borrow_mut()
                        .set_gradient_mode(GradientMode::Linear);
                    window.syncing_controls.set(true);
                    radial.set_active(false);
                    window.syncing_controls.set(false);
                } else if !radial.is_active() {
                    window.syncing_controls.set(true);
                    linear.set_active(true);
                    window.syncing_controls.set(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let linear = self.gradient_linear.clone();
            self.gradient_radial.connect_toggled(move |radial| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                if radial.is_active() {
                    window
                        .state
                        .borrow_mut()
                        .set_gradient_mode(GradientMode::Radial);
                    window.syncing_controls.set(true);
                    linear.set_active(false);
                    window.syncing_controls.set(false);
                } else if !linear.is_active() {
                    window.syncing_controls.set(true);
                    radial.set_active(true);
                    window.syncing_controls.set(false);
                }
            });
        }
        for (index, button) in &self.preset_buttons {
            let weak = Rc::downgrade(self);
            let index = *index;
            button.connect_clicked(move |_| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let applied = window.state.borrow_mut().apply_brush_preset(index);
                if applied {
                    window.sync_controls_from_state();
                    let name = BRUSH_PRESETS[index].name;
                    window.set_status(format!(
                        "Brush preset {name} — {:.0}px, {:.0}% opacity, {:.0}% flow, hardness {:.2}, {} {:.1}.",
                        BRUSH_PRESETS[index].size,
                        BRUSH_PRESETS[index].opacity * 100.0,
                        BRUSH_PRESETS[index].flow * 100.0,
                        BRUSH_PRESETS[index].hardness,
                        BRUSH_PRESETS[index].stabilization.label(),
                        BRUSH_PRESETS[index].stabilizer
                    ));
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.color_palette.connect_changed(move |color| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window.state.borrow_mut().set_color(rgba8(color));
                window.syncing_controls.set(true);
                window.color_picker.set_color(color);
                window.color_button.set_color(color);
                window.syncing_controls.set(false);
                window.set_status(format!("Color set to {}.", color.to_hex()));
            });
        }
        for button in &self.selection_clear_buttons {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.clear_selection_pressed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.layer_opacity_scale
                .connect_value_changed(move |scale| {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    if window.syncing_controls.get() {
                        return;
                    }
                    let value = scale.value();
                    window
                        .layer_opacity_value
                        .set_label(&format!("{value:.0}%"));
                    let opacity = (value / 100.0 * 255.0).round().clamp(0.0, 255.0) as u8;
                    let Some(layer) = window.state.borrow().active_layer() else {
                        return;
                    };
                    let result = window.state.borrow_mut().set_layer_opacity(layer, opacity);
                    if matches!(result, Ok(true)) {
                        window.renderer.borrow_mut().invalidate_all();
                        window.canvas.queue_draw();
                        window.update_history_buttons();
                        window.update_document_chrome();
                        window.schedule_draft();
                    }
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.blend_dropdown
                .connect_selected_notify(move |dropdown| {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    if window.syncing_controls.get() {
                        return;
                    }
                    let index = dropdown.selected() as usize;
                    let Some(mode) = BlendMode::ALL.get(index).copied() else {
                        return;
                    };
                    let Some(layer) = window.state.borrow().active_layer() else {
                        return;
                    };
                    let result = window.state.borrow_mut().set_layer_blend_mode(layer, mode);
                    if matches!(result, Ok(true)) {
                        window.renderer.borrow_mut().invalidate_all();
                        window.canvas.queue_draw();
                        window.update_history_buttons();
                        window.update_document_chrome();
                        window.schedule_draft();
                        window.set_status(format!("Blend mode set to {}.", mode.label()));
                    }
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.alpha_lock_check.connect_toggled(move |check| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let Some(layer) = window.state.borrow().active_layer() else {
                    return;
                };
                let result = window
                    .state
                    .borrow_mut()
                    .set_layer_alpha_lock(layer, check.is_active());
                if matches!(result, Ok(true)) {
                    window.update_history_buttons();
                    window.update_document_chrome();
                    window.schedule_draft();
                    window.set_status(if check.is_active() {
                        "Alpha lock enabled for active layer."
                    } else {
                        "Alpha lock disabled."
                    });
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.clipping_check.connect_toggled(move |check| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let Some(layer) = window.state.borrow().active_layer() else {
                    return;
                };
                let result = window
                    .state
                    .borrow_mut()
                    .set_layer_clipping(layer, check.is_active());
                if matches!(result, Ok(true)) {
                    window.renderer.borrow_mut().invalidate_all();
                    window.canvas.queue_draw();
                    window.update_history_buttons();
                    window.update_document_chrome();
                    window.schedule_draft();
                    window.set_status(if check.is_active() {
                        "Clipping mask enabled; layer shows over the layer below."
                    } else {
                        "Clipping mask disabled."
                    });
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.transform_scale.connect_value_changed(move |scale| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let value = scale.value();
                window
                    .transform_scale_value
                    .set_label(&format!("{value:.0}%"));
                if window.state.borrow().is_transforming() {
                    let _ = window
                        .state
                        .borrow_mut()
                        .set_transform_scale((value / 100.0) as f32);
                    window.renderer.borrow_mut().invalidate_all();
                    window.canvas.queue_draw();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.transform_angle.connect_value_changed(move |scale| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let value = scale.value();
                window
                    .transform_angle_value
                    .set_label(&format!("{value:.0}°"));
                if window.state.borrow().is_transforming() {
                    let _ = window.state.borrow_mut().set_transform_angle(value as f32);
                    window.renderer.borrow_mut().invalidate_all();
                    window.canvas.queue_draw();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.transform_apply_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.apply_transform_pressed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.transform_cancel_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.cancel_transform_pressed();
                }
            });
        }
        for scale in [
            &self.effects_controls.brightness,
            &self.effects_controls.contrast,
            &self.effects_controls.saturation,
            &self.effects_controls.hue,
            &self.effects_controls.blur,
        ] {
            let weak = Rc::downgrade(self);
            scale.connect_value_changed(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.effects_preview_changed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.effects_controls.apply.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.apply_effects_pressed();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.effects_controls.cancel.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.cancel_effects_preview();
                }
            });
        }
    }

    fn effects_from_controls(&self) -> ImageEffects {
        ImageEffects {
            brightness: self.effects_controls.brightness.value().round() as i16,
            contrast: self.effects_controls.contrast.value().round() as i16,
            saturation: self.effects_controls.saturation.value().round() as i16,
            hue: self.effects_controls.hue.value().round() as i16,
            blur: self.effects_controls.blur.value().round().clamp(0.0, 50.0) as u8,
        }
        .clamped()
    }

    fn update_effect_labels(&self) {
        self.effects_controls
            .brightness_value
            .set_label(&format!("{:.0}", self.effects_controls.brightness.value()));
        self.effects_controls
            .contrast_value
            .set_label(&format!("{:.0}", self.effects_controls.contrast.value()));
        self.effects_controls
            .saturation_value
            .set_label(&format!("{:.0}", self.effects_controls.saturation.value()));
        self.effects_controls
            .hue_value
            .set_label(&format!("{:.0}°", self.effects_controls.hue.value()));
        self.effects_controls
            .blur_value
            .set_label(&format!("{:.0} px", self.effects_controls.blur.value()));
    }

    fn effects_preview_changed(&self) {
        if self.syncing_controls.get() {
            return;
        }
        let effects = self.effects_from_controls();
        self.update_effect_labels();
        *self.effects_preview.borrow_mut() = Some(effects);
        self.renderer.borrow_mut().invalidate_all();
        self.canvas.queue_draw();
        self.set_status("Effect preview — click Apply Effects to keep these parameters.");
    }

    fn cancel_effects_preview(self: &Rc<Self>) {
        if self.effects_preview.borrow_mut().take().is_some() {
            self.renderer.borrow_mut().invalidate_all();
            self.canvas.queue_draw();
            self.sync_controls_from_state();
            self.set_status("Effect preview cancelled.");
        }
    }

    fn apply_effects_pressed(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() || self.state.borrow().is_transforming() {
            self.set_status("Finish or cancel the active edit before applying effects.");
            return;
        }
        let effects = self
            .effects_preview
            .borrow_mut()
            .take()
            .unwrap_or_else(|| self.effects_from_controls());
        let result = self.state.borrow_mut().set_image_effects(effects);
        match result {
            Ok(changed) => {
                if changed {
                    self.renderer.borrow_mut().invalidate_all();
                    self.canvas.queue_draw();
                    self.update_history_buttons();
                    self.update_document_chrome();
                    self.schedule_draft();
                    self.set_status(
                        "Applied editable effects (parameters saved with the project).",
                    );
                } else {
                    self.set_status("Effects unchanged.");
                }
                self.sync_controls_from_state();
            }
            Err(error) => {
                show_error_dialog(
                    self.window.window(),
                    "Could Not Apply Effects",
                    &error.to_string(),
                );
            }
        }
    }

    fn ensure_effects_committed(self: &Rc<Self>) -> Result<bool, PaintError> {
        let Some(effects) = self.effects_preview.borrow_mut().take() else {
            return Ok(false);
        };
        match self.state.borrow_mut().set_image_effects(effects) {
            Ok(changed) => {
                if changed {
                    self.update_history_buttons();
                    self.update_document_chrome();
                    self.schedule_draft();
                }
                Ok(changed)
            }
            Err(error) => {
                *self.effects_preview.borrow_mut() = Some(effects);
                Err(error)
            }
        }
    }

    fn clear_selection_pressed(self: &Rc<Self>) {
        if self.state.borrow_mut().clear_selection() {
            self.update_selection_label();
            self.canvas.queue_draw();
            self.set_status("Selection cleared.");
        }
    }

    fn update_selection_label(&self) {
        let (text, has) = {
            let state = self.state.borrow();
            match (state.selection_shape(), state.selection_mask()) {
                (Some(shape), Some(mask)) => {
                    let kind = match shape {
                        SelectionShape::Rect { .. } => "Rect",
                        SelectionShape::Polygon(_) => "Freehand",
                    };
                    (format!("{kind} selection · {} px", mask.count()), true)
                }
                _ => ("No selection".to_owned(), false),
            }
        };
        self.selection_label.set_label(&text);
        for button in &self.selection_clear_buttons {
            button.set_sensitive(has);
        }
    }

    fn sync_layer_controls(&self) {
        let (opacity, blend, alpha_lock, clipping, paintable) = {
            let state = self.state.borrow();
            let active = state.active_layer();
            active
                .and_then(|id| {
                    state.document().layer(id).map(|layer| {
                        (
                            layer.opacity(),
                            layer.blend_mode(),
                            layer.alpha_lock(),
                            layer.clipping(),
                            layer.is_paint(),
                        )
                    })
                })
                .unwrap_or((255, BlendMode::Normal, false, false, false))
        };
        let previous = self.syncing_controls.replace(true);
        let percent = f64::from(opacity) / 255.0 * 100.0;
        self.layer_opacity_scale.set_value(percent);
        self.layer_opacity_value
            .set_label(&format!("{percent:.0}%"));
        self.layer_opacity_scale.set_sensitive(paintable);
        self.blend_dropdown.set_selected(blend.to_u8() as u32);
        self.blend_dropdown.set_sensitive(paintable);
        self.alpha_lock_check.set_active(alpha_lock);
        self.alpha_lock_check.set_sensitive(paintable);
        self.clipping_check.set_active(clipping);
        self.clipping_check.set_sensitive(paintable);
        self.syncing_controls.set(previous);
    }

    fn options_page_for(tool: Tool) -> &'static str {
        match tool {
            Tool::Brush | Tool::Eraser => "ink",
            Tool::Fill => "fill",
            Tool::Gradient => "gradient",
            Tool::SelectRect | Tool::SelectFreehand => "select",
            Tool::Transform => "transform",
            _ => "simple",
        }
    }

    fn sync_tool_options(&self, tool: Tool) {
        self.options_stack
            .set_visible_child_name(Self::options_page_for(tool));
    }

    fn wire_extra_buttons(
        self: &Rc<Self>,
        zoom_out_button: &Button,
        zoom_in_button: &Button,
        fit_button: &Button,
        add_layer_button: &Button,
    ) {
        {
            let weak = Rc::downgrade(self);
            zoom_out_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.zoom_by(1.0 / ZOOM_STEP);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            zoom_in_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.zoom_by(ZOOM_STEP);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            fit_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.fit_view();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            add_layer_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.add_layer_pressed();
                }
            });
        }
    }

    fn wire_canvas(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.canvas.set_draw_func(move |area, cr, width, height| {
                if let Some(window) = weak.upgrade() {
                    window.draw_canvas(area, cr, width, height);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let motion = EventControllerMotion::new();
            motion.connect_motion(move |_, x, y| {
                if let Some(window) = weak.upgrade() {
                    window.last_pointer.set((x, y));
                }
            });
            self.canvas.add_controller(motion);
        }
        {
            let weak = Rc::downgrade(self);
            let motion = EventControllerMotion::new();
            motion.set_propagation_phase(gtk::PropagationPhase::Capture);
            motion.connect_motion(move |_, x, y| {
                if let Some(window) = weak.upgrade() {
                    window.window_pointer.set((x, y));
                }
            });
            self.window.window().add_controller(motion);
        }
        // Mouse/pointer drag: paint, erase or pan.
        {
            let weak = Rc::downgrade(self);
            let drag = GestureDrag::new();
            drag.set_button(gdk::BUTTON_PRIMARY);
            drag.connect_drag_begin(move |gesture, x, y| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if is_stylus_event(gesture) {
                    return;
                }
                window.canvas.grab_focus();
                let tool = window.state.borrow().tool();
                if tool == Tool::Pan {
                    if window.state.borrow().is_stroking() {
                        return;
                    }
                    let view = window.current_view();
                    window.pan_drag.set(Some(PanBase { view }));
                    window.fit_mode.set(false);
                    window.view.set(view);
                    window.canvas.set_cursor_from_name(Some("grabbing"));
                } else {
                    window.handle_touch_begin(x, y, MOUSE_PRESSURE, Instant::now());
                }
            });
            let weak = Rc::downgrade(self);
            drag.connect_drag_update(move |gesture, dx, dy| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if is_stylus_event(gesture) {
                    return;
                }
                if let Some(base) = window.pan_drag.get() {
                    let view = base.view.pan_by(dx, dy);
                    window.view.set(view);
                    window.fit_mode.set(false);
                    window.canvas.queue_draw();
                    return;
                }
                let Some((sx, sy)) = gesture.start_point() else {
                    return;
                };
                window.handle_touch_move(sx + dx, sy + dy, MOUSE_PRESSURE, Instant::now());
            });
            let weak = Rc::downgrade(self);
            drag.connect_drag_end(move |gesture, dx, dy| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if is_stylus_event(gesture) {
                    return;
                }
                if window.pan_drag.take().is_some() {
                    let tool = window.state.borrow().tool();
                    window.canvas.set_cursor_from_name(Some(tool_cursor(tool)));
                    return;
                }
                if let Some((sx, sy)) = gesture.start_point() {
                    window.handle_touch_end(sx + dx, sy + dy, MOUSE_PRESSURE, Instant::now());
                }
            });
            self.canvas.add_controller(drag);
        }
        // Middle mouse button pans regardless of the active tool.
        {
            let weak = Rc::downgrade(self);
            let drag = GestureDrag::new();
            drag.set_button(gdk::BUTTON_MIDDLE);
            drag.connect_drag_begin(move |_, _x, _y| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let view = window.current_view();
                window.pan_drag.set(Some(PanBase { view }));
                window.fit_mode.set(false);
                window.view.set(view);
                window.canvas.set_cursor_from_name(Some("grabbing"));
            });
            let weak = Rc::downgrade(self);
            drag.connect_drag_update(move |_, dx, dy| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if let Some(base) = window.pan_drag.get() {
                    let view = base.view.pan_by(dx, dy);
                    window.view.set(view);
                    window.fit_mode.set(false);
                    window.canvas.queue_draw();
                }
            });
            let weak = Rc::downgrade(self);
            drag.connect_drag_end(move |_, _, _| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.pan_drag.set(None);
                let tool = window.state.borrow().tool();
                window.canvas.set_cursor_from_name(Some(tool_cursor(tool)));
            });
            self.canvas.add_controller(drag);
        }
        // Stylus input with pressure and tilt axes.
        {
            let stylus = GestureStylus::new();
            stylus.set_stylus_only(true);
            let weak = Rc::downgrade(self);
            stylus.connect_down(move |gesture, x, y| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.canvas.grab_focus();
                let tool = window.state.borrow().tool();
                if tool == Tool::Pan {
                    return;
                }
                let (pressure, tilt_x, tilt_y) = stylus_input(gesture);
                if matches!(tool, Tool::Brush | Tool::Eraser) {
                    let started = window.begin_stroke_with_tilt(
                        x,
                        y,
                        pressure,
                        tilt_x,
                        tilt_y,
                        Instant::now(),
                    );
                    window.stylus_stroke.set(started);
                } else {
                    window.handle_touch_begin(x, y, pressure, Instant::now());
                }
            });
            let weak = Rc::downgrade(self);
            stylus.connect_motion(move |gesture, x, y| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let (pressure, tilt_x, tilt_y) = stylus_input(gesture);
                if window.stylus_stroke.get() {
                    window.continue_stroke_with_tilt(
                        x,
                        y,
                        pressure,
                        tilt_x,
                        tilt_y,
                        Instant::now(),
                    );
                } else {
                    window.handle_touch_move(x, y, pressure, Instant::now());
                }
            });
            let weak = Rc::downgrade(self);
            stylus.connect_up(move |gesture, x, y| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let (pressure, tilt_x, tilt_y) = stylus_input(gesture);
                if window.stylus_stroke.replace(false) {
                    window.finish_stroke_with_tilt(x, y, pressure, tilt_x, tilt_y, Instant::now());
                } else {
                    window.handle_touch_end(x, y, pressure, Instant::now());
                }
            });
            let weak = Rc::downgrade(self);
            stylus.connect_cancel(move |gesture, _sequence| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let _ = gesture;
                if window.stylus_stroke.replace(false) {
                    window.cancel_active_stroke();
                }
            });
            self.canvas.add_controller(stylus);
        }
        // Wheel/touchpad zoom around the pointer.
        {
            let weak = Rc::downgrade(self);
            let scroll = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
            scroll.connect_scroll(move |_, _dx, dy| {
                let Some(window) = weak.upgrade() else {
                    return Propagation::Proceed;
                };
                if !dy.is_finite() || dy == 0.0 {
                    return Propagation::Proceed;
                }
                let (wx, wy) = window.window_pointer.get();
                let inside_canvas = window
                    .canvas
                    .compute_bounds(window.window.window())
                    .is_some_and(|bounds| {
                        let bx = f64::from(bounds.x());
                        let by = f64::from(bounds.y());
                        let bw = f64::from(bounds.width());
                        let bh = f64::from(bounds.height());
                        wx >= bx && wx <= bx + bw && wy >= by && wy <= by + bh
                    });
                if trace_enabled() {
                    trace_line(&format!(
                        "scroll dy={dy:.2} pointer=({wx:.1},{wy:.1}) inside_canvas={inside_canvas}"
                    ));
                }
                if !inside_canvas {
                    return Propagation::Proceed;
                }
                let factor = 1.15_f64.powf(-dy.clamp(-4.0, 4.0));
                let (px, py) = window.last_pointer.get();
                let view = window.current_view();
                let width = f64::from(window.canvas.width().max(1));
                let height = f64::from(window.canvas.height().max(1));
                let anchor_x = if px > 0.0 && px < width {
                    px
                } else {
                    width / 2.0
                };
                let anchor_y = if py > 0.0 && py < height {
                    py
                } else {
                    height / 2.0
                };
                let zoomed = view.zoom_at(anchor_x, anchor_y, factor);
                window.fit_mode.set(false);
                window.view.set(zoomed);
                window.canvas.queue_draw();
                Propagation::Stop
            });
            self.canvas.add_controller(scroll);
        }
        // Escape cancels an in-progress gesture.
        {
            let weak = Rc::downgrade(self);
            let key = EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            key.connect_key_pressed(move |_, keyval, _, _| {
                let Some(window) = weak.upgrade() else {
                    return Propagation::Proceed;
                };
                if keyval != gdk::Key::Escape {
                    return Propagation::Proceed;
                }
                if window.state.borrow().is_stroking() {
                    window.cancel_active_stroke();
                    Propagation::Stop
                } else if window.selection_drag.borrow_mut().take().is_some() {
                    window.canvas.queue_draw();
                    Propagation::Stop
                } else if window.gradient_drag.take().is_some() {
                    window.canvas.queue_draw();
                    Propagation::Stop
                } else if window.state.borrow().is_transforming() {
                    window.cancel_transform_pressed();
                    Propagation::Stop
                } else if window.effects_preview.borrow().is_some() {
                    window.cancel_effects_preview();
                    Propagation::Stop
                } else if window.state.borrow().has_selection() {
                    window.clear_selection_pressed();
                    Propagation::Stop
                } else {
                    Propagation::Proceed
                }
            });
            self.window.window().add_controller(key);
        }
    }

    fn wire_file_drop(self: &Rc<Self>) {
        let drop = DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            let Some(window) = weak.upgrade() else {
                return false;
            };
            let Some(path) = dropped_file_path(value) else {
                return false;
            };
            window.request_action(PendingAction::Open(path));
            true
        });
        self.window.window().add_controller(drop);
    }

    fn wire_actions(self: &Rc<Self>) {
        let Some(application) = self.window.window().application() else {
            return;
        };
        let window = self.window.window().clone();
        let entries: Vec<(&str, Box<dyn Fn(&Rc<Self>)>)> = vec![
            ("new", Box::new(|w| w.request_action(PendingAction::New))),
            ("open", Box::new(|w| w.open_picker())),
            ("save", Box::new(|w| w.save_current(None))),
            ("save-as", Box::new(|w| w.save_as(None))),
            ("export-png", Box::new(|w| w.export_png_dialog())),
            ("crop", Box::new(|w| w.crop_dialog())),
            ("resize", Box::new(|w| w.resize_dialog())),
            ("undo", Box::new(|w| w.undo_pressed())),
            ("redo", Box::new(|w| w.redo_pressed())),
            ("tool-brush", Box::new(|w| w.set_tool(Tool::Brush))),
            ("tool-eraser", Box::new(|w| w.set_tool(Tool::Eraser))),
            ("tool-fill", Box::new(|w| w.set_tool(Tool::Fill))),
            (
                "tool-eyedropper",
                Box::new(|w| w.set_tool(Tool::Eyedropper)),
            ),
            (
                "tool-select-rect",
                Box::new(|w| w.set_tool(Tool::SelectRect)),
            ),
            (
                "tool-select-freehand",
                Box::new(|w| w.set_tool(Tool::SelectFreehand)),
            ),
            ("tool-gradient", Box::new(|w| w.set_tool(Tool::Gradient))),
            ("tool-transform", Box::new(|w| w.set_tool(Tool::Transform))),
            ("tool-pan", Box::new(|w| w.set_tool(Tool::Pan))),
            ("zoom-in", Box::new(|w| w.zoom_by(ZOOM_STEP))),
            ("zoom-out", Box::new(|w| w.zoom_by(1.0 / ZOOM_STEP))),
            ("fit", Box::new(|w| w.fit_view())),
            ("add-layer", Box::new(|w| w.add_layer_pressed())),
            ("effects-apply", Box::new(|w| w.apply_effects_pressed())),
            ("effects-cancel", Box::new(|w| w.cancel_effects_preview())),
            ("selection-clear", Box::new(|w| w.clear_selection_pressed())),
            ("transform-apply", Box::new(|w| w.apply_transform_pressed())),
            (
                "transform-cancel",
                Box::new(|w| w.cancel_transform_pressed()),
            ),
        ];
        for (name, handler) in entries {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(window) = weak.upgrade() {
                    handler(&window);
                }
            });
            window.add_action(&action);
        }
        for (action, accels) in [
            ("win.new", vec!["<Control>n"]),
            ("win.open", vec!["<Control>o"]),
            ("win.save", vec!["<Control>s"]),
            ("win.save-as", vec!["<Control><Shift>s"]),
            ("win.export-png", vec!["<Control>e"]),
            ("win.crop", vec!["<Control><Shift>c"]),
            ("win.resize", vec!["<Control><Shift>r"]),
            ("win.undo", vec!["<Control>z"]),
            ("win.redo", vec!["<Control><Shift>z", "<Control>y"]),
            ("win.tool-brush", vec!["b"]),
            ("win.tool-eraser", vec!["e"]),
            ("win.tool-fill", vec!["f"]),
            ("win.tool-eyedropper", vec!["i"]),
            ("win.tool-select-rect", vec!["m"]),
            ("win.tool-select-freehand", vec!["l"]),
            ("win.tool-gradient", vec!["g"]),
            ("win.tool-transform", vec!["t"]),
            ("win.tool-pan", vec!["h"]),
            ("win.zoom-in", vec!["plus", "equal"]),
            ("win.zoom-out", vec!["minus"]),
            ("win.fit", vec!["0"]),
            ("win.add-layer", vec!["<Control><Shift>n"]),
        ] {
            application.set_accels_for_action(action, &accels);
        }
    }

    fn wire_close(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.window().connect_close_request(move |_| {
            let Some(window) = weak.upgrade() else {
                return Propagation::Proceed;
            };
            window.on_close_request()
        });
    }

    fn on_close_request(self: &Rc<Self>) -> Propagation {
        if self.closing.get() {
            return Propagation::Proceed;
        }
        if self.state.borrow().is_stroking() {
            self.cancel_active_stroke();
        }
        if self.state.borrow().is_transforming() {
            self.cancel_transform_pressed();
        }
        if let Err(error) = self.ensure_effects_committed() {
            show_error_dialog(
                self.window.window(),
                "Could Not Apply Effects",
                &error.to_string(),
            );
            return Propagation::Stop;
        }
        if !self.state.borrow().is_dirty() {
            let _ = self.state.borrow().clear_draft();
            self.closing.set(true);
            return Propagation::Proceed;
        }
        let name = self.state.borrow().display_name();
        let weak = Rc::downgrade(self);
        ask_dirty_choice(self.window.window(), &name, move |choice| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            match choice {
                DirtyChoice::Cancel => {
                    window.set_status("Close cancelled.");
                }
                DirtyChoice::Discard => {
                    let result = window.state.borrow().clear_draft();
                    if let Err(error) = result {
                        show_error_dialog(
                            window.window.window(),
                            "Draft Cleanup Failed",
                            &error.to_string(),
                        );
                        return;
                    }
                    window.closing.set(true);
                    window.window.window().close();
                }
                DirtyChoice::Save => {
                    let weak_close = Rc::downgrade(&window);
                    window.save_current(Some(Box::new(move || {
                        if let Some(window) = weak_close.upgrade() {
                            window.closing.set(true);
                            window.window.window().close();
                        }
                    })));
                }
            }
        });
        Propagation::Stop
    }

    // ------------------------------------------------------------ state helpers

    fn current_view(&self) -> ViewTransform {
        if self.fit_mode.get() {
            let state = self.state.borrow();
            let doc_w = f64::from(state.document().width());
            let doc_h = f64::from(state.document().height());
            let view = ViewTransform::fit(
                f64::from(self.canvas.width().max(1)),
                f64::from(self.canvas.height().max(1)),
                doc_w,
                doc_h,
            );
            self.view.set(view);
            view
        } else {
            self.view.get()
        }
    }

    fn fit_view(self: &Rc<Self>) {
        self.fit_mode.set(true);
        let view = self.current_view();
        self.view.set(view);
        self.canvas.queue_draw();
        self.set_status("Canvas fitted to window.");
    }

    fn zoom_by(self: &Rc<Self>, factor: f64) {
        let view = self.current_view();
        let width = f64::from(self.canvas.width().max(1));
        let height = f64::from(self.canvas.height().max(1));
        let zoomed = view.zoom_at(width / 2.0, height / 2.0, factor);
        self.fit_mode.set(false);
        self.view.set(zoomed);
        self.canvas.queue_draw();
    }

    fn set_tool(self: &Rc<Self>, tool: Tool) {
        if self.state.borrow().is_stroking() {
            self.cancel_active_stroke();
        }
        let was_transforming = self.state.borrow().is_transforming();
        self.state.borrow_mut().set_tool(tool);
        if was_transforming && tool != Tool::Transform {
            self.renderer.borrow_mut().invalidate_all();
            self.canvas.queue_draw();
            self.transform_apply_button.set_sensitive(false);
            self.transform_cancel_button.set_sensitive(false);
        }
        if self.tool_rail.selected().as_deref() != Some(tool.id()) {
            self.tool_rail.select(tool.id());
        }
        self.tool_label.set_label(tool.label());
        self.sync_tool_options(tool);
        self.canvas.set_cursor_from_name(Some(tool_cursor(tool)));
        let hint = match tool {
            Tool::Brush => {
                "Brush — drag to paint; pressure shapes size and flow, tilt orients the dab, Smooth stabilizes."
            }
            Tool::Eraser => "Eraser — drag on the canvas to erase.",
            Tool::Fill => {
                "Fill — click a region; set tolerance and Active/All visible layers above."
            }
            Tool::Eyedropper => {
                "Eyedropper — click or drag over the canvas to pick a visible color."
            }
            Tool::SelectRect => {
                "Rect Select — drag a rectangle; painting and fills stay inside it."
            }
            Tool::SelectFreehand => {
                "Freehand Select — draw a closed lasso; painting and fills stay inside it."
            }
            Tool::Gradient => "Gradient — drag start to end; choose Linear or Radial.",
            Tool::Transform => "Transform — drag to move; set Scale/Rotate; then Apply or Cancel.",
            Tool::Pan => "Pan — drag to move the canvas; scroll to zoom.",
        };
        self.set_status(hint);
    }

    fn set_status(&self, text: impl Into<String>) {
        self.status_label.set_label(&text.into());
    }

    fn update_history_buttons(&self) {
        let state = self.state.borrow();
        self.undo_button.set_sensitive(state.can_undo());
        self.redo_button.set_sensitive(state.can_redo());
    }

    fn update_document_chrome(&self) {
        let state = self.state.borrow();
        let name = state.display_name();
        let dirty_mark = if state.is_dirty() { " •" } else { "" };
        let doc = state.document();
        let subtitle = format!("{name}{dirty_mark} · {}×{}", doc.width(), doc.height());
        self.window.header().set_subtitle(Some(&subtitle));
        self.window
            .window()
            .set_title(Some(&format!("{APP_NAME} — {name}{dirty_mark}")));
    }

    fn sync_controls_from_state(&self) {
        let (
            color,
            size,
            opacity,
            stabilizer,
            stabilization,
            hardness,
            flow,
            pressure_curve,
            tilt_enabled,
            tilt_strength,
            tolerance,
            reference,
            gradient_mode,
            tool,
            effects,
        ) = {
            let state = self.state.borrow();
            (
                drawing_color(state.color()),
                f64::from(state.brush_size()),
                f64::from(state.opacity()) * 100.0,
                f64::from(state.stabilizer()),
                state.stabilization(),
                f64::from(state.hardness()),
                f64::from(state.flow()),
                f64::from(state.pressure_curve()),
                state.tilt_enabled(),
                f64::from(state.tilt_strength()),
                f64::from(state.fill_tolerance()) / 255.0 * 100.0,
                state.fill_reference(),
                state.gradient_mode(),
                state.tool(),
                state.image_effects(),
            )
        };
        let previous = self.syncing_controls.replace(true);
        self.color_picker.set_color(color);
        self.color_button.set_color(color);
        self.color_palette.set_color(color);
        self.size_scale.set_value(size);
        self.size_value.set_label(&format!("{size:.0} px"));
        self.opacity_scale.set_value(opacity);
        self.opacity_value.set_label(&format!("{opacity:.0}%"));
        self.stabilizer_scale.set_value(stabilizer);
        self.stabilizer_value.set_label(&format!("{stabilizer:.1}"));
        self.stabilization_dropdown.set_selected(
            StabilizationMode::ALL
                .iter()
                .position(|mode| *mode == stabilization)
                .unwrap_or(0) as u32,
        );
        self.hardness_scale.set_value(hardness);
        self.hardness_value.set_label(&format!("{hardness:.2}"));
        self.flow_scale.set_value(flow);
        self.flow_value.set_label(&format!("{flow:.2}"));
        self.pressure_curve_scale.set_value(pressure_curve);
        self.pressure_curve_value
            .set_label(&format!("{pressure_curve:.1}"));
        self.tilt_check.set_active(tilt_enabled);
        self.tilt_strength_scale.set_value(tilt_strength);
        self.tilt_strength_value
            .set_label(&format!("{tilt_strength:.2}"));
        self.fill_tolerance_scale.set_value(tolerance);
        self.fill_tolerance_value
            .set_label(&format!("{tolerance:.0}%"));
        self.fill_ref_active
            .set_active(matches!(reference, FillReference::ActiveLayer));
        self.fill_ref_visible
            .set_active(matches!(reference, FillReference::VisibleLayers));
        self.gradient_linear
            .set_active(matches!(gradient_mode, GradientMode::Linear));
        self.gradient_radial
            .set_active(matches!(gradient_mode, GradientMode::Radial));
        self.tool_label.set_label(tool.label());
        self.sync_tool_options(tool);
        self.canvas.set_cursor_from_name(Some(tool_cursor(tool)));
        self.effects_controls
            .brightness
            .set_value(f64::from(effects.brightness));
        self.effects_controls
            .contrast
            .set_value(f64::from(effects.contrast));
        self.effects_controls
            .saturation
            .set_value(f64::from(effects.saturation));
        self.effects_controls.hue.set_value(f64::from(effects.hue));
        self.effects_controls
            .blur
            .set_value(f64::from(effects.blur));
        self.update_effect_labels();
        self.syncing_controls.set(previous);
        if self.tool_rail.selected().as_deref() != Some(tool.id()) {
            self.tool_rail.select(tool.id());
        }
        self.sync_layer_controls();
        self.update_selection_label();
    }

    fn rebuild_layer_list(self: &Rc<Self>) {
        self.sync_layer_controls();
        let rows: Vec<(LayerId, String, bool, bool, bool)> = {
            let state = self.state.borrow();
            let document = state.document();
            let active = state.active_layer();
            document
                .layers_top_down()
                .into_iter()
                .filter_map(|id| {
                    let layer = document.layer(id)?;
                    Some((
                        id,
                        layer.name().to_owned(),
                        layer.visible(),
                        layer.is_paint(),
                        active == Some(id),
                    ))
                })
                .collect()
        };
        while let Some(child) = self.layer_list.first_child() {
            self.layer_list.remove(&child);
        }
        for (id, name, visible, is_paint, active) in rows {
            let row = GtkBox::new(Orientation::Horizontal, 2);
            row.add_css_class("paint-layer-row");
            if active {
                row.add_css_class("tupai-selected");
            }
            let visibility_icon = Image::from_icon_name(if visible {
                "view-reveal-symbolic"
            } else {
                "view-conceal-symbolic"
            });
            let visibility_button = Button::new();
            visibility_button.add_css_class("paint-layer-icon-button");
            visibility_button.add_css_class(style::FLAT);
            visibility_button.set_child(Some(&visibility_icon));
            visibility_button.set_tooltip_text(Some(if visible {
                "Hide layer"
            } else {
                "Show layer"
            }));
            visibility_button.update_property(&[gtk::accessible::Property::Label(&format!(
                "{} layer {name}",
                if visible { "Hide" } else { "Show" }
            ))]);
            let select_button = Button::with_label(&name);
            select_button.add_css_class("paint-layer-select");
            select_button.add_css_class(style::FLAT);
            select_button.set_hexpand(true);
            select_button.set_halign(Align::Fill);
            select_button.set_sensitive(is_paint);
            if !is_paint {
                select_button.set_tooltip_text(Some("Group layer"));
            }
            row.append(&visibility_button);
            row.append(&select_button);
            self.layer_list.append(&row);

            {
                let weak = Rc::downgrade(self);
                visibility_button.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.toggle_layer_visibility(id);
                    }
                });
            }
            {
                let weak = Rc::downgrade(self);
                select_button.connect_clicked(move |_| {
                    if let Some(window) = weak.upgrade() {
                        window.select_layer(id);
                    }
                });
            }
        }
    }

    fn select_layer(self: &Rc<Self>, id: LayerId) {
        if self.state.borrow().is_stroking() {
            return;
        }
        if self.state.borrow_mut().select_layer(id) {
            let name = self
                .state
                .borrow()
                .document()
                .layer(id)
                .map(|layer| layer.name().to_owned())
                .unwrap_or_default();
            self.rebuild_layer_list();
            self.set_status(format!("Selected layer {name}."));
        }
    }

    fn toggle_layer_visibility(self: &Rc<Self>, id: LayerId) {
        if self.state.borrow().is_stroking() {
            return;
        }
        let visible = self
            .state
            .borrow()
            .document()
            .layer(id)
            .map(|layer| layer.visible())
            .unwrap_or(false);
        let result = self.state.borrow_mut().set_layer_visible(id, !visible);
        match result {
            Ok(true) => {
                self.renderer.borrow_mut().invalidate_all();
                self.canvas.queue_draw();
                self.rebuild_layer_list();
                self.update_history_buttons();
                self.update_document_chrome();
                self.schedule_draft();
                let state = self.state.borrow();
                let name = state
                    .document()
                    .layer(id)
                    .map(|layer| layer.name().to_owned())
                    .unwrap_or_default();
                drop(state);
                self.set_status(format!(
                    "{} layer {name}.",
                    if visible { "Hidden" } else { "Shown" }
                ));
            }
            Ok(false) => {}
            Err(error) => self.set_status(format!("Layer change failed: {error}")),
        }
    }

    fn add_layer_pressed(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() {
            return;
        }
        let result = self.state.borrow_mut().add_layer();
        match result {
            Ok(id) => {
                self.renderer.borrow_mut().invalidate_all();
                self.canvas.queue_draw();
                self.rebuild_layer_list();
                self.update_history_buttons();
                self.update_document_chrome();
                self.schedule_draft();
                let name = self
                    .state
                    .borrow()
                    .document()
                    .layer(id)
                    .map(|layer| layer.name().to_owned())
                    .unwrap_or_default();
                self.set_status(format!("Added paint layer {name}."));
            }
            Err(error) => self.set_status(format!("Could not add layer: {error}")),
        }
    }

    fn undo_pressed(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() {
            self.cancel_active_stroke();
            return;
        }
        if self.state.borrow().is_transforming() {
            self.cancel_transform_pressed();
            return;
        }
        if self.effects_preview.borrow_mut().take().is_some() {
            self.renderer.borrow_mut().invalidate_all();
            self.canvas.queue_draw();
        }
        let result = self.state.borrow_mut().undo();
        match result {
            Ok(()) => {
                self.renderer.borrow_mut().invalidate_all();
                self.canvas.queue_draw();
                self.rebuild_layer_list();
                self.sync_controls_from_state();
                self.update_history_buttons();
                self.update_document_chrome();
                self.schedule_draft();
                self.set_status("Undo.");
            }
            Err(PaintError::Document(delima_paint::DocumentError::NothingToUndo)) => {}
            Err(error) => self.set_status(format!("Undo failed: {error}")),
        }
    }

    fn redo_pressed(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() || self.state.borrow().is_transforming() {
            return;
        }
        if self.effects_preview.borrow_mut().take().is_some() {
            self.renderer.borrow_mut().invalidate_all();
            self.canvas.queue_draw();
        }
        let result = self.state.borrow_mut().redo();
        match result {
            Ok(()) => {
                self.renderer.borrow_mut().invalidate_all();
                self.canvas.queue_draw();
                self.rebuild_layer_list();
                self.sync_controls_from_state();
                self.update_history_buttons();
                self.update_document_chrome();
                self.schedule_draft();
                self.set_status("Redo.");
            }
            Err(PaintError::Document(delima_paint::DocumentError::NothingToRedo)) => {}
            Err(error) => self.set_status(format!("Redo failed: {error}")),
        }
    }

    // ------------------------------------------------------------ strokes

    fn begin_stroke(
        self: &Rc<Self>,
        widget_x: f64,
        widget_y: f64,
        pressure: f32,
        input_at: Instant,
    ) -> bool {
        self.begin_stroke_with_tilt(widget_x, widget_y, pressure, 0.0, 0.0, input_at)
    }

    fn begin_stroke_with_tilt(
        self: &Rc<Self>,
        widget_x: f64,
        widget_y: f64,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        input_at: Instant,
    ) -> bool {
        let view = self.current_view();
        let (doc_x, doc_y) = view.screen_to_doc(widget_x, widget_y);
        {
            let state = self.state.borrow();
            let doc = state.document();
            if doc_x < 0.0
                || doc_y < 0.0
                || doc_x > f64::from(doc.width())
                || doc_y > f64::from(doc.height())
            {
                return false;
            }
        }
        let step_start = Instant::now();
        let result = self.state.borrow_mut().pointer_down_with_tilt(
            doc_x as f32,
            doc_y as f32,
            pressure,
            tilt_x,
            tilt_y,
        );
        match result {
            Ok(update) => {
                if trace_enabled() {
                    trace_line(&format!(
                        "stroke_step=down process_us={} dabs={} dirty_tiles={}",
                        step_start.elapsed().as_micros(),
                        update.dabs,
                        update.dirty_tiles.len()
                    ));
                }
                self.apply_stroke_update(&update, input_at);
                self.update_history_buttons();
                true
            }
            Err(error) => {
                self.set_status(format!("Stroke failed: {error}"));
                false
            }
        }
    }

    fn continue_stroke(
        self: &Rc<Self>,
        widget_x: f64,
        widget_y: f64,
        pressure: f32,
        input_at: Instant,
    ) {
        self.continue_stroke_with_tilt(widget_x, widget_y, pressure, 0.0, 0.0, input_at);
    }

    fn continue_stroke_with_tilt(
        self: &Rc<Self>,
        widget_x: f64,
        widget_y: f64,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        input_at: Instant,
    ) {
        if !self.state.borrow().is_stroking() {
            return;
        }
        let view = self.current_view();
        let (doc_x, doc_y) = view.screen_to_doc(widget_x, widget_y);
        let step_start = Instant::now();
        let result = self.state.borrow_mut().pointer_move_with_tilt(
            doc_x as f32,
            doc_y as f32,
            pressure,
            tilt_x,
            tilt_y,
        );
        match result {
            Ok(update) => {
                if trace_enabled() {
                    trace_line(&format!(
                        "stroke_step=move process_us={} dabs={} dirty_tiles={}",
                        step_start.elapsed().as_micros(),
                        update.dabs,
                        update.dirty_tiles.len()
                    ));
                }
                self.apply_stroke_update(&update, input_at)
            }
            Err(error) => {
                self.set_status(format!("Stroke failed: {error}"));
                self.update_history_buttons();
            }
        }
    }

    fn finish_stroke(
        self: &Rc<Self>,
        widget_x: f64,
        widget_y: f64,
        pressure: f32,
        input_at: Instant,
    ) {
        self.finish_stroke_with_tilt(widget_x, widget_y, pressure, 0.0, 0.0, input_at);
    }

    fn finish_stroke_with_tilt(
        self: &Rc<Self>,
        widget_x: f64,
        widget_y: f64,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        input_at: Instant,
    ) {
        if !self.state.borrow().is_stroking() {
            return;
        }
        let view = self.current_view();
        let (doc_x, doc_y) = view.screen_to_doc(widget_x, widget_y);
        let step_start = Instant::now();
        let result = self.state.borrow_mut().pointer_up_with_tilt(
            doc_x as f32,
            doc_y as f32,
            pressure,
            tilt_x,
            tilt_y,
        );
        match result {
            Ok(update) => {
                if trace_enabled() {
                    trace_line(&format!(
                        "stroke_step=up process_us={} dabs={} dirty_tiles={}",
                        step_start.elapsed().as_micros(),
                        update.dabs,
                        update.dirty_tiles.len()
                    ));
                }
                self.apply_stroke_update(&update, input_at);
                self.update_history_buttons();
                self.update_document_chrome();
                if self.state.borrow().is_dirty() {
                    self.schedule_draft();
                }
                let state = self.state.borrow();
                let layer_name = state
                    .active_layer()
                    .and_then(|id| state.document().layer(id))
                    .map(|layer| layer.name().to_owned())
                    .unwrap_or_else(|| "layer".to_owned());
                let dabs = update.dabs;
                drop(state);
                if dabs > 0 {
                    self.set_status(format!(
                        "{} stroke on {layer_name} · {dabs} dabs · {} dirty tiles.",
                        self.state.borrow().tool().label(),
                        update.dirty_tiles.len()
                    ));
                }
            }
            Err(error) => {
                self.set_status(format!("Stroke failed: {error}"));
                self.update_history_buttons();
            }
        }
    }

    fn cancel_active_stroke(self: &Rc<Self>) {
        let result = self.state.borrow_mut().pointer_cancel();
        if let Ok(update) = result {
            self.invalidate_and_queue(&update.dirty_tiles);
        }
        self.mouse_stroke.set(false);
        self.stylus_stroke.set(false);
        self.update_history_buttons();
        self.set_status("Stroke cancelled.");
    }

    fn widget_to_doc(&self, x: f64, y: f64) -> (f32, f32) {
        let view = self.current_view();
        let (doc_x, doc_y) = view.screen_to_doc(x, y);
        (doc_x as f32, doc_y as f32)
    }

    fn handle_touch_begin(self: &Rc<Self>, x: f64, y: f64, pressure: f32, input_at: Instant) {
        let tool = self.state.borrow().tool();
        match tool {
            Tool::Brush | Tool::Eraser => {
                let started = self.begin_stroke(x, y, pressure, input_at);
                self.mouse_stroke.set(started);
            }
            Tool::Fill => self.fill_at_widget(x, y, input_at),
            Tool::Eyedropper => {
                self.eyedropper_active.set(true);
                self.pick_color_at_widget(x, y);
            }
            Tool::SelectRect | Tool::SelectFreehand => {
                let (dx, dy) = self.widget_to_doc(x, y);
                let freehand = tool == Tool::SelectFreehand;
                *self.selection_drag.borrow_mut() = Some(SelectionDrag {
                    freehand,
                    start: (f64::from(dx), f64::from(dy)),
                    current: (f64::from(dx), f64::from(dy)),
                    points: vec![(dx, dy)],
                });
                self.canvas.queue_draw();
            }
            Tool::Gradient => {
                let (dx, dy) = self.widget_to_doc(x, y);
                self.gradient_drag.set(Some(GradientDrag {
                    start: (dx, dy),
                    end: (dx, dy),
                }));
                self.canvas.queue_draw();
            }
            Tool::Transform => {
                if !self.state.borrow().is_transforming() {
                    if let Err(error) = self.state.borrow_mut().begin_transform() {
                        self.set_status(format!("Transform could not start: {error}"));
                        return;
                    }
                    self.reset_transform_controls();
                }
                let Some((tx, ty, _scale, _angle)) = self.state.borrow().transform_params() else {
                    return;
                };
                let (dx, dy) = self.widget_to_doc(x, y);
                self.transform_drag.set(Some(TransformDrag {
                    start_doc: (dx, dy),
                    start_dx: tx,
                    start_dy: ty,
                }));
                self.transform_apply_button.set_sensitive(true);
                self.transform_cancel_button.set_sensitive(true);
                self.set_status(
                    "Transform preview — drag to move, set Scale/Rotate, then Apply or Cancel.",
                );
            }
            Tool::Pan => {}
        }
    }

    fn handle_touch_move(self: &Rc<Self>, x: f64, y: f64, pressure: f32, input_at: Instant) {
        if self.mouse_stroke.get() {
            self.continue_stroke(x, y, pressure, input_at);
            return;
        }
        if self.eyedropper_active.get() {
            self.pick_color_at_widget(x, y);
            return;
        }
        let (doc_x, doc_y) = self.widget_to_doc(x, y);
        let mut selection_changed = false;
        if let Some(drag) = self.selection_drag.borrow_mut().as_mut() {
            drag.current = (f64::from(doc_x), f64::from(doc_y));
            if drag.freehand {
                let should_push = drag.points.last().is_none_or(|&(lx, ly)| {
                    ((lx - doc_x).powi(2) + (ly - doc_y).powi(2)).sqrt() >= 1.0
                });
                if should_push {
                    drag.points.push((doc_x, doc_y));
                }
            }
            selection_changed = true;
        }
        if selection_changed {
            self.canvas.queue_draw();
        }
        if let Some(mut drag) = self.gradient_drag.get() {
            drag.end = (doc_x, doc_y);
            self.gradient_drag.set(Some(drag));
            self.canvas.queue_draw();
        }
        if let Some(drag) = self.transform_drag.get() {
            let ndx = drag.start_dx + (doc_x - drag.start_doc.0);
            let ndy = drag.start_dy + (doc_y - drag.start_doc.1);
            self.update_transform_with(ndx, ndy);
        }
    }

    fn handle_touch_end(self: &Rc<Self>, x: f64, y: f64, pressure: f32, input_at: Instant) {
        if self.mouse_stroke.replace(false) {
            self.finish_stroke(x, y, pressure, input_at);
            return;
        }
        if self.eyedropper_active.replace(false) {
            self.pick_color_at_widget(x, y);
            return;
        }
        if let Some(mut drag) = self.selection_drag.borrow_mut().take() {
            let (doc_x, doc_y) = self.widget_to_doc(x, y);
            drag.current = (f64::from(doc_x), f64::from(doc_y));
            let applied = if drag.freehand {
                drag.points.push((doc_x, doc_y));
                self.state.borrow_mut().set_selection_polygon(&drag.points)
            } else {
                self.state.borrow_mut().set_selection_rect(
                    drag.start.0 as f32,
                    drag.start.1 as f32,
                    doc_x,
                    doc_y,
                )
            };
            self.canvas.queue_draw();
            self.update_selection_label();
            self.set_status(if applied {
                "Selection set — painting and fills stay inside it."
            } else {
                "Selection cleared."
            });
            return;
        }
        if let Some(mut drag) = self.gradient_drag.take() {
            let (doc_x, doc_y) = self.widget_to_doc(x, y);
            drag.end = (doc_x, doc_y);
            self.canvas.queue_draw();
            self.gradient_at_widget(drag.start, drag.end, input_at);
            return;
        }
        if self.transform_drag.take().is_some() {
            self.canvas.queue_draw();
            self.set_status("Transform preview — adjust or click Apply/Cancel.");
        }
    }

    fn finish_pixel_edit(self: &Rc<Self>, update: &StrokeUpdate, input_at: Instant, message: &str) {
        self.apply_stroke_update(update, input_at);
        self.update_history_buttons();
        self.update_document_chrome();
        if self.state.borrow().is_dirty() {
            self.schedule_draft();
        }
        self.set_status(message);
    }

    fn fill_at_widget(self: &Rc<Self>, x: f64, y: f64, input_at: Instant) {
        let (doc_x, doc_y) = self.widget_to_doc(x, y);
        let result = self.state.borrow_mut().fill_at(doc_x, doc_y);
        match result {
            Ok(update) => {
                if update.dirty_tiles.is_empty() {
                    self.set_status("Fill made no change (click inside a region or selection).");
                } else {
                    let tiles = update.dirty_tiles.len();
                    self.finish_pixel_edit(
                        &update,
                        input_at,
                        &format!("Filled region · {tiles} dirty tiles."),
                    );
                }
            }
            Err(error) => self.set_status(format!("Fill failed: {error}")),
        }
    }

    fn pick_color_at_widget(self: &Rc<Self>, x: f64, y: f64) {
        let (doc_x, doc_y) = self.widget_to_doc(x, y);
        let picked = self.state.borrow_mut().pick_color_at(doc_x, doc_y);
        match picked {
            Ok(Some(pixel)) => {
                self.sync_color_controls();
                self.set_status(format!(
                    "Picked color #{:02x}{:02x}{:02x} (alpha {}).",
                    pixel.r, pixel.g, pixel.b, pixel.a
                ));
            }
            Ok(None) => self.set_status("No visible opaque color at that point."),
            Err(error) => self.set_status(format!("Eyedropper failed: {error}")),
        }
    }

    fn sync_color_controls(&self) {
        let color = drawing_color(self.state.borrow().color());
        let previous = self.syncing_controls.replace(true);
        self.color_picker.set_color(color);
        self.color_button.set_color(color);
        self.color_palette.set_color(color);
        self.syncing_controls.set(previous);
    }

    fn gradient_at_widget(self: &Rc<Self>, start: (f32, f32), end: (f32, f32), input_at: Instant) {
        let result = self
            .state
            .borrow_mut()
            .apply_gradient(start.0, start.1, end.0, end.1);
        match result {
            Ok(update) => {
                if update.dirty_tiles.is_empty() {
                    self.set_status("Gradient made no change.");
                } else {
                    let tiles = update.dirty_tiles.len();
                    self.finish_pixel_edit(
                        &update,
                        input_at,
                        &format!("Applied gradient · {tiles} dirty tiles."),
                    );
                }
            }
            Err(error) => self.set_status(format!("Gradient failed: {error}")),
        }
    }

    fn update_transform_with(self: &Rc<Self>, dx: f32, dy: f32) {
        let Some((_tx, _ty, scale, angle)) = self.state.borrow().transform_params() else {
            return;
        };
        if let Err(error) = self
            .state
            .borrow_mut()
            .update_transform(dx, dy, scale, angle)
        {
            self.set_status(format!("Transform failed: {error}"));
            return;
        }
        self.renderer.borrow_mut().invalidate_all();
        self.canvas.queue_draw();
    }

    fn reset_transform_controls(&self) {
        let previous = self.syncing_controls.replace(true);
        self.transform_scale.set_value(100.0);
        self.transform_scale_value.set_label("100%");
        self.transform_angle.set_value(0.0);
        self.transform_angle_value.set_label("0°");
        self.syncing_controls.set(previous);
    }

    fn apply_transform_pressed(self: &Rc<Self>) {
        let result = self.state.borrow_mut().apply_transform();
        match result {
            Ok(changed) => {
                self.transform_drag.set(None);
                self.reset_transform_controls();
                self.transform_apply_button.set_sensitive(false);
                self.transform_cancel_button.set_sensitive(false);
                self.renderer.borrow_mut().invalidate_all();
                self.canvas.queue_draw();
                self.update_history_buttons();
                self.update_document_chrome();
                if changed {
                    self.schedule_draft();
                    self.set_status("Transform applied as one undo step.");
                } else {
                    self.set_status("Transform cancelled (no change).");
                }
            }
            Err(error) => self.set_status(format!("Transform failed: {error}")),
        }
    }

    fn cancel_transform_pressed(self: &Rc<Self>) {
        let result = self.state.borrow_mut().cancel_transform();
        self.transform_drag.set(None);
        self.reset_transform_controls();
        self.transform_apply_button.set_sensitive(false);
        self.transform_cancel_button.set_sensitive(false);
        self.renderer.borrow_mut().invalidate_all();
        self.canvas.queue_draw();
        match result {
            Ok(true) => self.set_status("Transform cancelled."),
            Ok(false) => {}
            Err(error) => self.set_status(format!("Transform cancel failed: {error}")),
        }
    }

    fn apply_stroke_update(self: &Rc<Self>, update: &StrokeUpdate, input_at: Instant) {
        if update.dirty_tiles.is_empty() {
            return;
        }
        self.invalidate_and_queue(&update.dirty_tiles);
        if trace_enabled() {
            self.pending_input_at.set(Some(input_at));
        }
    }

    fn invalidate_and_queue(&self, dirty_tiles: &[TileCoord]) {
        if dirty_tiles.is_empty() {
            return;
        }
        self.renderer.borrow_mut().invalidate_tiles(dirty_tiles);
        // GTK4 rebuilds the widget's render node per frame; the draw function
        // reuses every cached tile surface and only recomposites the tiles
        // marked dirty here.
        self.canvas.queue_draw();
    }

    // ------------------------------------------------------------ drawing

    fn hook_frame_clock(self: &Rc<Self>, area: &DrawingArea) {
        if self.frame_clock_hooked.get() {
            return;
        }
        let Some(clock) = area.frame_clock() else {
            return;
        };
        self.frame_clock_hooked.set(true);
        let weak = Rc::downgrade(self);
        clock.connect_after_paint(move |_| {
            if let Some(window) = weak.upgrade() {
                window.after_paint();
            }
        });
    }

    fn after_paint(self: &Rc<Self>) {
        if !self.first_frame_logged.replace(true) {
            trace_line(&format!(
                "first_frame_ms={:.2}",
                self.app_start.elapsed().as_secs_f64() * 1000.0
            ));
        }
        if let Some(input_at) = self.pending_input_at.take() {
            trace_line(&format!(
                "input_to_paint_ms={:.2}",
                input_at.elapsed().as_secs_f64() * 1000.0
            ));
        }
        let zoom = self.current_view().scale * 100.0;
        let text = if self.fit_mode.get() {
            format!("Fit {zoom:.0}%")
        } else {
            format!("{zoom:.0}%")
        };
        if self.zoom_label.text() != text {
            self.zoom_label.set_label(&text);
        }
    }

    fn draw_canvas(
        self: &Rc<Self>,
        area: &DrawingArea,
        cr: &cairo::Context,
        width: i32,
        height: i32,
    ) {
        if !self.frame_clock_hooked.get() {
            self.hook_frame_clock(area);
        }
        let widget_w = f64::from(width.max(1));
        let widget_h = f64::from(height.max(1));
        let clip = cr.clip_extents().unwrap_or((0.0, 0.0, widget_w, widget_h));
        let state = self.state.borrow();
        let document = state.document();
        let effects = self
            .effects_preview
            .borrow()
            .unwrap_or_else(|| state.image_effects());
        let view = self.current_view();
        let (canvas_x, canvas_y, canvas_w, canvas_h) = view.doc_rect_to_screen(
            0.0,
            0.0,
            f64::from(document.width()),
            f64::from(document.height()),
        );

        // Soft drop shadow behind the canvas.
        cr.save().ok();
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.22);
        cr.rectangle(canvas_x + 3.0, canvas_y + 5.0, canvas_w, canvas_h);
        let _ = cr.fill();
        cr.restore().ok();

        paint_checkerboard(cr, clip, (canvas_x, canvas_y, canvas_w, canvas_h));

        // Only tiles intersecting the current damage clip are prepared/drawn.
        let ix0 = clip.0.max(canvas_x);
        let iy0 = clip.1.max(canvas_y);
        let ix1 = (clip.0 + clip.2).min(canvas_x + canvas_w);
        let iy1 = (clip.1 + clip.3).min(canvas_y + canvas_h);
        if ix1 > ix0 && iy1 > iy0 {
            let doc_left = (((ix0 - canvas_x) / view.scale).floor() as i64).max(0) as u32;
            let doc_top = (((iy0 - canvas_y) / view.scale).floor() as i64).max(0) as u32;
            let doc_right = ((((ix1 - canvas_x) / view.scale).ceil() as i64).max(0) as u32)
                .min(document.width());
            let doc_bottom = ((((iy1 - canvas_y) / view.scale).ceil() as i64).max(0) as u32)
                .min(document.height());
            if doc_right > doc_left && doc_bottom > doc_top {
                let tx0 = doc_left / TILE_SIZE;
                let tx1 = (doc_right - 1) / TILE_SIZE;
                let ty0 = doc_top / TILE_SIZE;
                let ty1 = (doc_bottom - 1) / TILE_SIZE;
                cr.save().ok();
                cr.rectangle(ix0, iy0, ix1 - ix0, iy1 - iy0);
                cr.clip();
                cr.translate(canvas_x, canvas_y);
                cr.scale(view.scale, view.scale);
                let mut renderer = self.renderer.borrow_mut();
                for ty in ty0..=ty1 {
                    for tx in tx0..=tx1 {
                        let coord = TileCoord::new(tx as u16, ty as u16);
                        renderer.prepare_tile(document, coord, effects);
                        if let Some(surface) = renderer.surface(&coord) {
                            let pattern = cairo::SurfacePattern::create(surface);
                            pattern.set_extend(cairo::Extend::Pad);
                            pattern.set_filter(cairo::Filter::Bilinear);
                            cr.save().ok();
                            cr.translate(f64::from(tx * TILE_SIZE), f64::from(ty * TILE_SIZE));
                            let _ = cr.set_source(&pattern);
                            // Overlap the pattern quad slightly so fractional
                            // scaling never exposes a transparent tile seam.
                            cr.rectangle(
                                0.0,
                                0.0,
                                f64::from(TILE_SIZE) + 4.0,
                                f64::from(TILE_SIZE) + 4.0,
                            );
                            let _ = cr.fill();
                            cr.restore().ok();
                        }
                    }
                }
                cr.restore().ok();
            }
        }

        // Canvas hairline border.
        cr.save().ok();
        cr.set_line_width(1.0);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.35);
        cr.rectangle(
            canvas_x + 0.5,
            canvas_y + 0.5,
            (canvas_w - 1.0).max(0.0),
            (canvas_h - 1.0).max(0.0),
        );
        let _ = cr.stroke();
        cr.restore().ok();

        // Selection outline (committed or provisional).
        let to_screen = |x: f64, y: f64| doc_to_widget(canvas_x, canvas_y, view.scale, (x, y));
        if let Some(shape) = state.selection_shape() {
            let points: Vec<(f64, f64)> = match shape {
                SelectionShape::Rect { x0, y0, x1, y1 } => vec![
                    to_screen(f64::from(*x0), f64::from(*y0)),
                    to_screen(f64::from(*x1), f64::from(*y0)),
                    to_screen(f64::from(*x1), f64::from(*y1)),
                    to_screen(f64::from(*x0), f64::from(*y1)),
                ],
                SelectionShape::Polygon(points) => points
                    .iter()
                    .map(|&(x, y)| to_screen(f64::from(x), f64::from(y)))
                    .collect(),
            };
            paint_dashed_path(cr, &points, true);
        }
        if let Some(drag) = self.selection_drag.borrow().as_ref() {
            if drag.freehand {
                let mut points: Vec<(f64, f64)> = drag
                    .points
                    .iter()
                    .map(|&(x, y)| to_screen(f64::from(x), f64::from(y)))
                    .collect();
                points.push(to_screen(drag.current.0, drag.current.1));
                paint_dashed_path(cr, &points, false);
            } else {
                let p0 = to_screen(drag.start.0, drag.start.1);
                let p1 = to_screen(drag.current.0, drag.current.1);
                let points = [(p0.0, p0.1), (p1.0, p0.1), (p1.0, p1.1), (p0.0, p1.1)];
                paint_dashed_path(cr, &points, true);
            }
        }
        // Gradient drag guide.
        if let Some(drag) = self.gradient_drag.get() {
            let p0 = to_screen(f64::from(drag.start.0), f64::from(drag.start.1));
            let p1 = to_screen(f64::from(drag.end.0), f64::from(drag.end.1));
            let color = state.color();
            cr.save().ok();
            cr.set_line_width(2.0);
            cr.set_source_rgba(
                f64::from(color.r) / 255.0,
                f64::from(color.g) / 255.0,
                f64::from(color.b) / 255.0,
                0.95,
            );
            cr.move_to(p0.0, p0.1);
            cr.line_to(p1.0, p1.1);
            let _ = cr.stroke();
            for (cx, cy) in [p0, p1] {
                cr.arc(cx, cy, 4.0, 0.0, std::f64::consts::TAU);
                let _ = cr.fill();
            }
            cr.restore().ok();
        }
        // Transform preview outline around the active layer's canvas bounds.
        if let Some((dx, dy, scale, angle)) = state.transform_params() {
            let doc_w = f64::from(document.width());
            let doc_h = f64::from(document.height());
            let cx = doc_w / 2.0;
            let cy = doc_h / 2.0;
            let rad = f64::from(angle).to_radians();
            let (sin_a, cos_a) = rad.sin_cos();
            let corners = [(0.0, 0.0), (doc_w, 0.0), (doc_w, doc_h), (0.0, doc_h)];
            let points: Vec<(f64, f64)> = corners
                .iter()
                .map(|&(x, y)| {
                    let ox = (x - cx) * f64::from(scale);
                    let oy = (y - cy) * f64::from(scale);
                    let rx = ox * cos_a - oy * sin_a + cx + f64::from(dx);
                    let ry = ox * sin_a + oy * cos_a + cy + f64::from(dy);
                    to_screen(rx, ry)
                })
                .collect();
            paint_dashed_path(cr, &points, true);
        }

        if !self.first_draw_logged.replace(true) {
            trace_line(&format!(
                "first_draw_ms={:.2}",
                self.app_start.elapsed().as_secs_f64() * 1000.0
            ));
        }
    }

    // ------------------------------------------------------------ drafts

    fn schedule_draft(self: &Rc<Self>) {
        if !self.state.borrow().is_dirty() {
            return;
        }
        if let Some(id) = self.draft_timer.borrow_mut().take() {
            id.remove();
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(DRAFT_DELAY_MS), move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let _ = window.draft_timer.borrow_mut().take();
            window.flush_draft();
        });
        *self.draft_timer.borrow_mut() = Some(id);
    }

    fn cancel_draft_timer(&self) {
        if let Some(id) = self.draft_timer.borrow_mut().take() {
            id.remove();
        }
    }

    fn flush_draft(&self) {
        let result = {
            let state = self.state.borrow();
            if state.is_dirty() && !state.is_stroking() && !state.is_transforming() {
                state.write_draft().map(|_| ())
            } else {
                Ok(())
            }
        };
        if let Err(error) = result {
            self.set_status(format!("Draft recovery write failed: {error}"));
        }
    }

    // ------------------------------------------------------------ file actions

    fn request_action(self: &Rc<Self>, action: PendingAction) {
        if self.state.borrow().is_stroking() {
            self.set_status("Finish or cancel the stroke first.");
            return;
        }
        if self.state.borrow().is_transforming() {
            self.set_status("Finish or cancel the transform first.");
            return;
        }
        if let Err(error) = self.ensure_effects_committed() {
            show_error_dialog(
                self.window.window(),
                "Could Not Apply Effects",
                &error.to_string(),
            );
            return;
        }
        let dirty = self.state.borrow().is_dirty();
        if !dirty {
            self.execute_action(action);
            return;
        }
        let name = self.state.borrow().display_name();
        let weak = Rc::downgrade(self);
        ask_dirty_choice(self.window.window(), &name, move |choice| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            match choice {
                DirtyChoice::Cancel => {
                    window.set_status("Action cancelled; document remains unsaved.");
                }
                DirtyChoice::Discard => {
                    let result = window.state.borrow().clear_draft();
                    match result {
                        Ok(_) => window.execute_action(action),
                        Err(error) => {
                            show_error_dialog(
                                window.window.window(),
                                "Draft Cleanup Failed",
                                &error.to_string(),
                            );
                        }
                    }
                }
                DirtyChoice::Save => {
                    let weak_after = Rc::downgrade(&window);
                    window.save_current(Some(Box::new(move || {
                        if let Some(window) = weak_after.upgrade() {
                            window.execute_action(action);
                        }
                    })));
                }
            }
        });
    }

    fn execute_action(self: &Rc<Self>, action: PendingAction) {
        match action {
            PendingAction::New => self.new_document(),
            PendingAction::Open(path) => self.open_path_now(&path),
            PendingAction::Close => {
                self.closing.set(true);
                self.window.window().close();
            }
        }
    }

    fn new_document(self: &Rc<Self>) {
        self.cancel_draft_timer();
        let store = self.state.borrow().draft_store().clone();
        match PaintState::with_draft_store(store) {
            Ok(state) => {
                self.replace_state(state);
                self.set_status("New 1024×640 canvas ready.");
            }
            Err(error) => {
                show_error_dialog(
                    self.window.window(),
                    "Could Not Create Document",
                    &error.to_string(),
                );
            }
        }
    }

    fn replace_state(self: &Rc<Self>, state: PaintState) {
        self.cancel_draft_timer();
        self.mouse_stroke.set(false);
        self.stylus_stroke.set(false);
        self.pan_drag.set(None);
        *self.selection_drag.borrow_mut() = None;
        self.gradient_drag.set(None);
        self.transform_drag.set(None);
        self.eyedropper_active.set(false);
        *self.effects_preview.borrow_mut() = None;
        self.reset_transform_controls();
        self.transform_apply_button.set_sensitive(false);
        self.transform_cancel_button.set_sensitive(false);
        *self.state.borrow_mut() = state;
        self.fit_mode.set(true);
        self.renderer.borrow_mut().invalidate_all();
        let parent = {
            let state = self.state.borrow();
            state
                .project_path()
                .or(state.source_image_path())
                .and_then(|path| path.parent())
                .map(Path::to_path_buf)
        };
        if let Some(parent) = parent {
            *self.last_dir.borrow_mut() = parent;
        }
        self.sync_controls_from_state();
        self.rebuild_layer_list();
        self.update_history_buttons();
        self.update_document_chrome();
        // Recompute the fitted view for the new document on the next frame.
        let view = self.current_view();
        self.view.set(view);
        self.canvas.queue_draw();
    }

    fn open_path_now(self: &Rc<Self>, path: &Path) {
        let store = self.state.borrow().draft_store().clone();
        match PaintState::load_path(path, store) {
            Ok(state) => {
                let opened_png = state.source_image_path().is_some();
                let name = state.display_name();
                self.replace_state(state);
                if opened_png {
                    self.set_status(format!(
                        "Opened PNG {name} (source preserved) — Save asks for a project destination."
                    ));
                } else {
                    self.set_status(format!("Opened project {name}."));
                }
            }
            Err(error) => {
                show_error_dialog(
                    self.window.window(),
                    "Could Not Open File",
                    &error.to_string(),
                );
                self.set_status(format!("Open failed: {error}"));
            }
        }
    }

    pub fn open_external_path(self: &Rc<Self>, path: &Path) {
        self.request_action(PendingAction::Open(path.to_path_buf()));
    }

    fn open_picker(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() {
            self.set_status("Finish or cancel the stroke first.");
            return;
        }
        if self.state.borrow().is_transforming() {
            self.set_status("Finish or cancel the transform first.");
            return;
        }
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::OpenFiles);
        picker.set_title("Open Project or Image");
        let folder = self
            .state
            .borrow()
            .project_path()
            .or(self.state.borrow().source_image_path())
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.last_dir.borrow().clone());
        picker.set_initial_folder(&folder);
        picker.set_filters(&[TupaiFileFilter {
            label: "Paint projects and PNG images (.delimapaint, .png)".to_owned(),
            patterns: vec![
                format!("*.{PROJECT_EXTENSION}"),
                format!("*.{PNG_EXTENSION}"),
            ],
        }]);
        picker.set_select_multiple(false);
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if let Some(path) = paths.into_iter().next() {
                window.request_action(PendingAction::Open(path));
            }
        });
        present_picker_deferred(picker);
    }

    fn save_current(self: &Rc<Self>, after: Option<Box<dyn FnOnce()>>) {
        if self.state.borrow().is_stroking() {
            self.set_status("Finish or cancel the stroke first.");
            return;
        }
        if self.state.borrow().is_transforming() {
            self.set_status("Finish or cancel the transform before saving.");
            return;
        }
        if let Err(error) = self.ensure_effects_committed() {
            show_error_dialog(
                self.window.window(),
                "Could Not Apply Effects",
                &error.to_string(),
            );
            return;
        }
        let project_path = self.state.borrow().project_path().map(Path::to_path_buf);
        match project_path {
            Some(path) => self.perform_save(&path, after),
            None => self.save_as(after),
        }
    }

    fn save_as(self: &Rc<Self>, after: Option<Box<dyn FnOnce()>>) {
        if self.state.borrow().is_stroking() {
            self.set_status("Finish or cancel the stroke first.");
            return;
        }
        if self.state.borrow().is_transforming() {
            self.set_status("Finish or cancel the transform before saving.");
            return;
        }
        if let Err(error) = self.ensure_effects_committed() {
            show_error_dialog(
                self.window.window(),
                "Could Not Apply Effects",
                &error.to_string(),
            );
            return;
        }
        let initial_name = format!(
            "{}.{}",
            document_stem(&self.state.borrow()),
            PROJECT_EXTENSION
        );
        let folder = self
            .state
            .borrow()
            .project_path()
            .or(self.state.borrow().source_image_path())
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.last_dir.borrow().clone());
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::SaveFile);
        picker.set_title("Save Project As");
        picker.set_initial_folder(&folder);
        picker.set_initial_name(&initial_name);
        picker.set_filters(&[TupaiFileFilter {
            label: "DELIMA Paint project (.delimapaint)".to_owned(),
            patterns: vec![format!("*.{PROJECT_EXTENSION}")],
        }]);
        picker.set_select_multiple(false);
        let weak = Rc::downgrade(self);
        let after = Rc::new(RefCell::new(after));
        picker.connect_accept(move |paths| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let Some(raw_path) = paths.into_iter().next() else {
                return;
            };
            let after = after.borrow_mut().take();
            window.accept_save_as_path(raw_path, after);
        });
        picker.connect_cancel({
            let weak = Rc::downgrade(self);
            move || {
                if let Some(window) = weak.upgrade() {
                    window.set_status("Save cancelled.");
                }
            }
        });
        present_picker_deferred(picker);
    }

    fn accept_save_as_path(self: &Rc<Self>, raw_path: PathBuf, after: Option<Box<dyn FnOnce()>>) {
        let target = match resolve_project_path(&raw_path) {
            Ok(path) => path,
            Err(error) => {
                show_error_dialog(
                    self.window.window(),
                    "Invalid Project Filename",
                    &error.to_string(),
                );
                return;
            }
        };
        let current = self.state.borrow().project_path().map(Path::to_path_buf);
        let same_file = current.as_deref() == Some(target.as_path());
        let exists = target.exists() && !same_file;
        if exists {
            let filename = target
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("file")
                .to_string();
            let weak = Rc::downgrade(self);
            let after = Rc::new(RefCell::new(after));
            confirm_overwrite(self.window.window(), &filename, move |replace| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if !replace {
                    window.set_status("Save cancelled.");
                    return;
                }
                let after = after.borrow_mut().take();
                window.perform_save(&target, after);
            });
        } else {
            self.perform_save(&target, after);
        }
    }

    fn perform_save(self: &Rc<Self>, path: &Path, after: Option<Box<dyn FnOnce()>>) {
        let result = self.state.borrow_mut().save_project_to(path);
        match result {
            Ok(saved) => {
                self.cancel_draft_timer();
                if let Some(parent) = saved.parent() {
                    *self.last_dir.borrow_mut() = parent.to_path_buf();
                }
                self.update_document_chrome();
                self.update_history_buttons();
                let name = saved
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("project")
                    .to_owned();
                self.set_status(format!("Saved project {name}."));
                if let Some(after) = after {
                    after();
                }
            }
            Err(error) => {
                show_error_dialog(
                    self.window.window(),
                    "Could Not Save Project",
                    &error.to_string(),
                );
                self.set_status(format!("Save failed: {error}"));
                // Keep dirty state and recovery draft available.
            }
        }
    }

    fn export_png_dialog(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() {
            self.set_status("Finish or cancel the stroke first.");
            return;
        }
        if self.state.borrow().is_transforming() {
            self.set_status("Finish or cancel the transform before exporting.");
            return;
        }
        if let Err(error) = self.ensure_effects_committed() {
            show_error_dialog(
                self.window.window(),
                "Could Not Apply Effects",
                &error.to_string(),
            );
            return;
        }
        let (width, height) = {
            let state = self.state.borrow();
            (state.document().width(), state.document().height())
        };
        let weak = Rc::downgrade(self);
        ask_export_options(self.window.window(), width, height, move |options| {
            if let Some(window) = weak.upgrade() {
                window.export_png_picker(options);
            }
        });
    }

    fn export_png_picker(self: &Rc<Self>, options: ExportOptions) {
        let initial_name = format!(
            "{}.{}",
            document_stem(&self.state.borrow()),
            delima_paint::PNG_EXTENSION
        );
        let folder = self
            .state
            .borrow()
            .project_path()
            .or(self.state.borrow().source_image_path())
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.last_dir.borrow().clone());
        let picker =
            TupaiFilePicker::new(Some(self.window.window()), TupaiFilePickerMode::SaveFile);
        picker.set_title(&format!(
            "Export PNG {}×{} {}",
            options.width,
            options.height,
            if options.transparent {
                "transparent"
            } else {
                "opaque"
            }
        ));
        picker.set_initial_folder(&folder);
        picker.set_initial_name(&initial_name);
        picker.set_filters(&[TupaiFileFilter {
            label: format!(
                "PNG image {}×{} ({})",
                options.width,
                options.height,
                if options.transparent {
                    "transparent"
                } else {
                    "white background"
                }
            ),
            patterns: vec!["*.png".to_owned()],
        }]);
        picker.set_select_multiple(false);
        let weak = Rc::downgrade(self);
        picker.connect_accept(move |paths| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let Some(raw_path) = paths.into_iter().next() else {
                return;
            };
            window.export_png_to_path(raw_path, options);
        });
        picker.connect_cancel({
            let weak = Rc::downgrade(self);
            move || {
                if let Some(window) = weak.upgrade() {
                    window.set_status("Export cancelled.");
                }
            }
        });
        present_picker_deferred(picker);
    }

    fn export_png_to_path(self: &Rc<Self>, raw_path: PathBuf, options: ExportOptions) {
        let target = match resolve_png_path(&raw_path) {
            Ok(path) => path,
            Err(error) => {
                show_error_dialog(
                    self.window.window(),
                    "Invalid PNG Filename",
                    &error.to_string(),
                );
                return;
            }
        };
        if self
            .state
            .borrow()
            .source_image_path()
            .is_some_and(|source| source == target.as_path())
        {
            show_error_dialog(
                self.window.window(),
                "Source Image Protected",
                "Refusing to overwrite the opened source image; choose another PNG name.",
            );
            return;
        }
        if target.exists() {
            let filename = target
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("file")
                .to_string();
            let weak = Rc::downgrade(self);
            confirm_overwrite(self.window.window(), &filename, move |replace| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if !replace {
                    window.set_status("Export cancelled.");
                    return;
                }
                window.export_png_now(&target, options);
            });
        } else {
            self.export_png_now(&target, options);
        }
    }

    fn export_png_now(self: &Rc<Self>, target: &Path, options: ExportOptions) {
        let result = self
            .state
            .borrow()
            .export_png_to_with_options(target, options);
        match result {
            Ok(path) => {
                if let Some(parent) = path.parent() {
                    *self.last_dir.borrow_mut() = parent.to_path_buf();
                }
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("image.png")
                    .to_owned();
                self.set_status(format!(
                    "Exported PNG {name} · {}×{} · {}.",
                    options.width,
                    options.height,
                    if options.transparent {
                        "transparent"
                    } else {
                        "opaque white"
                    }
                ));
            }
            Err(error) => {
                show_error_dialog(
                    self.window.window(),
                    "Could Not Export PNG",
                    &error.to_string(),
                );
                self.set_status(format!("Export failed: {error}"));
            }
        }
    }

    fn crop_dialog(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() {
            self.set_status("Finish or cancel the stroke first.");
            return;
        }
        if self.state.borrow().is_transforming() {
            self.set_status("Finish or cancel the transform first.");
            return;
        }
        if let Err(error) = self.ensure_effects_committed() {
            show_error_dialog(
                self.window.window(),
                "Could Not Apply Effects",
                &error.to_string(),
            );
            return;
        }
        let (doc_w, doc_h, initial) = {
            let state = self.state.borrow();
            let (w, h) = (state.document().width(), state.document().height());
            let initial = state
                .selection_shape()
                .map(|shape| {
                    let (x0, y0, x1, y1) = shape.bounds();
                    let x0 = x0.floor().clamp(0.0, w as f32) as u32;
                    let y0 = y0.floor().clamp(0.0, h as f32) as u32;
                    let x1 = x1.ceil().clamp(0.0, w as f32) as u32;
                    let y1 = y1.ceil().clamp(0.0, h as f32) as u32;
                    if x1 > x0 && y1 > y0 {
                        (x0, y0, x1 - x0, y1 - y0)
                    } else {
                        (0, 0, w, h)
                    }
                })
                .unwrap_or((0, 0, w, h));
            (w, h, initial)
        };
        let weak = Rc::downgrade(self);
        ask_crop_options(
            self.window.window(),
            doc_w,
            doc_h,
            initial,
            move |x, y, w, h| {
                if let Some(window) = weak.upgrade() {
                    window.apply_crop_result(x, y, w, h);
                }
            },
        );
    }

    fn apply_crop_result(self: &Rc<Self>, x: u32, y: u32, width: u32, height: u32) {
        let result = self.state.borrow_mut().crop_document(x, y, width, height);
        match result {
            Ok(()) => {
                self.fit_mode.set(true);
                self.renderer.borrow_mut().invalidate_all();
                let view = self.current_view();
                self.view.set(view);
                self.canvas.queue_draw();
                self.rebuild_layer_list();
                self.sync_controls_from_state();
                self.update_history_buttons();
                self.update_document_chrome();
                self.schedule_draft();
                self.set_status(format!("Cropped canvas to {width}×{height}."));
            }
            Err(error) => {
                show_error_dialog(self.window.window(), "Could Not Crop", &error.to_string());
            }
        }
    }

    fn resize_dialog(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() {
            self.set_status("Finish or cancel the stroke first.");
            return;
        }
        if self.state.borrow().is_transforming() {
            self.set_status("Finish or cancel the transform first.");
            return;
        }
        if let Err(error) = self.ensure_effects_committed() {
            show_error_dialog(
                self.window.window(),
                "Could Not Apply Effects",
                &error.to_string(),
            );
            return;
        }
        let (width, height) = {
            let state = self.state.borrow();
            (state.document().width(), state.document().height())
        };
        let weak = Rc::downgrade(self);
        ask_resize_options(self.window.window(), width, height, move |w, h| {
            if let Some(window) = weak.upgrade() {
                window.apply_resize_result(w, h);
            }
        });
    }

    fn apply_resize_result(self: &Rc<Self>, width: u32, height: u32) {
        let result = self.state.borrow_mut().resize_document(width, height);
        match result {
            Ok(()) => {
                self.fit_mode.set(true);
                self.renderer.borrow_mut().invalidate_all();
                let view = self.current_view();
                self.view.set(view);
                self.canvas.queue_draw();
                self.rebuild_layer_list();
                self.sync_controls_from_state();
                self.update_history_buttons();
                self.update_document_chrome();
                self.schedule_draft();
                self.set_status(format!("Resized image to {width}×{height}."));
            }
            Err(error) => {
                show_error_dialog(self.window.window(), "Could Not Resize", &error.to_string());
            }
        }
    }

    // ------------------------------------------------------------ recovery

    pub fn show_recovery_prompt(self: &Rc<Self>) {
        let (store, infos) = {
            let state = self.state.borrow();
            let store = state.draft_store().clone();
            let infos = match store.list() {
                Ok(infos) => infos,
                Err(error) => {
                    drop(state);
                    self.set_status(format!("Draft scan failed: {error}"));
                    return;
                }
            };
            (store, infos)
        };
        let Some(info) = infos.into_iter().max_by_key(|info| info.saved_at_ms) else {
            return;
        };
        let key = info.key.clone();
        let origin = info
            .source_path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| "unsaved canvas".to_owned());
        let dialog = TupaiDialog::new(Some(self.window.window()), "Recover Draft?", 500, 220);
        dialog.window().set_modal(true);
        dialog.set_min_size(440, 180);
        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(8);
        body.set_margin_bottom(8);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let label = Label::new(Some(&format!(
            "An unsaved recovery draft for “{origin}” is available. Recover it?"
        )));
        label.set_wrap(true);
        label.set_halign(Align::Start);
        label.set_xalign(0.0);
        label.add_css_class("paint-dialog-message");
        body.append(&label);
        dialog.content().append(&body);
        let discard = Button::with_label("Discard");
        discard.add_css_class(style::DESTRUCTIVE);
        let recover = Button::with_label("Recover");
        recover.add_css_class(style::PRIMARY);
        dialog.add_action(&discard);
        dialog.add_action(&recover);
        let handle = DialogRef::new(dialog, 440, 180);
        {
            let handle = handle.clone();
            let weak = Rc::downgrade(self);
            let discard_key = key.clone();
            discard.connect_clicked(move |_| {
                handle.close();
                if let Some(window) = weak.upgrade() {
                    let result = window.state.borrow().draft_store().remove(&discard_key);
                    match result {
                        Ok(_) => window.set_status("Recovery draft discarded."),
                        Err(error) => show_error_dialog(
                            window.window.window(),
                            "Draft Cleanup Failed",
                            &error.to_string(),
                        ),
                    }
                }
            });
        }
        {
            let handle = handle.clone();
            let weak = Rc::downgrade(self);
            let store = store.clone();
            recover.connect_clicked(move |_| {
                handle.close();
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.recover_draft(&store, &key);
            });
        }
        present_dialog_deferred(handle);
    }

    fn recover_draft(self: &Rc<Self>, store: &DraftStore, key: &str) {
        let record = match store.read(key) {
            Ok(record) => record,
            Err(error) => {
                // Never delete failed recovery data.
                show_error_dialog(
                    self.window.window(),
                    "Could Not Recover Draft",
                    &format!("{error}\n\nThe draft file was kept for another attempt."),
                );
                self.set_status(format!("Draft recovery failed: {error}"));
                return;
            }
        };
        match PaintState::from_draft_record(record, store.clone()) {
            Ok(state) => {
                self.replace_state(state);
                self.set_status("Recovered unsaved draft — save to keep it.");
            }
            Err(error) => {
                show_error_dialog(
                    self.window.window(),
                    "Could Not Recover Draft",
                    &format!("{error}\n\nThe draft file was kept for another attempt."),
                );
            }
        }
    }
}

fn compact_button(button: Button, tooltip: &str) -> Button {
    button.add_css_class("paint-zoom-button");
    button.add_css_class(style::FLAT);
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button.set_valign(Align::Center);
    button
}

fn icon_button(icon_name: &str, tooltip: &str) -> Button {
    let button = Button::from_icon_name(icon_name);
    button.add_css_class("paint-header-button");
    button.add_css_class(style::FLAT);
    button.set_tooltip_text(Some(tooltip));
    button.set_valign(Align::Center);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

// Keep the weak-window helper referenced for future external integration.
#[allow(dead_code)]
fn _weak_type(_: Weak<PaintWindow>) {}
