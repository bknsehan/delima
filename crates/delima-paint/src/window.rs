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
    APP_NAME, BRUSH_PRESETS, BrushMode, BrushPreset, DirtyChoice, FillReference, GradientMode,
    LassoMode, MOUSE_PRESSURE, PNG_EXTENSION, PROJECT_EXTENSION, PaintError, PaintState,
    PendingAction, STYLUS_FALLBACK_PRESSURE, StrokeUpdate, TOOL_BRUSH, TOOL_EYEDROPPER, TOOL_FILL,
    TOOL_GRADIENT, TOOL_MOVE, TOOL_PAN, TOOL_SELECT_FREEHAND, TOOL_SELECT_RECT, TOOL_TRANSFORM,
    Tool, resolve_png_path, resolve_project_path,
};
use delima_paint::png::ExportOptions;
use delima_paint::gpu::{CanvasPalette, GpuCanvas};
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
    Entry, EventControllerKey, EventControllerLegacy, EventControllerMotion, EventControllerScroll,
    EventControllerScrollFlags, GLArea, GestureClick, GestureDrag, GestureStylus, Image, Label,
    Orientation, Overlay, PolicyType, Popover, ScrolledWindow, Stack, StackSwitcher, ToggleButton,
    Window,
};
use tupai::{
    DrawingColor, NumberFieldSpec, ThemeManager, TupaiColorButton, TupaiColorPicker, TupaiDialog,
    TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode, TupaiNumberField, TupaiPalette,
    TupaiSection, TupaiToolRail, TupaiWindow, context_menu, style,
};

const APP_CSS: &str = include_str!("style.css");
const DRAFT_DELAY_MS: u64 = 900;
const DEFAULT_DOC_WIDTH: f64 = 1024.0;
const DEFAULT_DOC_HEIGHT: f64 = 640.0;
/// Keyboard/button view rotation step (15 degrees).
const ROTATE_STEP: f64 = std::f64::consts::PI / 12.0;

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
        Tool::Move => "move",
        // Brush/eraser draw their own size ring on a dedicated overlay layer;
        // hide the OS pointer so only the ring is visible.
        Tool::Brush => "none",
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
    full_upload: bool,
}

impl CanvasRenderer {
    fn new() -> Self {
        Self {
            cache: TileCache::new(),
            surfaces: HashMap::new(),
            dirty: DirtyTileTracker::new(),
            full_upload: true,
        }
    }

    fn invalidate_tiles(&mut self, coords: &[TileCoord]) {
        self.dirty.mark(coords);
    }

    fn invalidate_all(&mut self) {
        self.cache.clear();
        self.surfaces.clear();
        self.dirty.clear();
        self.full_upload = true;
    }

    fn mark_full_upload(&mut self) {
        self.full_upload = true;
    }

    fn take_full_upload(&mut self) -> bool {
        std::mem::replace(&mut self.full_upload, false)
    }

    /// Prepares `coord` for drawing and returns whether its composited bytes
    /// were refreshed (changed or first time).
    /// Refreshes `coord` only when it is dirty or not cached yet. The cache
    /// itself is the source of truth for both the GL and Cairo paths; the
    /// Cairo surface map is an extra layer used only by the CPU fallback.
    fn prepare_tile(
        &mut self,
        document: &Document,
        coord: TileCoord,
        effects: ImageEffects,
        want_surface: bool,
    ) -> bool {
        let cached = self.cache.get(coord).is_some();
        let dirty = self.dirty.take(coord);
        if cached && !dirty {
            // CPU fallback may need a surface for a tile cached by the GL path.
            if want_surface && !self.surfaces.contains_key(&coord) {
                let surface = self.cache.get(coord).and_then(make_surface);
                self.surfaces.insert(coord, surface);
            }
            return false;
        }
        let changed = match self.cache.refresh_with_effects(document, coord, effects) {
            Ok(changed) => changed,
            Err(_) => return false,
        };
        if want_surface && (changed || !self.surfaces.contains_key(&coord)) {
            let surface = self.cache.get(coord).and_then(make_surface);
            self.surfaces.insert(coord, surface);
        }
        changed
    }

    /// Composites and uploads every tile of the document (used on resize,
    /// undo, effect changes, and the first frame).
    fn upload_all_tiles(
        &mut self,
        gpu: &mut GpuCanvas,
        document: &Document,
        effects: ImageEffects,
    ) {
        let tiles_x = document.width().div_ceil(TILE_SIZE);
        let tiles_y = document.height().div_ceil(TILE_SIZE);
        for ty in 0..tiles_y {
            for tx in 0..tiles_x {
                let coord = TileCoord::new(tx as u16, ty as u16);
                self.prepare_tile(document, coord, effects, false);
                self.upload_tile(gpu, document, tx, ty, coord);
            }
        }
    }

    /// Uploads the tiles that were marked dirty since the last frame. The GL
    /// path never rebuilds surfaces, so this is O(dirty tiles), not O(document).
    fn upload_dirty_tiles(
        &mut self,
        gpu: &mut GpuCanvas,
        document: &Document,
        effects: ImageEffects,
    ) {
        let coords = self.dirty.drain();
        for coord in coords {
            let tx = u32::from(coord.tx);
            let ty = u32::from(coord.ty);
            if tx * TILE_SIZE >= document.width() || ty * TILE_SIZE >= document.height() {
                continue;
            }
            let changed = match self.cache.refresh_with_effects(document, coord, effects) {
                Ok(changed) => changed,
                Err(_) => continue,
            };
            if !changed {
                continue;
            }
            self.upload_tile(gpu, document, tx, ty, coord);
        }
    }

    fn upload_tile(
        &self,
        gpu: &mut GpuCanvas,
        document: &Document,
        tx: u32,
        ty: u32,
        coord: TileCoord,
    ) {
        let Some(bytes) = self.cache.get(coord) else {
            return;
        };
        let x0 = tx * TILE_SIZE;
        let y0 = ty * TILE_SIZE;
        let tile_w = (document.width() - x0).min(TILE_SIZE) as i32;
        let tile_h = (document.height() - y0).min(TILE_SIZE) as i32;
        gpu.upload_tile(
            x0 as i32,
            y0 as i32,
            tile_w,
            tile_h,
            TILE_SIZE as i32,
            bytes,
        );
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

// --------------------------------------------------------------- window

#[derive(Clone, Copy)]
struct PanBase {
    view: ViewTransform,
}

/// Ctrl+drag navigation gesture: horizontal drag rotates the view around its
/// center, vertical drag zooms around the gesture's anchor point.
#[derive(Clone, Copy)]
struct NavGesture {
    start_x: f64,
    start_y: f64,
    anchor_x: f64,
    anchor_y: f64,
    base_view: ViewTransform,
}

/// Vertical drag pixels per e-fold zoom, matching Artana's pen zoom feel.
const NAV_ZOOM_SCALE: f64 = 180.0;
/// Horizontal drag radians per pixel for Ctrl+drag rotation.
const NAV_ROTATE_PER_PX: f64 = 0.008;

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

/// Active pointer-driven layer reorder: source layer and pointer y in list
/// coordinates at press time.
#[derive(Clone, Copy)]
struct LayerDrag {
    source: LayerId,
    start_list_y: f64,
}

struct EffectControls {
    brightness: TupaiNumberField,
    contrast: TupaiNumberField,
    saturation: TupaiNumberField,
    hue: TupaiNumberField,
    blur: TupaiNumberField,
    apply: Button,
    cancel: Button,
}

pub struct PaintWindow {
    window: TupaiWindow,
    state: RefCell<PaintState>,
    canvas: GLArea,
    overlay: DrawingArea,
    renderer: RefCell<CanvasRenderer>,
    gpu: RefCell<GpuCanvas>,
    gl_ready: Cell<bool>,
    theme: ThemeManager,
    view: Cell<ViewTransform>,
    fit_mode: Cell<bool>,
    rotation: Cell<f64>,
    mirror: Cell<bool>,
    last_pressure: Cell<(f32, f32, f32)>,
    rotation_label: Label,
    pan_drag: Cell<Option<PanBase>>,
    mouse_stroke: Cell<bool>,
    stylus_stroke: Cell<bool>,
    last_pointer: Cell<(f64, f64)>,
    window_pointer: Cell<(f64, f64)>,
    pointer_inside: Cell<bool>,
    cursor_ring: DrawingArea,
    eraser_tip_active: Cell<bool>,
    pen_button_eraser: Cell<bool>,
    pan_button_active: Cell<bool>,
    nav_gesture: Cell<Option<NavGesture>>,
    stylus_nav: Cell<bool>,
    stroke_mode_override: Cell<Option<BrushMode>>,
    mode_button: Button,
    pen_hold_check: CheckButton,
    status_label: Label,
    floating_label: Label,
    zoom_label: Label,
    undo_button: Button,
    redo_button: Button,
    layer_list: GtkBox,
    tool_rail: TupaiToolRail,
    color_picker: TupaiColorPicker,
    color_button: TupaiColorButton,
    size_field: TupaiNumberField,
    opacity_field: TupaiNumberField,
    stabilizer_field: TupaiNumberField,
    stabilization_dropdown: DropDown,
    hardness_field: TupaiNumberField,
    flow_field: TupaiNumberField,
    pressure_curve_field: TupaiNumberField,
    tilt_check: CheckButton,
    tilt_strength_field: TupaiNumberField,
    fill_tolerance_field: TupaiNumberField,
    fill_ref_active: CheckButton,
    fill_ref_visible: CheckButton,
    gradient_linear: CheckButton,
    gradient_radial: CheckButton,
    lasso_freehand: CheckButton,
    lasso_polygon: CheckButton,
    auto_catch_check: CheckButton,
    transform_scale: TupaiNumberField,
    transform_angle: TupaiNumberField,
    transform_apply_button: Button,
    transform_cancel_button: Button,
    options_stack: Stack,
    preset_buttons: Vec<(usize, Button)>,
    brush_previews: Vec<DrawingArea>,
    brush_preview_color: Rc<Cell<DrawingColor>>,
    selected_preset: Cell<Option<usize>>,
    color_palette: TupaiPalette,
    selection_label: Label,
    selection_clear_buttons: Vec<Button>,
    layer_opacity_field: TupaiNumberField,
    blend_dropdown: DropDown,
    alpha_lock_toggle: ToggleButton,
    clipping_toggle: ToggleButton,
    layer_tool_buttons: Vec<(Button, &'static str)>,
    layer_rows: RefCell<Vec<(LayerId, GtkBox, Image, bool)>>,
    layer_drag: Cell<Option<LayerDrag>>,
    dummy_effect_buttons: Vec<(Button, &'static str)>,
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

fn number_group(
    title: &str,
    tooltip: &str,
    spec: NumberFieldSpec,
    value: f64,
) -> (GtkBox, TupaiNumberField) {
    let label = Label::new(Some(title));
    label.add_css_class("paint-option-label");
    let field = TupaiNumberField::new(spec, value);
    field.widget().set_tooltip_text(Some(tooltip));
    field
        .entry()
        .update_property(&[gtk::accessible::Property::Label(tooltip)]);
    let group = GtkBox::new(Orientation::Horizontal, 6);
    group.set_valign(Align::Center);
    group.append(&label);
    group.append(field.widget());
    (group, field)
}

/// Toolbar icon button for the layer list.
fn layer_tool_button(icon_name: &str, tooltip: &str) -> Button {
    let button = Button::from_icon_name(icon_name);
    button.add_css_class("paint-layer-tool-button");
    button.add_css_class(style::FLAT);
    button.set_tooltip_text(Some(tooltip));
    button.set_hexpand(true);
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

/// Pointer y in the layer list's own coordinates for a raw pointer `event`.
fn layer_drag_list_y(window: &PaintWindow, event: &gdk::Event) -> Option<f64> {
    let bounds = window.layer_list.compute_bounds(window.window.window())?;
    let (_, wy) = event.position()?;
    Some(wy - f64::from(bounds.y()))
}

/// Paints a sample stroke for `preset` across `width`x`height`, using the
/// preset's size, opacity, hardness, flow and pressure response so each brush
/// row shows what it will look like.
fn paint_brush_preview(
    cr: &cairo::Context,
    width: f64,
    height: f64,
    preset: &BrushPreset,
    color: DrawingColor,
) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let rgb = (f64::from(color.r) / 255.0, f64::from(color.g) / 255.0, f64::from(color.b) / 255.0);
    // Light checkerboard backdrop so strokes read in any drawing color.
    let cell: f64 = 5.0;
    let mut row = 0usize;
    let mut y = 0.0;
    while y < height {
        let mut col = 0usize;
        let mut x = 0.0;
        while x < width {
            if (row + col) % 2 == 0 {
                cr.set_source_rgb(0.93, 0.94, 0.96);
            } else {
                cr.set_source_rgb(0.83, 0.85, 0.89);
            }
            cr.rectangle(x, y, cell.min(width - x), cell.min(height - y));
            let _ = cr.fill();
            x += cell;
            col += 1;
        }
        y += cell;
        row += 1;
    }
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.18);
    cr.set_line_width(1.0);
    cr.rectangle(0.5, 0.5, (width - 1.0).max(0.0), (height - 1.0).max(0.0));
    let _ = cr.stroke();
    // The sample line is a gentle S-curve, like a pen flick.
    let steps = (width.max(8.0)) as usize;
    let mut points = Vec::with_capacity(steps);
    for step in 0..=steps {
        let t = step as f64 / steps as f64;
        let x = 4.0 + t * (width - 8.0);
        let y = height * 0.5 + (t * std::f64::consts::TAU).sin() * height * 0.22;
        let pressure = (0.35 + 0.65 * (t * std::f64::consts::PI).sin()).clamp(0.0, 1.0);
        points.push((x, y, pressure));
    }
    // Match the engine: radius scales with pressure, flow and opacity give the
    // stroke's alpha, hardness gives a soft edge below 1.0.
    let shaped = |pressure: f64| -> f64 { pressure.powf(f64::from(preset.pressure_curve)) };
    let base_radius = (f64::from(preset.size) * 0.5).clamp(1.0, height * 0.5 - 1.0);
    let alpha = (f64::from(preset.opacity) * f64::from(preset.flow)).clamp(0.05, 1.0);
    let hardness = f64::from(preset.hardness);
    cr.save().ok();
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    for pair in points.windows(2) {
        let (x0, y0, p0) = pair[0];
        let (x1, y1, p1) = pair[1];
        let pressure = shaped((p0 + p1) * 0.5);
        let radius = (base_radius * (0.25 + 0.75 * pressure)).max(0.6);
        let width = radius * 2.0;
        if hardness >= 0.85 {
            cr.set_source_rgba(rgb.0, rgb.1, rgb.2, alpha);
            cr.set_line_width(width);
            cr.move_to(x0, y0);
            cr.line_to(x1, y1);
            let _ = cr.stroke();
        } else {
            // Soft brush: layered strokes approximate the hardness falloff.
            let layers = 4;
            for layer in 0..layers {
                let t = (layer + 1) as f64 / layers as f64;
                let layer_radius = radius * (0.35 + 0.65 * t);
                let layer_alpha = alpha * (0.35 + 0.65 * t) * (1.0 - hardness * 0.5);
                cr.set_source_rgba(rgb.0, rgb.1, rgb.2, layer_alpha.clamp(0.03, 1.0));
                cr.set_line_width(layer_radius * 2.0);
                cr.move_to(x0, y0);
                cr.line_to(x1, y1);
                let _ = cr.stroke();
            }
        }
    }
    cr.restore().ok();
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
            Tool::Move => {
                cr.move_to(w * 0.50, h * 0.16);
                cr.line_to(w * 0.50, h * 0.84);
                cr.move_to(w * 0.16, h * 0.50);
                cr.line_to(w * 0.84, h * 0.50);
                cr.move_to(w * 0.50, h * 0.14);
                cr.line_to(w * 0.38, h * 0.28);
                cr.move_to(w * 0.50, h * 0.14);
                cr.line_to(w * 0.62, h * 0.28);
                cr.move_to(w * 0.50, h * 0.86);
                cr.line_to(w * 0.38, h * 0.72);
                cr.move_to(w * 0.50, h * 0.86);
                cr.line_to(w * 0.62, h * 0.72);
                cr.move_to(w * 0.14, h * 0.50);
                cr.line_to(w * 0.28, h * 0.38);
                cr.move_to(w * 0.14, h * 0.50);
                cr.line_to(w * 0.28, h * 0.62);
                cr.move_to(w * 0.86, h * 0.50);
                cr.line_to(w * 0.72, h * 0.38);
                cr.move_to(w * 0.86, h * 0.50);
                cr.line_to(w * 0.72, h * 0.62);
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

fn stylus_is_eraser(gesture: &GestureStylus) -> bool {
    gesture
        .device_tool()
        .is_some_and(|tool| tool.tool_type() == gdk::DeviceToolType::Eraser)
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
        window.window().set_default_size(1180, 720);
        window.window().set_title(Some(APP_NAME));
        window.header().set_subtitle(Some("Untitled · 1024×640"));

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

        // Tools live in the header bar, to the right of the File menu.
        let tool_rail = TupaiToolRail::new_horizontal();
        for (id, tool, tip) in [
            (TOOL_BRUSH, Tool::Brush, "Brush (B) — X switches paint/erase"),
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
            (
                TOOL_MOVE,
                Tool::Move,
                "Move (V) — drag pixels or floating selection",
            ),
            (TOOL_PAN, Tool::Pan, "Pan (H)"),
        ] {
            let _ = tool_rail.add_tool_widget(id, &tool_glyph(tool), tip);
        }
        window.header().pack_start(tool_rail.widget());

        // Contextual options bar.
        let (size_group, size_field) = number_group(
            "Size",
            "Brush diameter in pixels — type or drag",
            NumberFieldSpec::new(1.0, 96.0, 1.0, 0, "px"),
            f64::from(state.brush_size()),
        );
        let (opacity_group, opacity_field) = number_group(
            "Opacity",
            "Brush or eraser opacity percentage — type or drag",
            NumberFieldSpec::new(0.0, 100.0, 1.0, 0, "%"),
            f64::from(state.opacity()) * 100.0,
        );
        let (stabilizer_group, stabilizer_field) = number_group(
            "Stabilizer",
            "Stroke stabilization strength — type or drag",
            NumberFieldSpec::new(0.0, 10.0, 0.5, 1, ""),
            f64::from(state.stabilizer()),
        );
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
        let mode_button = Button::with_label("Paint");
        mode_button.add_css_class(style::SECONDARY);
        mode_button.set_tooltip_text(Some(
            "Switch brush mode: paint or erase (X, or pen barrel button)",
        ));
        mode_button.update_property(&[gtk::accessible::Property::Label("Brush mode")]);
        let ink_page = GtkBox::new(Orientation::Horizontal, 10);
        ink_page.set_valign(Align::Center);
        ink_page.append(&mode_button);
        ink_page.append(&size_group);
        ink_page.append(&opacity_group);

        let tol_percent = f64::from(state.fill_tolerance()) / 255.0 * 100.0;
        let (tolerance_group, fill_tolerance_field) = number_group(
            "Tolerance",
            "Fill tolerance percentage — type or drag",
            NumberFieldSpec::new(0.0, 100.0, 1.0, 0, "%"),
            tol_percent,
        );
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

        let lasso_freehand = CheckButton::with_label("Freehand");
        let lasso_polygon = CheckButton::with_label("Polygon");
        lasso_freehand.set_active(true);
        let auto_catch_check = CheckButton::with_label("Auto-catch");
        auto_catch_check.set_tooltip_text(Some(
            "Click a region with Freehand Select to auto-catch its contiguous boundary (uses Fill tolerance)",
        ));
        let select_hint = Label::new(Some(
            "Drag to select · Polygon: click vertices, double-click to close",
        ));
        select_hint.add_css_class("paint-option-label");
        let select_clear_button = Button::with_label("Clear Selection");
        select_clear_button.add_css_class(style::SECONDARY);
        let select_page = GtkBox::new(Orientation::Horizontal, 10);
        select_page.set_valign(Align::Center);
        select_page.append(&lasso_freehand);
        select_page.append(&lasso_polygon);
        select_page.append(&auto_catch_check);
        select_page.append(&select_hint);
        select_page.append(&select_clear_button);

        let (transform_scale_group, transform_scale) = number_group(
            "Scale",
            "Transform scale percentage — type or drag",
            NumberFieldSpec::new(10.0, 400.0, 1.0, 0, "%"),
            100.0,
        );
        let (transform_angle_group, transform_angle) = number_group(
            "Rotate",
            "Transform rotation degrees — type or drag",
            NumberFieldSpec::new(-180.0, 180.0, 1.0, 0, "°"),
            0.0,
        );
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
        options_stack.set_hhomogeneous(false);
        options_stack.set_vhomogeneous(false);
        options_stack.add_named(&ink_page, Some("ink"));
        options_stack.add_named(&fill_page, Some("fill"));
        options_stack.add_named(&gradient_page, Some("gradient"));
        options_stack.add_named(&select_page, Some("select"));
        options_stack.add_named(&transform_page, Some("transform"));
        options_stack.add_named(&simple_page, Some("simple"));
        options_stack.set_visible_child_name("ink");

        let color_button = TupaiColorButton::new(initial_color);
        color_button.set_label_visible(false);
        color_button.widget().set_tooltip_text(Some(
            "Drawing color — click to open the compact picker",
        ));
        let color_box = GtkBox::new(Orientation::Horizontal, 6);
        color_box.set_valign(Align::Center);
        color_box.append(color_button.widget());
        let options_content = GtkBox::new(Orientation::Horizontal, 10);
        options_content.add_css_class("paint-options-content");
        options_content.set_valign(Align::Center);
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
        let canvas = GLArea::new();
        canvas.add_css_class("paint-canvas-viewport");
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.set_focusable(true);
        canvas.set_has_depth_buffer(false);
        canvas.set_has_stencil_buffer(false);
        canvas.set_cursor_from_name(Some(tool_cursor(state.tool())));
        canvas.set_tooltip_text(Some("Drag to paint · Scroll to zoom · H pans · 4/6 rotate · 5 reset · M mirror"));
        canvas.update_property(&[gtk::accessible::Property::Label(
            "Paint canvas: drag with the pointer or stylus to draw",
        )]);
        let overlay = DrawingArea::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.set_can_target(false);
        overlay.set_can_focus(false);
        // Dedicated lightweight cursor ring: repainted on pointer motion with a
        // full-widget redraw of just this layer, so the ring tracks at input
        // rate without waiting for a GL frame.
        let cursor_ring = DrawingArea::new();
        cursor_ring.set_hexpand(true);
        cursor_ring.set_vexpand(true);
        cursor_ring.set_can_target(false);
        cursor_ring.set_can_focus(false);
        cursor_ring.add_css_class("paint-cursor-ring");
        let canvas_overlay = Overlay::new();
        canvas_overlay.set_hexpand(true);
        canvas_overlay.set_vexpand(true);
        canvas_overlay.set_child(Some(&canvas));
        canvas_overlay.add_overlay(&overlay);
        canvas_overlay.add_overlay(&cursor_ring);

        // Status bar.
        let status_label = Label::new(Some("Brush ready — drag on the canvas to paint."));
        status_label.add_css_class("paint-status-label");
        status_label.set_halign(Align::Start);
        status_label.set_hexpand(true);
        status_label.set_xalign(0.0);
        status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let floating_label = Label::new(Some("Floating selection"));
        floating_label.add_css_class("paint-option-value");
        floating_label.set_visible(false);
        let zoom_out_button = Button::with_label("−");
        let zoom_out_button = compact_button(zoom_out_button, "Zoom out (−)");
        let zoom_label = Label::new(Some("Fit"));
        zoom_label.add_css_class("paint-option-value");
        zoom_label.set_width_chars(7);
        zoom_label.set_xalign(0.5);
        let zoom_in_button = compact_button(Button::with_label("+"), "Zoom in (+)");
        let fit_button = compact_button(Button::with_label("Fit"), "Fit canvas to window (0)");
        let rotate_left_button = compact_button(Button::with_label("↺"), "Rotate view left (4)");
        let rotate_right_button = compact_button(Button::with_label("↻"), "Rotate view right (6)");
        let rotate_reset_button = compact_button(Button::with_label("0°"), "Reset view rotation (5)");
        let mirror_button = compact_button(Button::with_label("Mirror"), "Mirror view horizontally (M)");
        let rotation_label = Label::new(Some("0°"));
        rotation_label.add_css_class("paint-option-value");
        rotation_label.set_width_chars(5);
        rotation_label.set_xalign(0.5);
        let status_bar = GtkBox::new(Orientation::Horizontal, 6);
        status_bar.add_css_class("paint-statusbar");
        status_bar.append(&status_label);
        status_bar.append(&floating_label);
        status_bar.append(&rotate_left_button);
        status_bar.append(&rotation_label);
        status_bar.append(&rotate_right_button);
        status_bar.append(&rotate_reset_button);
        status_bar.append(&mirror_button);
        status_bar.append(&zoom_out_button);
        status_bar.append(&zoom_label);
        status_bar.append(&zoom_in_button);
        status_bar.append(&fit_button);
        let canvas_area = GtkBox::new(Orientation::Vertical, 0);
        canvas_area.add_css_class("paint-canvas-area");
        canvas_area.set_hexpand(true);
        canvas_area.set_vexpand(true);
        canvas_area.append(&canvas_overlay);
        canvas_area.append(&status_bar);

        // Left column: brushes on top, colors below.
        let left_panel = GtkBox::new(Orientation::Vertical, 0);
        left_panel.add_css_class("paint-left-panel");
        left_panel.set_size_request(196, -1);
        left_panel.set_hexpand(false);
        left_panel.set_valign(Align::Fill);

        let brush_panel = GtkBox::new(Orientation::Vertical, 0);
        brush_panel.set_vexpand(true);
        let brush_title = Label::new(Some("Brushes"));
        brush_title.add_css_class("paint-section-title");
        brush_title.set_halign(Align::Start);
        let brush_panel_header = GtkBox::new(Orientation::Horizontal, 6);
        brush_panel_header.add_css_class("paint-panel-header");
        brush_panel_header.append(&brush_title);
        brush_panel.append(&brush_panel_header);
        let preset_row = GtkBox::new(Orientation::Vertical, 3);
        preset_row.add_css_class("paint-brush-list");
        let brush_preview_color = Rc::new(Cell::new(initial_color));
        let mut preset_buttons = Vec::new();
        let mut brush_previews = Vec::new();
        for (index, preset) in BRUSH_PRESETS.iter().enumerate() {
            let preview = DrawingArea::new();
            preview.set_content_width(52);
            preview.set_content_height(26);
            preview.set_valign(Align::Center);
            preview.set_can_target(false);
            {
                let color = Rc::clone(&brush_preview_color);
                preview.set_draw_func(move |_, cr, width, height| {
                    paint_brush_preview(
                        cr,
                        f64::from(width),
                        f64::from(height),
                        &BRUSH_PRESETS[index],
                        color.get(),
                    );
                });
            }
            let name = Label::new(Some(preset.name));
            name.add_css_class("paint-brush-name");
            name.set_halign(Align::Start);
            let detail = Label::new(Some(&format!(
                "{:.0}px · {:.0}%",
                preset.size,
                preset.opacity * 100.0
            )));
            detail.add_css_class("paint-option-label");
            detail.set_halign(Align::Start);
            let text = GtkBox::new(Orientation::Vertical, 0);
            text.set_valign(Align::Center);
            text.append(&name);
            text.append(&detail);
            let content = GtkBox::new(Orientation::Horizontal, 6);
            content.append(&preview);
            content.append(&text);
            let button = Button::new();
            button.add_css_class("paint-brush-row");
            button.add_css_class(style::FLAT);
            button.set_child(Some(&content));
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
            brush_previews.push(preview);
        }
        let brush_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .propagate_natural_width(false)
            .propagate_natural_height(false)
            .min_content_width(0)
            .min_content_height(120)
            .vexpand(true)
            .child(&preset_row)
            .build();
        brush_scroller.add_css_class("paint-panel-scroll");
        brush_panel.append(&brush_scroller);

        let color_panel = GtkBox::new(Orientation::Vertical, 0);
        color_panel.add_css_class("paint-color-panel");
        let color_title = Label::new(Some("Color"));
        color_title.add_css_class("paint-section-title");
        color_title.set_halign(Align::Start);
        let color_header = GtkBox::new(Orientation::Horizontal, 6);
        color_header.add_css_class("paint-panel-header");
        color_header.append(&color_title);
        color_panel.append(&color_header);
        let color_body = GtkBox::new(Orientation::Vertical, 4);
        color_body.add_css_class("paint-color-body");
        let color_picker = TupaiColorPicker::with_wheel_size(initial_color, 148);
        color_body.append(color_picker.widget());
        let palette_label = Label::new(Some("Palette"));
        palette_label.add_css_class("paint-option-label");
        palette_label.set_halign(Align::Start);
        color_body.append(&palette_label);
        let palette_values: Vec<DrawingColor> = PALETTE_COLORS
            .iter()
            .map(|color| drawing_color(*color))
            .collect();
        let color_palette = TupaiPalette::with_columns(&palette_values, Some(initial_color), 4);
        color_body.append(color_palette.widget());
        color_panel.append(&color_body);
        left_panel.append(&brush_panel);
        left_panel.append(&color_panel);

        // Right column: two tabs — Layers (default) and Brush settings.
        let tab_stack = Stack::new();
        tab_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        tab_stack.set_hexpand(true);
        tab_stack.set_vexpand(true);
        tab_stack.set_hhomogeneous(true);
        tab_stack.set_vhomogeneous(true);
        let tab_switcher = StackSwitcher::new();
        tab_switcher.set_stack(Some(&tab_stack));
        tab_switcher.add_css_class("paint-tab-switcher");
        tab_switcher.set_halign(Align::Fill);
        let right_header = GtkBox::new(Orientation::Horizontal, 6);
        right_header.add_css_class("tupai-inspector-header");
        right_header.append(&tab_switcher);

        let layers_page = GtkBox::new(Orientation::Vertical, 0);
        layers_page.add_css_class("paint-tab-page");
        let layers_section = TupaiSection::new("Layers");
        let layer_tools = GtkBox::new(Orientation::Horizontal, 2);
        layer_tools.add_css_class("paint-layer-tools");
        layer_tools.set_homogeneous(true);
        let add_layer_button = layer_tool_button("list-add-symbolic", "Add Layer (Ctrl+Shift+N)");
        let duplicate_layer_button =
            layer_tool_button("edit-copy-symbolic", "Duplicate Layer");
        let merge_layer_button = layer_tool_button("go-down-symbolic", "Merge Down");
        let group_layer_button = layer_tool_button("folder-new-symbolic", "Group Layer");
        let delete_layer_button = layer_tool_button("edit-delete-symbolic", "Delete Layer");
        for button in [
            &add_layer_button,
            &duplicate_layer_button,
            &merge_layer_button,
            &group_layer_button,
            &delete_layer_button,
        ] {
            layer_tools.append(button);
        }
        layers_section.content().append(&layer_tools);
        let layer_list = GtkBox::new(Orientation::Vertical, 2);
        layer_list.set_hexpand(true);
        let layer_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .propagate_natural_width(false)
            .propagate_natural_height(false)
            .min_content_width(0)
            .min_content_height(120)
            .vexpand(true)
            .child(&layer_list)
            .build();
        layer_scroller.add_css_class("paint-layer-scroll");
        layers_section.content().append(&layer_scroller);
        let layer_props = GtkBox::new(Orientation::Vertical, 6);
        layer_props.set_margin_top(6);
        let (layer_opacity_group, layer_opacity_field) = number_group(
            "Opacity",
            "Active layer opacity percentage — type or drag",
            NumberFieldSpec::new(0.0, 100.0, 1.0, 0, "%"),
            100.0,
        );
        layer_props.append(&layer_opacity_group);
        let blend_label = Label::new(Some("Blend mode"));
        blend_label.add_css_class("paint-option-label");
        blend_label.set_halign(Align::Start);
        let blend_dropdown = DropDown::from_strings(&BlendMode::ALL.map(BlendMode::label));
        blend_dropdown.set_tooltip_text(Some("Active layer blend mode"));
        blend_dropdown.update_property(&[gtk::accessible::Property::Label("Layer blend mode")]);
        layer_props.append(&blend_label);
        layer_props.append(&blend_dropdown);
        let alpha_lock_toggle = ToggleButton::with_label("Alpha lock");
        alpha_lock_toggle.add_css_class("paint-layer-toggle");
        alpha_lock_toggle.set_tooltip_text(Some("Paint and fill preserve existing transparency"));
        alpha_lock_toggle.update_property(&[gtk::accessible::Property::Label("Alpha lock")]);
        let clipping_toggle = ToggleButton::with_label("Clipping mask");
        clipping_toggle.add_css_class("paint-layer-toggle");
        clipping_toggle
            .set_tooltip_text(Some("Show this layer only where the layer below has alpha"));
        clipping_toggle.update_property(&[gtk::accessible::Property::Label("Clipping mask")]);
        let toggles_row = GtkBox::new(Orientation::Horizontal, 6);
        toggles_row.set_homogeneous(true);
        toggles_row.append(&alpha_lock_toggle);
        toggles_row.append(&clipping_toggle);
        layer_props.append(&toggles_row);
        layers_section.content().append(&layer_props);
        layers_page.append(layers_section.widget());
        let layers_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Never)
            .propagate_natural_width(false)
            .propagate_natural_height(false)
            .min_content_width(0)
            .hexpand(true)
            .vexpand(true)
            .child(&layers_page)
            .build();
        layers_scroller.add_css_class("tupai-inspector-scroll");
        tab_stack.add_titled(&layers_scroller, Some("layers-tab"), "Layers");

        let brush_page = GtkBox::new(Orientation::Vertical, 0);
        brush_page.add_css_class("paint-tab-page");
        let brush_dynamics_section = TupaiSection::new("Brush Dynamics");
        let stabilizer_row = GtkBox::new(Orientation::Vertical, 4);
        stabilizer_row.append(&stabilizer_group);
        let smooth_row = GtkBox::new(Orientation::Horizontal, 8);
        smooth_row.append(&stabilization_label);
        smooth_row.append(&stabilization_dropdown);
        stabilizer_row.append(&smooth_row);
        brush_dynamics_section.content().append(&stabilizer_row);
        // Brush engine settings: dab shape and pen response.
        let engine_hint = Label::new(Some("Dab and pen response"));
        engine_hint.set_halign(Align::Start);
        engine_hint.set_xalign(0.0);
        engine_hint.set_margin_top(8);
        engine_hint.add_css_class("paint-option-label");
        brush_dynamics_section.content().append(&engine_hint);
        let engine_body = GtkBox::new(Orientation::Vertical, 6);
        let (hardness_group, hardness_field) = number_group(
            "Hardness",
            "Brush edge hardness (1 is crisp, lower is softer)",
            NumberFieldSpec::new(0.0, 1.0, 0.05, 2, ""),
            f64::from(state.hardness()),
        );
        let (flow_group, flow_field) = number_group(
            "Flow",
            "Base brush flow multiplied by pressure response",
            NumberFieldSpec::new(0.0, 1.0, 0.05, 2, ""),
            f64::from(state.flow()),
        );
        let (pressure_curve_group, pressure_curve_field) = number_group(
            "Pressure curve",
            "Pressure gamma for size and flow (0.1..8)",
            NumberFieldSpec::new(0.1, 8.0, 0.1, 1, ""),
            f64::from(state.pressure_curve()),
        );
        let tilt_check = CheckButton::with_label("Pen tilt orients the dab");
        tilt_check.set_active(state.tilt_enabled());
        tilt_check.set_tooltip_text(Some("Use pen tilt to orient the dab ellipse"));
        let (tilt_strength_group, tilt_strength_field) = number_group(
            "Tilt strength",
            "Pen tilt ellipse strength (0..1)",
            NumberFieldSpec::new(0.0, 1.0, 0.05, 2, ""),
            f64::from(state.tilt_strength()),
        );
        for group in [
            &hardness_group,
            &flow_group,
            &pressure_curve_group,
            &tilt_strength_group,
        ] {
            engine_body.append(group);
        }
        engine_body.append(&tilt_check);
        brush_dynamics_section.content().append(&engine_body);

        brush_page.append(brush_dynamics_section.widget());
        let pen_section = TupaiSection::new("Pen & Input");
        let pen_hold_check = CheckButton::with_label("Hold pen button to erase");
        pen_hold_check.set_active(state.pen_button_hold());
        pen_hold_check.set_tooltip_text(Some(
            "On: holding the pen's eraser button erases while held. Off: each press toggles paint/erase.",
        ));
        let pen_hint = Label::new(Some("X toggles paint/erase. Ctrl+drag zooms (vertical) and rotates (horizontal)."));
        pen_hint.add_css_class("paint-option-label");
        pen_hint.set_halign(Align::Start);
        pen_hint.set_xalign(0.0);
        pen_hint.set_wrap(true);
        pen_section.content().append(&pen_hold_check);
        pen_section.content().append(&pen_hint);
        brush_page.append(pen_section.widget());
        let selection_section = TupaiSection::new("Selection");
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

        let effects_section = TupaiSection::new("Effects & Adjustments");
        let effects_body = GtkBox::new(Orientation::Vertical, 6);
        let (brightness_group, brightness) = number_group(
            "Brightness",
            "Image brightness — type or drag",
            NumberFieldSpec::new(-100.0, 100.0, 1.0, 0, ""),
            0.0,
        );
        let (contrast_group, contrast) = number_group(
            "Contrast",
            "Image contrast — type or drag",
            NumberFieldSpec::new(-100.0, 100.0, 1.0, 0, ""),
            0.0,
        );
        let (saturation_group, saturation) = number_group(
            "Saturation",
            "Image saturation — type or drag",
            NumberFieldSpec::new(-100.0, 100.0, 1.0, 0, ""),
            0.0,
        );
        let (hue_group, hue) = number_group(
            "Hue",
            "Hue rotation in degrees — type or drag",
            NumberFieldSpec::new(-180.0, 180.0, 1.0, 0, "°"),
            0.0,
        );
        let (blur_group, blur) = number_group(
            "Blur",
            "Gaussian-style blur radius in pixels — type or drag",
            NumberFieldSpec::new(0.0, 50.0, 1.0, 0, "px"),
            0.0,
        );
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
        let dummy_label = Label::new(Some("More adjustments"));
        dummy_label.add_css_class("paint-option-label");
        dummy_label.set_halign(Align::Start);
        dummy_label.set_margin_top(6);
        effects_body.append(&dummy_label);
        let mut dummy_effect_buttons = Vec::new();
        for (label, id) in [
            ("Sharpen", "sharpen"),
            ("Gaussian Blur", "gaussian-blur"),
            ("Noise", "noise"),
            ("Vignette", "vignette"),
        ] {
            let button = Button::with_label(label);
            button.add_css_class(style::SECONDARY);
            button.set_tooltip_text(Some("Not implemented yet — placeholder"));
            effects_body.append(&button);
            dummy_effect_buttons.push((button, id));
        }
        effects_section.content().append(&effects_body);
        let effects_controls = EffectControls {
            brightness,
            contrast,
            saturation,
            hue,
            blur,
            apply: effects_apply,
            cancel: effects_cancel,
        };

        brush_page.append(selection_section.widget());
        brush_page.append(effects_section.widget());
        let brush_scroller2 = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .propagate_natural_width(false)
            .propagate_natural_height(false)
            .min_content_width(0)
            .hexpand(true)
            .vexpand(true)
            .child(&brush_page)
            .build();
        brush_scroller2.add_css_class("tupai-inspector-scroll");
        tab_stack.add_titled(&brush_scroller2, Some("brush-tab"), "Brush");
        tab_stack.set_visible_child_name("layers-tab");

        let right_panel = GtkBox::new(Orientation::Vertical, 0);
        right_panel.add_css_class("tupai-inspector");
        right_panel.add_css_class("paint-side-panel");
        right_panel.set_size_request(272, -1);
        right_panel.set_hexpand(false);
        right_panel.append(&right_header);
        right_panel.append(&tab_stack);

        let this = Rc::new(Self {
            window,
            state: RefCell::new(state),
            canvas: canvas.clone(),
            overlay: overlay.clone(),
            renderer: RefCell::new(CanvasRenderer::new()),
            gpu: RefCell::new(GpuCanvas::new()),
            gl_ready: Cell::new(false),
            theme: theme.clone(),
            view: Cell::new(ViewTransform::new(0.0, 0.0, 1.0)),
            fit_mode: Cell::new(true),
            rotation: Cell::new(0.0),
            mirror: Cell::new(false),
            last_pressure: Cell::new((MOUSE_PRESSURE, 0.0, 0.0)),
            rotation_label,
            pan_drag: Cell::new(None),
            mouse_stroke: Cell::new(false),
            stylus_stroke: Cell::new(false),
            last_pointer: Cell::new((0.0, 0.0)),
            window_pointer: Cell::new((0.0, 0.0)),
            pointer_inside: Cell::new(false),
            cursor_ring,
            eraser_tip_active: Cell::new(false),
            pen_button_eraser: Cell::new(false),
            pan_button_active: Cell::new(false),
            nav_gesture: Cell::new(None),
            stylus_nav: Cell::new(false),
            stroke_mode_override: Cell::new(None),
            mode_button,
            pen_hold_check,
            status_label,
            floating_label,
            zoom_label,
            undo_button,
            redo_button,
            layer_list,
            tool_rail,
            color_picker,
            color_button,
            size_field,
            opacity_field,
            stabilizer_field,
            stabilization_dropdown,
            hardness_field,
            flow_field,
            pressure_curve_field,
            tilt_check,
            tilt_strength_field,
            fill_tolerance_field,
            fill_ref_active,
            fill_ref_visible,
            gradient_linear,
            gradient_radial,
            lasso_freehand,
            lasso_polygon,
            auto_catch_check,
            transform_scale,
            transform_angle,
            transform_apply_button,
            transform_cancel_button,
            options_stack,
            preset_buttons,
            brush_previews,
            brush_preview_color,
            selected_preset: Cell::new(Some(0)),
            color_palette,
            selection_label,
            selection_clear_buttons,
            layer_opacity_field,
            blend_dropdown,
            alpha_lock_toggle,
            clipping_toggle,
            layer_tool_buttons: vec![
                (add_layer_button.clone(), "add"),
                (duplicate_layer_button.clone(), "duplicate"),
                (merge_layer_button.clone(), "merge-down"),
                (group_layer_button.clone(), "group"),
                (delete_layer_button.clone(), "delete"),
            ],
            layer_rows: RefCell::new(Vec::new()),
            layer_drag: Cell::new(None),
            dummy_effect_buttons,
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
            &rotate_left_button,
            &rotate_right_button,
            &rotate_reset_button,
            &mirror_button,
        );
        this.wire_canvas();
        this.wire_layer_drag();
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
        workspace.append(&left_panel);
        workspace.append(&canvas_area);
        workspace.append(&right_panel);

        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("paint-root");
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.append(&options_bar);
        root.append(&workspace);
        this.window.content().set_spacing(0);
        this.window.content().append(&root);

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
            self.size_field.connect_changed(move |size| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window.state.borrow_mut().set_radius((size * 0.5) as f32);
                window.cursor_ring.queue_draw();
                window.mark_preset_custom();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.opacity_field.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window
                    .state
                    .borrow_mut()
                    .set_opacity((value / 100.0) as f32);
                window.mark_preset_custom();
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
                window.brush_preview_color.set(color);
                window.queue_brush_previews();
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
                window.brush_preview_color.set(color);
                window.queue_brush_previews();
            });
        }
    }

    fn wire_new_controls(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.mode_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_brush_mode();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.pen_hold_check.connect_toggled(move |check| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window
                    .state
                    .borrow_mut()
                    .set_pen_button_hold(check.is_active());
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.stabilizer_field.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window.state.borrow_mut().set_stabilizer(value as f32);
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
            self.hardness_field.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window.state.borrow_mut().set_hardness(value as f32);
                window.queue_brush_previews();
                window.mark_preset_custom();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.flow_field.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window.state.borrow_mut().set_flow(value as f32);
                window.queue_brush_previews();
                window.mark_preset_custom();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.pressure_curve_field.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window.state.borrow_mut().set_pressure_curve(value as f32);
                window.queue_brush_previews();
                window.mark_preset_custom();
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
                window.mark_preset_custom();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.tilt_strength_field.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                window.state.borrow_mut().set_tilt_strength(value as f32);
                window.mark_preset_custom();
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.fill_tolerance_field.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let tolerance = (value / 100.0 * 255.0).round().clamp(0.0, 255.0) as u8;
                window.state.borrow_mut().set_fill_tolerance(tolerance);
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
                    window.select_preset_row(index);
                    window.cursor_ring.queue_draw();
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
                window.brush_preview_color.set(color);
                window.queue_brush_previews();
                window.set_status(format!("Color set to {}.", color.to_hex()));
            });
        }
        {
            let weak = Rc::downgrade(self);
            let polygon = self.lasso_polygon.clone();
            self.lasso_freehand.connect_toggled(move |freehand| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                if freehand.is_active() {
                    window
                        .state
                        .borrow_mut()
                        .set_lasso_mode(LassoMode::Freehand);
                    window.syncing_controls.set(true);
                    polygon.set_active(false);
                    window.syncing_controls.set(false);
                    window.request_render();
                } else if !polygon.is_active() {
                    window.syncing_controls.set(true);
                    freehand.set_active(true);
                    window.syncing_controls.set(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let freehand = self.lasso_freehand.clone();
            self.lasso_polygon.connect_toggled(move |polygon| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                if polygon.is_active() {
                    window.state.borrow_mut().set_lasso_mode(LassoMode::Polygon);
                    window.syncing_controls.set(true);
                    freehand.set_active(false);
                    window.syncing_controls.set(false);
                    window.request_render();
                    window.set_status(
                        "Polygon lasso — click vertices; double-click or click the first vertex to close; Esc cancels.",
                    );
                } else if !freehand.is_active() {
                    window.syncing_controls.set(true);
                    polygon.set_active(true);
                    window.syncing_controls.set(false);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.auto_catch_check.connect_toggled(move |check| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                if check.is_active() {
                    window.set_status(
                        "Auto-catch — click a region with Freehand Select (uses Fill tolerance).",
                    );
                } else {
                    window.set_status("Auto-catch off.");
                }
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
        for (button, action) in &self.layer_tool_buttons {
            let weak = Rc::downgrade(self);
            let action = *action;
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.layer_tool_pressed(action);
                }
            });
        }
        for (button, id) in &self.dummy_effect_buttons {
            let weak = Rc::downgrade(self);
            let id = *id;
            button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.set_status(format!(
                        "{} is not available yet — placeholder effect.",
                        dummy_effect_label(id)
                    ));
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.alpha_lock_toggle.connect_toggled(move |toggle| {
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
                    .set_layer_alpha_lock(layer, toggle.is_active());
                if matches!(result, Ok(true)) {
                    window.update_history_buttons();
                    window.update_document_chrome();
                    window.schedule_draft();
                    window.set_status(if toggle.is_active() {
                        "Alpha lock enabled for active layer."
                    } else {
                        "Alpha lock disabled."
                    });
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.clipping_toggle.connect_toggled(move |toggle| {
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
                    .set_layer_clipping(layer, toggle.is_active());
                if matches!(result, Ok(true)) {
                    window.renderer.borrow_mut().invalidate_all();
                    window.request_render();
                    window.update_history_buttons();
                    window.update_document_chrome();
                    window.schedule_draft();
                    window.set_status(if toggle.is_active() {
                        "Clipping mask enabled; layer shows over the layer below."
                    } else {
                        "Clipping mask disabled."
                    });
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.layer_opacity_field.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let opacity = (value / 100.0 * 255.0).round().clamp(0.0, 255.0) as u8;
                let Some(layer) = window.state.borrow().active_layer() else {
                    return;
                };
                let result = window.state.borrow_mut().set_layer_opacity(layer, opacity);
                if matches!(result, Ok(true)) {
                    window.renderer.borrow_mut().invalidate_all();
                    window.request_render();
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
                        window.request_render();
                        window.update_history_buttons();
                        window.update_document_chrome();
                        window.schedule_draft();
                        window.set_status(format!("Blend mode set to {}.", mode.label()));
                    }
                });
        }
        {
            let weak = Rc::downgrade(self);
            self.transform_scale.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let params = window.state.borrow().transform_params();
                if let Some((dx, dy, _scale, angle)) = params {
                    let _ = window.state.borrow_mut().update_transform(
                        dx,
                        dy,
                        (value / 100.0) as f32,
                        angle,
                    );
                    window.renderer.borrow_mut().invalidate_all();
                    window.request_render();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.transform_angle.connect_changed(move |value| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if window.syncing_controls.get() {
                    return;
                }
                let params = window.state.borrow().transform_params();
                if let Some((dx, dy, scale, _angle)) = params {
                    let _ = window
                        .state
                        .borrow_mut()
                        .update_transform(dx, dy, scale, value as f32);
                    window.renderer.borrow_mut().invalidate_all();
                    window.request_render();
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
        for field in [
            &self.effects_controls.brightness,
            &self.effects_controls.contrast,
            &self.effects_controls.saturation,
            &self.effects_controls.hue,
            &self.effects_controls.blur,
        ] {
            let weak = Rc::downgrade(self);
            field.connect_changed(move |_| {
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

    fn queue_brush_previews(&self) {
        for preview in &self.brush_previews {
            preview.queue_draw();
        }
    }

    fn mark_preset_custom(&self) {
        let index = self.selected_preset.get();
        if let Some(index) = index {
            if let Some((_, button)) = self.preset_buttons.get(index) {
                button.remove_css_class("paint-brush-row-selected");
            }
        }
        self.selected_preset.set(None);
    }

    fn select_preset_row(&self, index: usize) {
        for (i, (_, button)) in self.preset_buttons.iter().enumerate() {
            if i == index {
                button.add_css_class("paint-brush-row-selected");
            } else {
                button.remove_css_class("paint-brush-row-selected");
            }
        }
        self.selected_preset.set(Some(index));
    }

    fn layer_tool_pressed(self: &Rc<Self>, action: &str) {
        if self.state.borrow().is_stroking() {
            return;
        }
        let active = self.state.borrow().active_layer();
        match action {
            "add" => self.add_layer_pressed(),
            "delete" => {
                let Some(id) = active else {
                    return;
                };
                let name = self
                    .state
                    .borrow()
                    .document()
                    .layer(id)
                    .map(|layer| layer.name().to_owned())
                    .unwrap_or_default();
                let result = { self.state.borrow_mut().remove_layer(id) };
                match result {
                    Ok(true) => {
                        self.after_layer_tree_changed();
                        self.set_status(format!("Deleted layer {name}."));
                    }
                    Ok(false) => self.set_status("Cannot delete the last layer."),
                    Err(error) => self.set_status(format!("Delete failed: {error}")),
                }
            }
            "duplicate" => {
                let Some(id) = active else {
                    return;
                };
                let result = { self.state.borrow_mut().duplicate_layer(id) };
                match result {
                    Ok(new_id) => {
                        self.after_layer_tree_changed();
                        let name = self
                            .state
                            .borrow()
                            .document()
                            .layer(new_id)
                            .map(|layer| layer.name().to_owned())
                            .unwrap_or_default();
                        self.set_status(format!("Duplicated layer as {name}."));
                    }
                    Err(error) => self.set_status(format!("Duplicate failed: {error}")),
                }
            }
            "merge-down" => {
                let Some(id) = active else {
                    return;
                };
                let result = { self.state.borrow_mut().merge_layer_down(id) };
                match result {
                    Ok(below) => {
                        self.after_layer_tree_changed();
                        let name = self
                            .state
                            .borrow()
                            .document()
                            .layer(below)
                            .map(|layer| layer.name().to_owned())
                            .unwrap_or_default();
                        self.set_status(format!("Merged down into {name}."));
                    }
                    Err(error) => self.set_status(format!("Merge down failed: {error}")),
                }
            }
            "group" => {
                let Some(id) = active else {
                    return;
                };
                let result = { self.state.borrow_mut().group_layer(id) };
                match result {
                    Ok(group) => {
                        self.after_layer_tree_changed();
                        let name = self
                            .state
                            .borrow()
                            .document()
                            .layer(group)
                            .map(|layer| layer.name().to_owned())
                            .unwrap_or_default();
                        self.set_status(format!("Grouped layer in {name}."));
                    }
                    Err(error) => self.set_status(format!("Group failed: {error}")),
                }
            }
            _ => {}
        }
    }

    fn after_layer_tree_changed(self: &Rc<Self>) {
        self.renderer.borrow_mut().invalidate_all();
        self.request_render();
        self.rebuild_layer_list();
        self.update_history_buttons();
        self.update_document_chrome();
        self.schedule_draft();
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

    fn effects_preview_changed(&self) {
        if self.syncing_controls.get() {
            return;
        }
        let effects = self.effects_from_controls();
        *self.effects_preview.borrow_mut() = Some(effects);
        self.renderer.borrow_mut().invalidate_all();
        self.request_render();
        self.set_status("Effect preview — click Apply Effects to keep these parameters.");
    }

    fn cancel_effects_preview(self: &Rc<Self>) {
        if self.effects_preview.borrow_mut().take().is_some() {
            self.renderer.borrow_mut().invalidate_all();
            self.request_render();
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
                    self.request_render();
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
        let result = { self.state.borrow_mut().set_image_effects(effects) };
        match result {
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
            self.request_render();
            self.set_status("Selection cleared.");
        }
    }

    fn copy_selection_pressed(self: &Rc<Self>) {
        match self.state.borrow_mut().copy_selection() {
            Some(clipboard) => self.set_status(format!(
                "Copied selection · {}×{} px.",
                clipboard.width, clipboard.height
            )),
            None => self.set_status("No selection to copy."),
        }
    }

    fn cut_selection_pressed(self: &Rc<Self>) {
        let result = self.state.borrow_mut().cut_selection();
        match result {
            Ok(true) => {
                self.renderer.borrow_mut().invalidate_all();
                self.request_render();
                self.update_history_buttons();
                self.update_document_chrome();
                self.schedule_draft();
                self.update_selection_label();
                self.set_status("Cut selection.");
            }
            Ok(false) => self.set_status("No selection to cut."),
            Err(error) => self.set_status(format!("Cut failed: {error}")),
        }
    }

    fn paste_selection_pressed(self: &Rc<Self>) {
        let result = self.state.borrow_mut().paste_selection();
        match result {
            Ok(true) => {
                self.renderer.borrow_mut().invalidate_all();
                self.request_render();
                self.sync_floating_controls();
                self.set_status(
                    "Pasted floating selection — drag with Move or adjust the transform, then Apply or Esc.",
                );
            }
            Ok(false) => self.set_status("Nothing to paste."),
            Err(error) => self.set_status(format!("Paste failed: {error}")),
        }
    }

    fn duplicate_selection_pressed(self: &Rc<Self>) {
        let result = self.state.borrow_mut().duplicate_selection();
        match result {
            Ok(true) => {
                self.renderer.borrow_mut().invalidate_all();
                self.request_render();
                self.sync_floating_controls();
                self.set_status(
                    "Duplicated selection as a floating selection — drag with Move or adjust the transform, then Apply or Esc.",
                );
            }
            Ok(false) => self.set_status("No selection to duplicate."),
            Err(error) => self.set_status(format!("Duplicate failed: {error}")),
        }
    }

    fn commit_floating_selection_pressed(self: &Rc<Self>) {
        let result = self.state.borrow_mut().commit_floating_selection();
        match result {
            Ok(changed) => {
                self.transform_drag.set(None);
                self.renderer.borrow_mut().invalidate_all();
                self.request_render();
                self.update_history_buttons();
                self.update_document_chrome();
                self.sync_floating_controls();
                if changed {
                    self.schedule_draft();
                    self.set_status("Floating selection committed as one undo step.");
                } else {
                    self.set_status("Floating selection had no changes.");
                }
            }
            Err(error) => self.set_status(format!("Commit failed: {error}")),
        }
    }

    fn cancel_floating_selection_pressed(self: &Rc<Self>) {
        let result = self.state.borrow_mut().cancel_floating_selection();
        self.transform_drag.set(None);
        self.renderer.borrow_mut().invalidate_all();
        self.request_render();
        self.sync_floating_controls();
        match result {
            Ok(true) => self.set_status("Floating selection cancelled."),
            Ok(false) => {}
            Err(error) => self.set_status(format!("Cancel failed: {error}")),
        }
    }

    fn auto_catch_at_widget(&self, x: f64, y: f64) {
        let (doc_x, doc_y) = self.widget_to_doc(x, y);
        let result = self.state.borrow_mut().auto_catch_selection(doc_x, doc_y);
        match result {
            Ok(true) => {
                self.request_render();
                self.update_selection_label();
                self.set_status("Auto-catch selection set — painting and fills stay inside it.");
            }
            Ok(false) => {
                self.request_render();
                self.update_selection_label();
                self.set_status("Auto-catch found no region at that point.");
            }
            Err(error) => self.set_status(format!("Auto-catch failed: {error}")),
        }
    }

    fn handle_selection_click(&self, x: f64, y: f64, n_press: i32) {
        let (doc_x, doc_y) = self.widget_to_doc(x, y);
        let (tool, polygon, auto_catch) = {
            let state = self.state.borrow();
            (
                state.tool(),
                state.lasso_mode() == LassoMode::Polygon,
                self.auto_catch_check.is_active(),
            )
        };
        if tool != Tool::SelectFreehand {
            return;
        }
        if auto_catch {
            self.auto_catch_at_widget(x, y);
            return;
        }
        if !polygon {
            return;
        }
        let closed = if n_press >= 2 {
            self.state
                .borrow_mut()
                .polygon_lasso_double_click(doc_x, doc_y)
        } else {
            self.state
                .borrow_mut()
                .polygon_lasso_click(doc_x, doc_y, false)
        };
        self.request_render();
        self.update_selection_label();
        if closed {
            self.set_status("Polygon selection set — painting and fills stay inside it.");
        } else if self.state.borrow().is_drawing_polygon_lasso() {
            let count = self.state.borrow().polygon_lasso_vertices().len();
            self.set_status(format!(
                "Polygon lasso · {count} vertices — click the first vertex or double-click to close; Esc cancels."
            ));
        }
    }

    fn sync_floating_controls(&self) {
        let (floating, transforming, tool, params) = {
            let state = self.state.borrow();
            (
                state.has_floating_selection(),
                state.is_transforming(),
                state.tool(),
                state.transform_params(),
            )
        };
        if tool == Tool::Move || tool == Tool::Transform {
            self.sync_tool_options(tool);
        }
        if floating {
            self.transform_apply_button.set_sensitive(true);
            self.transform_cancel_button.set_sensitive(true);
            if let Some((_dx, _dy, scale, angle)) = params {
                let previous = self.syncing_controls.replace(true);
                self.transform_scale.set_value(f64::from(scale) * 100.0);
                self.transform_angle.set_value(f64::from(angle));
                self.syncing_controls.set(previous);
            }
        } else if !transforming {
            self.transform_apply_button.set_sensitive(false);
            self.transform_cancel_button.set_sensitive(false);
            self.reset_transform_controls();
        }
        self.update_selection_label();
    }

    fn update_selection_label(&self) {
        let (text, has, floating) = {
            let state = self.state.borrow();
            let floating = state.has_floating_selection();
            let (text, has) = match (state.selection_shape(), state.selection_mask()) {
                (Some(shape), Some(mask)) => {
                    let kind = match shape {
                        SelectionShape::Rect { .. } => "Rect",
                        SelectionShape::Polygon(_) => "Freehand",
                    };
                    (format!("{kind} selection · {} px", mask.count()), true)
                }
                _ => ("No selection".to_owned(), false),
            };
            (text, has, floating)
        };
        self.selection_label.set_label(&text);
        self.floating_label
            .set_label(if floating { "Floating selection" } else { "" });
        self.floating_label.set_visible(floating);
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
        self.layer_opacity_field.set_value(percent);
        self.layer_opacity_field.set_sensitive(paintable);
        self.blend_dropdown.set_selected(blend.to_u8() as u32);
        self.blend_dropdown.set_sensitive(paintable);
        self.alpha_lock_toggle.set_active(alpha_lock);
        self.alpha_lock_toggle.set_sensitive(paintable);
        self.clipping_toggle.set_active(clipping);
        self.clipping_toggle.set_sensitive(paintable);
        self.syncing_controls.set(previous);
    }

    fn options_page_for(tool: Tool, has_floating_selection: bool) -> &'static str {
        match tool {
            Tool::Brush => "ink",
            Tool::Fill => "fill",
            Tool::Gradient => "gradient",
            Tool::SelectRect | Tool::SelectFreehand => "select",
            Tool::Transform => "transform",
            Tool::Move if has_floating_selection => "transform",
            _ => "simple",
        }
    }

    fn sync_tool_options(&self, tool: Tool) {
        let has_floating = self.state.borrow().has_floating_selection();
        self.options_stack
            .set_visible_child_name(Self::options_page_for(tool, has_floating));
    }

    fn wire_extra_buttons(
        self: &Rc<Self>,
        zoom_out_button: &Button,
        zoom_in_button: &Button,
        fit_button: &Button,
        rotate_left_button: &Button,
        rotate_right_button: &Button,
        rotate_reset_button: &Button,
        mirror_button: &Button,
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
            rotate_left_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.rotate_by(-ROTATE_STEP);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            rotate_right_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.rotate_by(ROTATE_STEP);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            rotate_reset_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.set_rotation(0.0);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            mirror_button.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.toggle_mirror();
                }
            });
        }
    }

    fn wire_canvas(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.canvas.connect_realize(move |area| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.init_gl(area);
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.canvas.connect_unrealize(move |area| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.shutdown_gl(area);
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.canvas.connect_render(move |area, _context| {
                let Some(window) = weak.upgrade() else {
                    return Propagation::Proceed;
                };
                if window.render_gl(area) {
                    Propagation::Stop
                } else {
                    Propagation::Proceed
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.overlay.set_draw_func(move |area, cr, width, height| {
                if let Some(window) = weak.upgrade() {
                    window.draw_overlay(area, cr, width, height);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.cursor_ring.set_draw_func(move |area, cr, width, height| {
                if let Some(window) = weak.upgrade() {
                    window.draw_cursor_ring(area, cr, width, height);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let motion = EventControllerMotion::new();
            motion.connect_motion(move |_, x, y| {
                if let Some(window) = weak.upgrade() {
                    window.last_pointer.set((x, y));
                    window.pointer_inside.set(true);
                    // Repaint only the cursor ring layer; the GL canvas does
                    // not need a new frame for cursor motion.
                    window.cursor_ring.queue_draw();
                }
            });
            let weak = Rc::downgrade(self);
            motion.connect_leave(move |_| {
                if let Some(window) = weak.upgrade() {
                    if window.pointer_inside.replace(false) {
                        window.cursor_ring.queue_draw();
                    }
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
        // Click input for polygon lasso vertices and auto-catch.
        {
            let weak = Rc::downgrade(self);
            let click = GestureClick::new();
            click.set_button(gdk::BUTTON_PRIMARY);
            click.connect_pressed(move |gesture, n_press, x, y| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if is_stylus_event(gesture) {
                    return;
                }
                let tool = window.state.borrow().tool();
                if tool != Tool::SelectFreehand {
                    return;
                }
                let polygon = window.state.borrow().lasso_mode() == LassoMode::Polygon;
                let auto_catch = window.auto_catch_check.is_active();
                if polygon || auto_catch {
                    window.canvas.grab_focus();
                    window.handle_selection_click(x, y, n_press);
                }
            });
            self.canvas.add_controller(click);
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
                if gesture
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK)
                {
                    window.begin_nav_gesture(x, y);
                    return;
                }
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
                if window.nav_gesture.get().is_some() {
                    window.update_nav_gesture(dx, dy);
                    return;
                }
                if let Some(base) = window.pan_drag.get() {
                    let view = base.view.pan_by(dx, dy);
                    window.view.set(view);
                    window.fit_mode.set(false);
                    window.request_render();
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
                if window.nav_gesture.take().is_some() {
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
            drag.connect_drag_begin(move |gesture, x, y| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if gesture.current_event_state().contains(gdk::ModifierType::CONTROL_MASK) {
                    window.begin_nav_gesture(x, y);
                    return;
                }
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
                if window.nav_gesture.get().is_some() {
                    window.update_nav_gesture(dx, dy);
                    return;
                }
                if let Some(base) = window.pan_drag.get() {
                    let view = base.view.pan_by(dx, dy);
                    window.view.set(view);
                    window.fit_mode.set(false);
                    window.request_render();
                }
            });
            let weak = Rc::downgrade(self);
            drag.connect_drag_end(move |_, _, _| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.nav_gesture.set(None);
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
                window.last_pointer.set((x, y));
                window.pointer_inside.set(true);
                window.cursor_ring.queue_draw();
                let tool = window.state.borrow().tool();
                if tool == Tool::Pan {
                    return;
                }
                let (pressure, tilt_x, tilt_y) = stylus_input(gesture);
                let eraser_tip = stylus_is_eraser(gesture);
                if eraser_tip != window.eraser_tip_active.get() {
                    window.eraser_tip_active.set(eraser_tip);
                    window.sync_cursor_mode();
                }
                if gesture.current_event_state().contains(gdk::ModifierType::CONTROL_MASK)
                    && tool == Tool::Brush
                {
                    window.begin_nav_gesture(x, y);
                    window.stylus_nav.set(true);
                    return;
                }
                if tool == Tool::Brush {
                    let override_mode = window.effective_stroke_mode(eraser_tip);
                    window.stroke_mode_override.set(override_mode);
                    let started = window.begin_stroke_with_tilt(
                        x,
                        y,
                        pressure,
                        tilt_x,
                        tilt_y,
                        Instant::now(),
                    );
                    window.stylus_stroke.set(started);
                } else if tool == Tool::SelectFreehand
                    && (window.state.borrow().lasso_mode() == LassoMode::Polygon
                        || window.auto_catch_check.is_active())
                {
                    window.handle_selection_click(x, y, 1);
                } else {
                    window.handle_touch_begin(x, y, pressure, Instant::now());
                }
            });
            let weak = Rc::downgrade(self);
            stylus.connect_motion(move |gesture, x, y| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                window.last_pointer.set((x, y));
                window.cursor_ring.queue_draw();
                if window.stylus_nav.get() {
                    let (wx, wy) = window.window_pointer.get();
                    let _ = (wx, wy);
                    let (sx, sy) = window
                        .nav_gesture
                        .get()
                        .map(|g| (g.start_x, g.start_y))
                        .unwrap_or((x, y));
                    window.update_nav_gesture(x - sx, y - sy);
                    return;
                }
                let (pressure, tilt_x, tilt_y) = stylus_input(gesture);
                let eraser_tip = stylus_is_eraser(gesture);
                if eraser_tip != window.eraser_tip_active.get() {
                    window.eraser_tip_active.set(eraser_tip);
                    window.sync_cursor_mode();
                }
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
                if window.stylus_nav.replace(false) {
                    window.nav_gesture.set(None);
                    return;
                }
                let (pressure, tilt_x, tilt_y) = stylus_input(gesture);
                if window.stylus_stroke.replace(false) {
                    window.stroke_mode_override.set(None);
                    window.finish_stroke_with_tilt(x, y, pressure, tilt_x, tilt_y, Instant::now());
                } else {
                    window.handle_touch_end(x, y, pressure, Instant::now());
                }
                if window.eraser_tip_active.replace(false) {
                    window.sync_cursor_mode();
                }
            });
            let weak = Rc::downgrade(self);
            stylus.connect_cancel(move |gesture, _sequence| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let _ = gesture;
                window.stylus_nav.set(false);
                window.nav_gesture.set(None);
                window.eraser_tip_active.set(false);
                window.sync_cursor_mode();
                if window.stylus_stroke.replace(false) {
                    window.stroke_mode_override.set(None);
                    window.cancel_active_stroke();
                }
            });
            self.canvas.add_controller(stylus);
        }
        // Pen barrel buttons and eraser-tip override via raw button events.
        // Button 3 (barrel) pans, or rotates with Ctrl; button 2 (second barrel
        // or eraser button) toggles/erases according to the pen-button setting.
        {
            let weak = Rc::downgrade(self);
            let legacy = EventControllerLegacy::new();
            legacy.set_propagation_phase(gtk::PropagationPhase::Capture);
            legacy.connect_event(move |_, event| {
                let Some(window) = weak.upgrade() else {
                    return Propagation::Proceed;
                };
                let event_type = event.event_type();
                let is_press = event_type == gdk::EventType::ButtonPress;
                let is_release = event_type == gdk::EventType::ButtonRelease;
                if event_type == gdk::EventType::MotionNotify && window.pan_button_active.get() {
                    if let Some((wx, wy)) = event.position() {
                        let bounds = window.canvas.compute_bounds(window.window.window());
                        if let Some(bounds) = bounds {
                            let cx = wx - f64::from(bounds.x());
                            let cy = wy - f64::from(bounds.y());
                            if let Some(base) = window.pan_drag.get() {
                                let last = window.last_pointer.replace((cx, cy));
                                let dx = cx - last.0;
                                let dy = cy - last.1;
                                let view = base.view.pan_by(dx, dy);
                                window.view.set(view);
                                window.fit_mode.set(false);
                                window.request_render();
                            }
                        }
                    }
                    return Propagation::Stop;
                }
                if !is_press && !is_release {
                    return Propagation::Proceed;
                }
                let Some(button_event) = event.downcast_ref::<gdk::ButtonEvent>() else {
                    return Propagation::Proceed;
                };
                let button = button_event.button();
                let is_pen = event
                    .device()
                    .is_some_and(|device| device.source() == gdk::InputSource::Pen);
                if !is_pen {
                    return Propagation::Proceed;
                }
                let (wx, wy) = event.position().unwrap_or((0.0, 0.0));
                let canvas_bounds = window
                    .canvas
                    .compute_bounds(window.window.window())
                    .map(|bounds| {
                        let bx = f64::from(bounds.x());
                        let by = f64::from(bounds.y());
                        let bw = f64::from(bounds.width());
                        let bh = f64::from(bounds.height());
                        let cx = wx - bx;
                        let cy = wy - by;
                        (cx, cy, cx >= 0.0 && cy >= 0.0 && cx <= bw && cy <= bh)
                    });
                let Some((cx, cy, inside)) = canvas_bounds else {
                    return Propagation::Proceed;
                };
                if !inside {
                    return Propagation::Proceed;
                }
                let control = event
                    .modifier_state()
                    .contains(gdk::ModifierType::CONTROL_MASK);
                match button {
                    2 => {
                        // Second barrel / eraser button: hold-to-erase by
                        // default, toggle per press when configured.
                        if window.state.borrow().pen_button_hold() {
                            if is_press && !window.pen_button_eraser.get() {
                                window.pen_button_eraser.set(true);
                                window.sync_cursor_mode();
                            } else if is_release && window.pen_button_eraser.get() {
                                window.pen_button_eraser.set(false);
                                window.sync_cursor_mode();
                            }
                        } else if is_press {
                            window.toggle_brush_mode();
                        }
                        Propagation::Stop
                    }
                    3 => {
                        if is_press {
                            if control {
                                window.begin_nav_gesture(cx, cy);
                            } else if !window.state.borrow().is_stroking() {
                                let view = window.current_view();
                                window.pan_drag.set(Some(PanBase { view }));
                                window.fit_mode.set(false);
                                window.view.set(view);
                                window.last_pointer.set((cx, cy));
                                window.canvas.set_cursor_from_name(Some("grabbing"));
                                window.pan_button_active.set(true);
                            }
                        } else if is_release {
                            window.nav_gesture.set(None);
                            if window.pan_button_active.replace(false) {
                                window.pan_drag.set(None);
                                let tool = window.state.borrow().tool();
                                window.canvas.set_cursor_from_name(Some(tool_cursor(tool)));
                            }
                        }
                        Propagation::Stop
                    }
                    _ => Propagation::Proceed,
                }
            });
            self.canvas.add_controller(legacy);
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
                window.request_render();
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
                let focus_is_text = gtk::prelude::GtkWindowExt::focus(window.window.window())
                    .is_some_and(|widget| widget.is::<Entry>() || widget.is::<gtk::Text>());
                if !focus_is_text {
                    match keyval {
                        gdk::Key::_4 | gdk::Key::KP_4 => {
                            window.rotate_by(-ROTATE_STEP);
                            return Propagation::Stop;
                        }
                        gdk::Key::_6 | gdk::Key::KP_6 => {
                            window.rotate_by(ROTATE_STEP);
                            return Propagation::Stop;
                        }
                        gdk::Key::_5 | gdk::Key::KP_5 => {
                            window.set_rotation(0.0);
                            return Propagation::Stop;
                        }
                        gdk::Key::m | gdk::Key::M => {
                            window.toggle_mirror();
                            return Propagation::Stop;
                        }
                        gdk::Key::x | gdk::Key::X => {
                            window.toggle_brush_mode();
                            return Propagation::Stop;
                        }
                        gdk::Key::Return | gdk::Key::KP_Enter => {
                            if window.state.borrow().is_drawing_polygon_lasso() {
                                let closed = window.state.borrow_mut().polygon_lasso_enter();
                                window.request_render();
                                window.update_selection_label();
                                if closed {
                                    window.set_status(
                                        "Polygon selection set — painting and fills stay inside it.",
                                    );
                                } else {
                                    window.set_status("Polygon lasso needs at least three vertices.");
                                }
                                return Propagation::Stop;
                            }
                            if window.state.borrow().has_floating_selection() {
                                window.commit_floating_selection_pressed();
                                return Propagation::Stop;
                            }
                        }
                        _ => {}
                    }
                }
                if keyval != gdk::Key::Escape {
                    return Propagation::Proceed;
                }
                if window.state.borrow().is_stroking() {
                    window.cancel_active_stroke();
                    Propagation::Stop
                } else if window.state.borrow().is_drawing_polygon_lasso() {
                    if window.state.borrow_mut().polygon_lasso_escape() {
                        window.request_render();
                        window.set_status("Polygon lasso cancelled.");
                    }
                    Propagation::Stop
                } else if window.selection_drag.borrow_mut().take().is_some() {
                    window.request_render();
                    Propagation::Stop
                } else if window.gradient_drag.take().is_some() {
                    window.request_render();
                    Propagation::Stop
                } else if window.state.borrow().has_floating_selection() {
                    window.cancel_floating_selection_pressed();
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
            ("brush-mode-toggle", Box::new(|w| w.toggle_brush_mode())),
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
            ("tool-move", Box::new(|w| w.set_tool(Tool::Move))),
            ("tool-pan", Box::new(|w| w.set_tool(Tool::Pan))),
            ("zoom-in", Box::new(|w| w.zoom_by(ZOOM_STEP))),
            ("zoom-out", Box::new(|w| w.zoom_by(1.0 / ZOOM_STEP))),
            ("fit", Box::new(|w| w.fit_view())),
            ("rotate-left", Box::new(|w| w.rotate_by(-ROTATE_STEP))),
            ("rotate-right", Box::new(|w| w.rotate_by(ROTATE_STEP))),
            ("rotate-reset", Box::new(|w| w.set_rotation(0.0))),
            ("mirror", Box::new(|w| w.toggle_mirror())),
            ("add-layer", Box::new(|w| w.add_layer_pressed())),
            ("effects-apply", Box::new(|w| w.apply_effects_pressed())),
            ("effects-cancel", Box::new(|w| w.cancel_effects_preview())),
            ("selection-clear", Box::new(|w| w.clear_selection_pressed())),
            ("selection-copy", Box::new(|w| w.copy_selection_pressed())),
            ("selection-cut", Box::new(|w| w.cut_selection_pressed())),
            ("selection-paste", Box::new(|w| w.paste_selection_pressed())),
            (
                "selection-duplicate",
                Box::new(|w| w.duplicate_selection_pressed()),
            ),
            (
                "floating-commit",
                Box::new(|w| w.commit_floating_selection_pressed()),
            ),
            (
                "floating-cancel",
                Box::new(|w| w.cancel_floating_selection_pressed()),
            ),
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
            ("win.brush-mode-toggle", vec!["x"]),
            ("win.tool-fill", vec!["f"]),
            ("win.tool-eyedropper", vec!["i"]),
            ("win.tool-select-rect", vec!["m"]),
            ("win.tool-select-freehand", vec!["l"]),
            ("win.tool-gradient", vec!["g"]),
            ("win.tool-transform", vec!["t"]),
            ("win.tool-move", vec!["v"]),
            ("win.tool-pan", vec!["h"]),
            ("win.selection-copy", vec!["<Control>c"]),
            ("win.selection-cut", vec!["<Control>x"]),
            ("win.selection-paste", vec!["<Control>v"]),
            ("win.selection-duplicate", vec!["<Control>d"]),
            ("win.floating-commit", vec!["Return", "KP_Enter"]),
            ("win.floating-cancel", vec!["Escape"]),
            ("win.zoom-in", vec!["plus", "equal"]),
            ("win.zoom-out", vec!["minus"]),
            ("win.fit", vec!["0"]),
            ("win.rotate-left", vec!["4", "KP_4"]),
            ("win.rotate-right", vec!["6", "KP_6"]),
            ("win.rotate-reset", vec!["5", "KP_5"]),
            ("win.mirror", vec!["m"]),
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
        let state = self.state.borrow();
        let doc_w = f64::from(state.document().width());
        let doc_h = f64::from(state.document().height());
        let rotation = self.rotation.get();
        let mirror = self.mirror.get();
        if self.fit_mode.get() {
            let view = ViewTransform::fit(
                f64::from(self.canvas.width().max(1)),
                f64::from(self.canvas.height().max(1)),
                doc_w,
                doc_h,
            )
            .with_rotation(rotation)
            .with_mirror(mirror);
            self.view.set(view);
            view
        } else {
            self.view
                .get()
                .with_doc_size(doc_w, doc_h)
                .with_rotation(rotation)
                .with_mirror(mirror)
        }
    }

    fn pointer_on_canvas(&self) -> Option<(f64, f64)> {
        let (x, y) = self.last_pointer.get();
        let width = f64::from(self.canvas.width().max(1));
        let height = f64::from(self.canvas.height().max(1));
        if x >= 0.0 && y >= 0.0 && x <= width && y <= height && (x > 0.0 || y > 0.0) {
            Some((x, y))
        } else {
            None
        }
    }

    /// Effective mode for a stroke: explicit override (pen eraser tip/button)
    /// wins over the brush's current paint/erase mode.
    fn effective_stroke_mode(&self, eraser_tip: bool) -> Option<BrushMode> {
        if eraser_tip || self.pen_button_eraser.get() {
            Some(BrushMode::Erase)
        } else {
            None
        }
    }

    fn toggle_brush_mode(self: &Rc<Self>) {
        if self.state.borrow().is_stroking() {
            return;
        }
        let mode = self.state.borrow_mut().toggle_brush_mode();
        self.sync_cursor_mode();
        self.set_status(format!("Brush mode: {}.", mode.label()));
    }

    /// Reflects the effective mode (paint/erase incl. pen override) in the
    /// mode button, tool label and cursor ring.
    fn sync_cursor_mode(&self) {
        let erasing = self.eraser_tip_active.get()
            || self.pen_button_eraser.get()
            || self.state.borrow().brush_mode() == BrushMode::Erase;
        let label = if erasing { "Erase" } else { "Paint" };
        if self.mode_button.label().as_deref() != Some(label) {
            self.mode_button.set_label(label);
        }
        self.mode_button
            .set_tooltip_text(Some(if erasing {
                "Brush mode: erase (X or pen button to switch)"
            } else {
                "Brush mode: paint (X or pen button to switch)"
            }));
        self.cursor_ring.queue_draw();
    }

    fn begin_nav_gesture(self: &Rc<Self>, x: f64, y: f64) {
        if self.state.borrow().is_stroking() {
            return;
        }
        let view = self.current_view();
        let width = f64::from(self.canvas.width().max(1));
        let height = f64::from(self.canvas.height().max(1));
        let anchor_x = if x > 0.0 && x < width { x } else { width / 2.0 };
        let anchor_y = if y > 0.0 && y < height { y } else { height / 2.0 };
        self.nav_gesture.set(Some(NavGesture {
            start_x: x,
            start_y: y,
            anchor_x,
            anchor_y,
            base_view: view,
        }));
        self.fit_mode.set(false);
        self.canvas.set_cursor_from_name(Some("move"));
    }

    /// Applies the nav gesture for a total drag offset from its start. A
    /// dominant vertical drag zooms around the anchor; a dominant horizontal
    /// drag rotates the view around its center.
    fn update_nav_gesture(self: &Rc<Self>, dx: f64, dy: f64) {
        let Some(gesture) = self.nav_gesture.get() else {
            return;
        };
        if dx.abs() >= dy.abs() {
            let rotation = gesture.base_view.rotation + dx * NAV_ROTATE_PER_PX;
            self.rotation.set(delima_paint::view::wrap_angle(rotation));
            self.update_rotation_label();
            self.view.set(
                gesture
                    .base_view
                    .with_rotation(self.rotation.get())
                    .with_mirror(self.mirror.get()),
            );
        } else {
            let factor = (-dy / NAV_ZOOM_SCALE).exp();
            let zoomed = gesture
                .base_view
                .zoom_at(gesture.anchor_x, gesture.anchor_y, factor);
            self.view.set(zoomed);
        }
        self.resample_held_stroke();
        self.request_render();
    }

    /// Draws the brush/eraser size ring on its own layer so it follows the
    /// pointer at input rate without waiting for a canvas frame.
    fn draw_cursor_ring(
        &self,
        _area: &DrawingArea,
        cr: &cairo::Context,
        width: i32,
        height: i32,
    ) {
        if !self.pointer_inside.get() {
            return;
        }
        let tool = self.state.borrow().tool();
        if tool != Tool::Brush || self.pan_drag.get().is_some() {
            return;
        }
        let (x, y) = self.last_pointer.get();
        if x < 0.0 || y < 0.0 || x > f64::from(width) || y > f64::from(height) {
            return;
        }
        let view = self.current_view();
        let radius = f64::from(self.state.borrow().brush_size()) * 0.5 * view.scale;
        let radius = radius.max(1.0);
        let erasing = self.eraser_tip_active.get()
            || self.pen_button_eraser.get()
            || self.state.borrow().brush_mode() == BrushMode::Erase;
        cr.save().ok();
        cr.set_line_width(1.5);
        if erasing {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.85);
        } else {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.75);
        }
        cr.arc(x, y, radius, 0.0, std::f64::consts::TAU);
        let _ = cr.stroke();
        cr.set_line_width(1.0);
        if erasing {
            cr.set_source_rgba(0.85, 0.25, 0.35, 0.85);
        } else {
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.65);
        }
        cr.arc(x, y, (radius - 1.5).max(0.5), 0.0, std::f64::consts::TAU);
        let _ = cr.stroke();
        cr.restore().ok();
    }

    /// Sets the view rotation (radians). While a stroke is active the held
    /// pointer is re-sampled at its new document position, so turning the view
    /// with a stationary stylus traces a circle.
    fn set_rotation(self: &Rc<Self>, radians: f64) {
        let rotation = delima_paint::view::wrap_angle(radians);
        if (self.rotation.get() - rotation).abs() < 1.0e-9 {
            return;
        }
        self.rotation.set(rotation);
        self.update_rotation_label();
        self.resample_held_stroke();
        self.request_render();
    }

    fn rotate_by(self: &Rc<Self>, delta: f64) {
        self.set_rotation(self.rotation.get() + delta);
    }

    fn toggle_mirror(self: &Rc<Self>) {
        self.mirror.set(!self.mirror.get());
        self.resample_held_stroke();
        self.request_render();
        self.set_status(if self.mirror.get() {
            "View mirrored horizontally."
        } else {
            "View mirror off."
        });
    }

    fn update_rotation_label(&self) {
        let degrees = self.rotation.get().to_degrees().round() as i32;
        let text = if degrees == 0 {
            "0°".to_string()
        } else {
            format!("{degrees}°")
        };
        if self.rotation_label.text() != text {
            self.rotation_label.set_label(&text);
        }
    }

    fn resample_held_stroke(self: &Rc<Self>) {
        if !self.state.borrow().is_stroking() {
            return;
        }
        let Some((x, y)) = self.pointer_on_canvas() else {
            return;
        };
        let (pressure, tilt_x, tilt_y) = self.last_pressure.get();
        self.continue_stroke_with_tilt(x, y, pressure, tilt_x, tilt_y, Instant::now());
    }

    fn fit_view(self: &Rc<Self>) {
        self.fit_mode.set(true);
        let view = self.current_view();
        self.view.set(view);
        self.request_render();
        self.set_status("Canvas fitted to window.");
    }

    fn zoom_by(self: &Rc<Self>, factor: f64) {
        let view = self.current_view();
        let width = f64::from(self.canvas.width().max(1));
        let height = f64::from(self.canvas.height().max(1));
        let zoomed = view.zoom_at(width / 2.0, height / 2.0, factor);
        self.fit_mode.set(false);
        self.view.set(zoomed);
        self.request_render();
    }

    fn set_tool(self: &Rc<Self>, tool: Tool) {
        if self.state.borrow().is_stroking() {
            self.cancel_active_stroke();
        }
        let was_transforming = self.state.borrow().is_transforming();
        let was_floating = self.state.borrow().has_floating_selection();
        self.state.borrow_mut().set_tool(tool);
        if was_transforming && !was_floating && tool != Tool::Transform {
            self.renderer.borrow_mut().invalidate_all();
            self.request_render();
            self.transform_apply_button.set_sensitive(false);
            self.transform_cancel_button.set_sensitive(false);
        }
        if self.tool_rail.selected().as_deref() != Some(tool.id()) {
            self.tool_rail.select(tool.id());
        }
        self.sync_tool_options(tool);
        self.sync_floating_controls();
        self.canvas.set_cursor_from_name(Some(tool_cursor(tool)));
        self.sync_cursor_mode();
        self.sync_cursor_mode();
        let hint = match tool {
            Tool::Brush => {
                if self.state.borrow().brush_mode() == BrushMode::Erase {
                    "Brush (erase) — drag to erase; X or the pen button switches paint/erase."
                } else {
                    "Brush — drag to paint; X or the pen button switches paint/erase."
                }
            }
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
            Tool::Move => {
                "Move — drag the layer; with a floating selection, drag it and Apply or Cancel."
            }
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
            lasso_mode,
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
                state.lasso_mode(),
                state.tool(),
                state.image_effects(),
            )
        };
        let previous = self.syncing_controls.replace(true);
        self.color_picker.set_color(color);
        self.color_button.set_color(color);
        self.color_palette.set_color(color);
        self.size_field.set_value(size);
        self.opacity_field.set_value(opacity);
        self.stabilizer_field.set_value(stabilizer);
        self.stabilization_dropdown.set_selected(
            StabilizationMode::ALL
                .iter()
                .position(|mode| *mode == stabilization)
                .unwrap_or(0) as u32,
        );
        self.hardness_field.set_value(hardness);
        self.flow_field.set_value(flow);
        self.pressure_curve_field.set_value(pressure_curve);
        self.tilt_check.set_active(tilt_enabled);
        self.tilt_strength_field.set_value(tilt_strength);
        self.fill_tolerance_field.set_value(tolerance);
        self.fill_ref_active
            .set_active(matches!(reference, FillReference::ActiveLayer));
        self.fill_ref_visible
            .set_active(matches!(reference, FillReference::VisibleLayers));
        self.gradient_linear
            .set_active(matches!(gradient_mode, GradientMode::Linear));
        self.gradient_radial
            .set_active(matches!(gradient_mode, GradientMode::Radial));
        self.lasso_freehand
            .set_active(matches!(lasso_mode, LassoMode::Freehand));
        self.lasso_polygon
            .set_active(matches!(lasso_mode, LassoMode::Polygon));
        self.sync_tool_options(tool);
        self.canvas.set_cursor_from_name(Some(tool_cursor(tool)));
        self.sync_cursor_mode();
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
        self.pen_hold_check
            .set_active(self.state.borrow().pen_button_hold());
        self.syncing_controls.set(previous);
        if self.tool_rail.selected().as_deref() != Some(tool.id()) {
            self.tool_rail.select(tool.id());
        }
        self.sync_layer_controls();
        self.update_selection_label();
        self.brush_preview_color.set(color);
        self.queue_brush_previews();
    }

    fn rebuild_layer_list(self: &Rc<Self>) {
        self.sync_layer_controls();
        self.layer_rows.borrow_mut().clear();
        // Flattened top-down view: (id, name, visible, is_paint, active, depth).
        let rows: Vec<(LayerId, String, bool, bool, bool, usize)> = {
            let state = self.state.borrow();
            let document = state.document();
            let active = state.active_layer();
            let mut out = Vec::new();
            fn walk(
                document: &Document,
                id: LayerId,
                depth: usize,
                active: Option<LayerId>,
                out: &mut Vec<(LayerId, String, bool, bool, bool, usize)>,
            ) {
                let Some(layer) = document.layer(id) else {
                    return;
                };
                out.push((
                    id,
                    layer.name().to_owned(),
                    layer.visible(),
                    layer.is_paint(),
                    active == Some(id),
                    depth,
                ));
                if let Some(children) = layer.children() {
                    for &child in children {
                        walk(document, child, depth + 1, active, out);
                    }
                }
            }
            for root in document.root_layers() {
                walk(document, *root, 0, active, &mut out);
            }
            out
        };
        while let Some(child) = self.layer_list.first_child() {
            self.layer_list.remove(&child);
        }
        for (id, name, visible, is_paint, active, depth) in rows {
            let row = GtkBox::new(Orientation::Horizontal, 2);
            row.add_css_class("paint-layer-row");
            row.set_margin_start((depth * 12) as i32);
            if active {
                row.add_css_class("tupai-selected");
            }
            let handle = Image::from_icon_name("list-drag-handle-symbolic");
            handle.add_css_class("paint-layer-handle");
            handle.set_can_target(true);
            handle.set_cursor_from_name(Some("grab"));
            handle.set_tooltip_text(Some("Drag to reorder; drop on a group to move inside it"));
            row.append(&handle);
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
            let type_icon = Image::from_icon_name(if is_paint {
                "document-edit-symbolic"
            } else {
                "folder-symbolic"
            });
            type_icon.add_css_class("paint-layer-type-icon");
            let select_button = Button::with_label(&name);
            select_button.add_css_class("paint-layer-select");
            select_button.add_css_class(style::FLAT);
            select_button.set_hexpand(true);
            select_button.set_halign(Align::Fill);
            if !is_paint {
                select_button.set_tooltip_text(Some("Group layer"));
            }
            row.append(&visibility_button);
            row.append(&type_icon);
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
            // Dragging the handle starts a pointer-driven reorder. Motion and
            // release are tracked by a window-level controller (see
            // `wire_layer_drag`) because the pointer leaves the small handle
            // as soon as the drag starts.
            {
                let weak = Rc::downgrade(self);
                let drag_row = row.clone();
                let legacy = EventControllerLegacy::new();
                legacy.set_propagation_phase(gtk::PropagationPhase::Capture);
                legacy.connect_event(move |_, event| {
                    if event.event_type() != gdk::EventType::ButtonPress {
                        return Propagation::Proceed;
                    }
                    if !event
                        .downcast_ref::<gdk::ButtonEvent>()
                        .is_some_and(|button| button.button() == gdk::BUTTON_PRIMARY)
                    {
                        return Propagation::Proceed;
                    }
                    let Some(window) = weak.upgrade() else {
                        return Propagation::Proceed;
                    };
                    let Some(list_bounds) = window
                        .layer_list
                        .compute_bounds(window.window.window())
                    else {
                        return Propagation::Proceed;
                    };
                    let Some((_wx, wy)) = event.position() else {
                        return Propagation::Proceed;
                    };
                    let list_y = wy - f64::from(list_bounds.y());
                    window.layer_drag.set(Some(LayerDrag {
                        source: id,
                        start_list_y: list_y,
                    }));
                    drag_row.add_css_class("paint-layer-dragging");
                    Propagation::Stop
                });
                handle.add_controller(legacy);
            }
            self.layer_rows
                .borrow_mut()
                .push((id, row.clone(), handle.clone(), !is_paint));
        }
    }

    /// Window-level capture controller for an active layer reorder: tracks
    /// the pointer until release and applies the drop.
    fn wire_layer_drag(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let legacy = EventControllerLegacy::new();
        legacy.set_propagation_phase(gtk::PropagationPhase::Capture);
        legacy.connect_event(move |_, event| {
            let Some(window) = weak.upgrade() else {
                return Propagation::Proceed;
            };
            let Some(drag) = window.layer_drag.get() else {
                return Propagation::Proceed;
            };
            match event.event_type() {
                gdk::EventType::MotionNotify => {
                    let Some(list_y) = layer_drag_list_y(&window, event) else {
                        return Propagation::Stop;
                    };
                    window.update_layer_drag_target(drag.source, list_y);
                    Propagation::Stop
                }
                gdk::EventType::ButtonRelease => {
                    let list_y = layer_drag_list_y(&window, event).unwrap_or(drag.start_list_y);
                    window.layer_drag.set(None);
                    for (_, row, _, _) in window.layer_rows.borrow().iter() {
                        row.remove_css_class("paint-layer-dragging");
                        row.remove_css_class("paint-layer-drop-target");
                    }
                    window.finish_layer_drag(drag.source, list_y);
                    Propagation::Stop
                }
                _ => Propagation::Proceed,
            }
        });
        self.window.window().add_controller(legacy);
    }

    /// Finds the row under `pointer_y` (list coordinates) and marks it as the
    /// drop target.
    fn update_layer_drag_target(self: &Rc<Self>, source: LayerId, pointer_y: f64) {
        let target = self.layer_row_at(source, pointer_y).map(|(id, _)| id);
        for (id, row, _, _) in self.layer_rows.borrow().iter() {
            if Some(*id) == target {
                row.add_css_class("paint-layer-drop-target");
            } else {
                row.remove_css_class("paint-layer-drop-target");
            }
        }
    }

    /// The row under `pointer_y` (list coordinates), excluding `source`,
    /// plus whether the pointer is in its lower half. Pointer positions above
    /// the first row or below the last clamp to the ends of the list so a
    /// drop just outside the rows still reorders.
    fn layer_row_at(&self, source: LayerId, pointer_y: f64) -> Option<(LayerId, bool)> {
        let mut candidates: Vec<(LayerId, f64, f64)> = Vec::new();
        for (id, row, _, _) in self.layer_rows.borrow().iter() {
            if *id == source {
                continue;
            }
            let Some(bounds) = row.compute_bounds(&self.layer_list) else {
                continue;
            };
            let top = f64::from(bounds.y());
            let bottom = top + f64::from(bounds.height());
            if pointer_y >= top && pointer_y <= bottom {
                return Some((*id, pointer_y > top + (bottom - top) / 2.0));
            }
            candidates.push((*id, top, bottom));
        }
        let first = candidates.iter().min_by(|a, b| a.1.total_cmp(&b.1))?;
        let last = candidates.iter().max_by(|a, b| a.2.total_cmp(&b.2))?;
        if pointer_y < first.1 {
            Some((first.0, false))
        } else if pointer_y > last.2 {
            Some((last.0, true))
        } else {
            None
        }
    }

    /// Applies the drop for `source` at `pointer_y` (list coordinates).
    fn finish_layer_drag(self: &Rc<Self>, source: LayerId, pointer_y: f64) {
        let Some((target_id, after)) = self.layer_row_at(source, pointer_y) else {
            return;
        };
        let is_group = self
            .state
            .borrow()
            .document()
            .layer(target_id)
            .is_some_and(|layer| layer.is_group());
        let result = if is_group {
            self.state
                .borrow_mut()
                .move_layer_into_group(source, target_id)
        } else {
            self.state
                .borrow_mut()
                .move_layer_relative(source, target_id, after)
        };
        match result {
            Ok(true) => {
                self.after_layer_tree_changed();
                self.set_status("Layer order updated.");
            }
            Ok(false) => {}
            Err(error) => self.set_status(format!("Layer move failed: {error}")),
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
                self.request_render();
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
                self.request_render();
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
            self.request_render();
        }
        let result = self.state.borrow_mut().undo();
        match result {
            Ok(()) => {
                self.renderer.borrow_mut().invalidate_all();
                self.request_render();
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
            self.request_render();
        }
        let result = self.state.borrow_mut().redo();
        match result {
            Ok(()) => {
                self.renderer.borrow_mut().invalidate_all();
                self.request_render();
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
        self.last_pressure.set((pressure, tilt_x, tilt_y));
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
        let override_mode = self
            .stroke_mode_override
            .get()
            .or_else(|| {
                if self.eraser_tip_active.get() || self.pen_button_eraser.get() {
                    Some(BrushMode::Erase)
                } else {
                    None
                }
            });
        let result = self.state.borrow_mut().pointer_down_with_tilt_mode(
            doc_x as f32,
            doc_y as f32,
            pressure,
            tilt_x,
            tilt_y,
            override_mode,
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
        self.last_pressure.set((pressure, tilt_x, tilt_y));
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
        self.last_pressure.set((pressure, tilt_x, tilt_y));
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
                if self.state.borrow().has_floating_selection() {
                    self.sync_floating_controls();
                }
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
                    let mode = if self.state.borrow().brush_mode() == BrushMode::Erase {
                        "Erase"
                    } else {
                        "Paint"
                    };
                    self.set_status(format!(
                        "{mode} stroke on {layer_name} · {dabs} dabs · {} dirty tiles.",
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
            Tool::Brush => {
                let started = self.begin_stroke(x, y, pressure, input_at);
                self.mouse_stroke.set(started);
            }
            Tool::Fill => self.fill_at_widget(x, y, input_at),
            Tool::Eyedropper => {
                self.eyedropper_active.set(true);
                self.pick_color_at_widget(x, y);
            }
            Tool::SelectRect | Tool::SelectFreehand => {
                let skip_drag = tool == Tool::SelectFreehand
                    && (self.state.borrow().lasso_mode() == LassoMode::Polygon
                        || self.auto_catch_check.is_active());
                if skip_drag {
                    return;
                }
                let (dx, dy) = self.widget_to_doc(x, y);
                let freehand = tool == Tool::SelectFreehand;
                *self.selection_drag.borrow_mut() = Some(SelectionDrag {
                    freehand,
                    start: (f64::from(dx), f64::from(dy)),
                    current: (f64::from(dx), f64::from(dy)),
                    points: vec![(dx, dy)],
                });
                self.request_render();
            }
            Tool::Gradient => {
                let (dx, dy) = self.widget_to_doc(x, y);
                self.gradient_drag.set(Some(GradientDrag {
                    start: (dx, dy),
                    end: (dx, dy),
                }));
                self.request_render();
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
            Tool::Move => {
                let started = self.begin_stroke(x, y, pressure, input_at);
                self.mouse_stroke.set(started);
                if started {
                    let floating = self.state.borrow().has_floating_selection();
                    self.set_status(if floating {
                        "Move — dragging floating selection; Apply to commit or Esc to cancel."
                    } else {
                        "Move — dragging layer pixels."
                    });
                }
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
            self.request_render();
        }
        if let Some(mut drag) = self.gradient_drag.get() {
            drag.end = (doc_x, doc_y);
            self.gradient_drag.set(Some(drag));
            self.request_render();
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
            self.request_render();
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
            self.request_render();
            self.gradient_at_widget(drag.start, drag.end, input_at);
            return;
        }
        if self.transform_drag.take().is_some() {
            self.request_render();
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
        self.request_render();
    }

    fn reset_transform_controls(&self) {
        let previous = self.syncing_controls.replace(true);
        self.transform_scale.set_value(100.0);
        self.transform_angle.set_value(0.0);
        self.syncing_controls.set(previous);
    }

    fn apply_transform_pressed(self: &Rc<Self>) {
        let was_floating = self.state.borrow().has_floating_selection();
        let result = self.state.borrow_mut().apply_transform();
        match result {
            Ok(changed) => {
                self.transform_drag.set(None);
                self.reset_transform_controls();
                self.transform_apply_button.set_sensitive(false);
                self.transform_cancel_button.set_sensitive(false);
                self.renderer.borrow_mut().invalidate_all();
                self.request_render();
                self.update_history_buttons();
                self.update_document_chrome();
                self.sync_floating_controls();
                if changed {
                    self.schedule_draft();
                    self.set_status(if was_floating {
                        "Floating selection committed as one undo step."
                    } else {
                        "Transform applied as one undo step."
                    });
                } else {
                    self.set_status(if was_floating {
                        "Floating selection had no changes."
                    } else {
                        "Transform cancelled (no change)."
                    });
                }
            }
            Err(error) => self.set_status(format!("Transform failed: {error}")),
        }
    }

    fn cancel_transform_pressed(self: &Rc<Self>) {
        let was_floating = self.state.borrow().has_floating_selection();
        let result = self.state.borrow_mut().cancel_transform();
        self.transform_drag.set(None);
        self.reset_transform_controls();
        self.transform_apply_button.set_sensitive(false);
        self.transform_cancel_button.set_sensitive(false);
        self.renderer.borrow_mut().invalidate_all();
        self.request_render();
        self.sync_floating_controls();
        match result {
            Ok(true) => self.set_status(if was_floating {
                "Floating selection cancelled."
            } else {
                "Transform cancelled."
            }),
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
        self.request_render();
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

    /// Requests a redraw of both the GL canvas and the Cairo overlay.
    fn request_render(&self) {
        self.canvas.queue_render();
        self.overlay.queue_draw();
        self.cursor_ring.queue_draw();
    }

    fn init_gl(self: &Rc<Self>, area: &GLArea) {
        if self.gl_ready.get() {
            return;
        }
        area.make_current();
        if let Some(error) = area.error() {
            trace_line(&format!("gl_init_error={error}"));
            return;
        }
        let result = self.gpu.borrow_mut().init();
        match result {
            Ok(()) => {
                self.gl_ready.set(true);
                let version = delima_paint_gl::version_string().unwrap_or_default();
                trace_line(&format!(
                    "gl_canvas_init version={version} max_texture={}",
                    self.gpu.borrow().max_texture_size()
                ));
                self.renderer.borrow_mut().mark_full_upload();
                self.request_render();
            }
            Err(error) => {
                trace_line(&format!("gl_shader_error={error}"));
            }
        }
    }

    fn shutdown_gl(self: &Rc<Self>, area: &GLArea) {
        if !self.gl_ready.replace(false) {
            return;
        }
        area.make_current();
        self.gpu.borrow_mut().shutdown();
    }

    fn canvas_palette(&self) -> CanvasPalette {
        if self.theme.is_dark() {
            CanvasPalette::dark()
        } else {
            CanvasPalette::light()
        }
    }

    /// Uploads dirty tiles and draws the document on the GPU. Returns false
    /// when GL is unavailable so GTK can fall back.
    fn render_gl(self: &Rc<Self>, area: &GLArea) -> bool {
        if !self.gl_ready.get() {
            return false;
        }
        let width = area.width();
        let height = area.height();
        if width <= 0 || height <= 0 {
            return false;
        }
        let state = self.state.borrow();
        let document = state.document();
        let effects = self
            .effects_preview
            .borrow()
            .unwrap_or_else(|| state.image_effects());
        let view = self.current_view();
        let mut gpu = self.gpu.borrow_mut();
        let resized = gpu.ensure_texture(document.width() as i32, document.height() as i32);
        if resized || self.renderer.borrow_mut().take_full_upload() {
            gpu.mark_full_upload();
        }
        let full = gpu.take_full_upload();
        let mut renderer = self.renderer.borrow_mut();
        if full {
            renderer.upload_all_tiles(&mut gpu, document, effects);
        } else {
            renderer.upload_dirty_tiles(&mut gpu, document, effects);
        }
        drop(renderer);
        let pixelated = view.scale >= 2.0;
        gpu.render(width, height, &view, self.canvas_palette(), pixelated);
        if !self.first_draw_logged.replace(true) {
            trace_line(&format!(
                "first_draw_ms={:.2}",
                self.app_start.elapsed().as_secs_f64() * 1000.0
            ));
        }
        true
    }

    /// CPU fallback when GL is unavailable: checkerboard plus cached tiles,
    /// drawn under the full view transform so rotation and mirroring match GL.
    fn draw_cpu_fallback(
        &self,
        cr: &cairo::Context,
        _state: &PaintState,
        view: &ViewTransform,
        effects: &ImageEffects,
        document: &Document,
    ) {
        let doc_w = f64::from(document.width());
        let doc_h = f64::from(document.height());
        let widget_w = f64::from(self.canvas.width().max(1));
        let widget_h = f64::from(self.canvas.height().max(1));
        let clip = cr.clip_extents().unwrap_or((0.0, 0.0, widget_w, widget_h));
        let (canvas_x, canvas_y, canvas_w, canvas_h) = view.doc_rect_to_screen(0.0, 0.0, doc_w, doc_h);
        let ix0 = clip.0.max(canvas_x);
        let iy0 = clip.1.max(canvas_y);
        let ix1 = (clip.0 + clip.2).min(canvas_x + canvas_w);
        let iy1 = (clip.1 + clip.3).min(canvas_y + canvas_h);
        if ix1 <= ix0 || iy1 <= iy0 {
            return;
        }
        let corners = [
            view.screen_to_doc(ix0, iy0),
            view.screen_to_doc(ix1, iy0),
            view.screen_to_doc(ix1, iy1),
            view.screen_to_doc(ix0, iy1),
        ];
        let min_x = corners.iter().map(|p| p.0).fold(f64::INFINITY, f64::min).max(0.0);
        let min_y = corners.iter().map(|p| p.1).fold(f64::INFINITY, f64::min).max(0.0);
        let max_x = corners
            .iter()
            .map(|p| p.0)
            .fold(f64::NEG_INFINITY, f64::max)
            .min(doc_w);
        let max_y = corners
            .iter()
            .map(|p| p.1)
            .fold(f64::NEG_INFINITY, f64::max)
            .min(doc_h);
        if max_x <= min_x || max_y <= min_y {
            return;
        }

        // Document -> screen matrix (matches ViewTransform::doc_to_screen).
        let (cx, cy) = view.center_on_screen();
        let mirror = if view.mirror { -1.0 } else { 1.0 };
        let (sin_r, cos_r) = view.rotation.sin_cos();
        let a = view.scale * mirror * cos_r;
        let b = view.scale * mirror * sin_r;
        let c = -view.scale * sin_r;
        let d = view.scale * cos_r;
        let e = cx - (a * doc_w * 0.5 + c * doc_h * 0.5);
        let f = cy - (b * doc_w * 0.5 + d * doc_h * 0.5);
        let doc_matrix = cairo::Matrix::new(a, b, c, d, e, f);

        cr.save().ok();
        let _ = cr.set_matrix(doc_matrix);
        cr.rectangle(0.0, 0.0, doc_w, doc_h);
        cr.clip();

        // Checkerboard in document space (12 doc px cells, matching GL shader).
        let cell = 12.0_f64;
        let start_col = (min_x / cell).floor() as i64;
        let end_col = (max_x / cell).ceil() as i64;
        let start_row = (min_y / cell).floor() as i64;
        let end_row = (max_y / cell).ceil() as i64;
        cr.set_source_rgb(0.93, 0.94, 0.96);
        cr.rectangle(min_x, min_y, max_x - min_x, max_y - min_y);
        let _ = cr.fill();
        cr.set_source_rgb(0.84, 0.86, 0.90);
        for row in start_row..end_row {
            for col in start_col..end_col {
                if (row + col).rem_euclid(2) == 0 {
                    continue;
                }
                cr.rectangle(col as f64 * cell, row as f64 * cell, cell, cell);
            }
        }
        let _ = cr.fill();

        let tx0 = (min_x.floor() as u32) / TILE_SIZE;
        let tx1 = ((max_x.ceil() as u32).saturating_sub(1)) / TILE_SIZE;
        let ty0 = (min_y.floor() as u32) / TILE_SIZE;
        let ty1 = ((max_y.ceil() as u32).saturating_sub(1)) / TILE_SIZE;
        let mut renderer = self.renderer.borrow_mut();
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let coord = TileCoord::new(tx as u16, ty as u16);
                renderer.prepare_tile(document, coord, *effects, true);
                let Some(surface) = renderer.surface(&coord) else {
                    continue;
                };
                let pattern = cairo::SurfacePattern::create(surface);
                pattern.set_extend(cairo::Extend::None);
                pattern.set_filter(cairo::Filter::Nearest);
                pattern.set_matrix(cairo::Matrix::new(
                    1.0,
                    0.0,
                    0.0,
                    1.0,
                    -f64::from(tx * TILE_SIZE),
                    -f64::from(ty * TILE_SIZE),
                ));
                let _ = cr.set_source(&pattern);
                cr.rectangle(
                    f64::from(tx * TILE_SIZE),
                    f64::from(ty * TILE_SIZE),
                    f64::from(TILE_SIZE),
                    f64::from(TILE_SIZE),
                );
                let _ = cr.fill();
            }
        }
        cr.restore().ok();
    }

    /// Cairo overlay: selection, gradient guide, transform outline and border.
    fn draw_overlay(
        self: &Rc<Self>,
        area: &DrawingArea,
        cr: &cairo::Context,
        width: i32,
        height: i32,
    ) {
        let _ = (width, height);
        if !self.frame_clock_hooked.get() {
            self.hook_frame_clock(area);
        }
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
        let to_screen = |x: f64, y: f64| view.doc_to_screen(x, y);

        if !self.gl_ready.get() {
            self.draw_cpu_fallback(cr, &state, &view, &effects, document);
        }

        // Canvas border: the rotated document outline when rotation/mirror is on.
        if view.rotation != 0.0 || view.mirror {
            let corners = [
                view.doc_to_screen(0.0, 0.0),
                view.doc_to_screen(f64::from(document.width()), 0.0),
                view.doc_to_screen(f64::from(document.width()), f64::from(document.height())),
                view.doc_to_screen(0.0, f64::from(document.height())),
            ];
            let points = [corners[0], corners[1], corners[2], corners[3]];
            paint_dashed_path(cr, &points, true);
        } else {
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
        }

        // Selection outline (committed or provisional).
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
        // In-progress polygon lasso vertices and rubber-band segment.
        if state.is_drawing_polygon_lasso() {
            let vertices = state.polygon_lasso_vertices();
            if !vertices.is_empty() {
                let mut points: Vec<(f64, f64)> = vertices
                    .iter()
                    .map(|&(x, y)| to_screen(f64::from(x), f64::from(y)))
                    .collect();
                if self.pointer_inside.get() {
                    let (px, py) = self.last_pointer.get();
                    let (dx, dy) = view.screen_to_doc(px, py);
                    points.push(to_screen(dx, dy));
                }
                paint_dashed_path(cr, &points, false);
                cr.save().ok();
                cr.set_source_rgb(0.95, 0.95, 0.95);
                for &(sx, sy) in &points[..vertices.len()] {
                    cr.arc(sx, sy, 3.0, 0.0, std::f64::consts::TAU);
                    let _ = cr.fill();
                }
                cr.restore().ok();
            }
        }
        // Transform preview outline around the active layer's canvas bounds.
        if !state.has_floating_selection()
            && let Some((dx, dy, scale, angle)) = state.transform_params()
        {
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
        self.layer_drag.set(None);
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
        self.request_render();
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
                self.request_render();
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
                self.request_render();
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

fn dummy_effect_label(id: &str) -> &'static str {
    match id {
        "sharpen" => "Sharpen",
        "gaussian-blur" => "Gaussian Blur",
        "noise" => "Noise",
        "vignette" => "Vignette",
        _ => "Effect",
    }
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
