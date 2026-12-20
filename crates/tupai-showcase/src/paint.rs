//! Interactive Paint layout prototype.
//!
//! The prototype owns its sample document (three Cairo layers), painting
//! behaviour, layer thumbnails and QuickMenu state. Tupai only supplies the
//! reusable chrome: window, header, tool rail, inspector, RGBA color control
//! and the shared context-menu keyboard/focus handling.

use std::cell::{Cell, RefCell};
use std::f64::consts::TAU;
use std::rc::Rc;

use gtk::cairo;
use gtk::gdk;
use gtk::glib::Propagation;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, CssProvider, DrawingArea, EventControllerKey,
    EventControllerMotion, GestureClick, GestureDrag, Image, Label, Orientation, Overlay, PolicyType,
    Popover, Scale, ScrolledWindow, Separator, Stack, gdk::Rectangle,
};

use tupai::{
    ColorScheme, DrawingColor, ThemeManager, TupaiColorButton, TupaiColorPicker, TupaiInspector,
    TupaiToolRail, TupaiWindow, context_menu, style,
};

const CANVAS_W: i32 = 1024;
const CANVAS_H: i32 = 640;

const TOOL_BRUSH: &str = "brush";
const TOOL_FILL: &str = "fill";
const TOOL_TRANSFORM: &str = "transform";

const PAINT_CSS: &str = include_str!("paint.css");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Brush,
    Fill,
    Transform,
}

impl Tool {
    fn id(self) -> &'static str {
        match self {
            Self::Brush => TOOL_BRUSH,
            Self::Fill => TOOL_FILL,
            Self::Transform => TOOL_TRANSFORM,
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        match id {
            TOOL_BRUSH => Some(Self::Brush),
            TOOL_FILL => Some(Self::Fill),
            TOOL_TRANSFORM => Some(Self::Transform),
            _ => None,
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Brush => "Brush — drag on the canvas to paint.",
            Self::Fill => "Fill — click a region on the canvas.",
            Self::Transform => "Transform — drag the canvas to move the active layer, then Apply or Cancel.",
        }
    }

    fn cursor(self) -> &'static str {
        match self {
            Self::Brush | Self::Fill => "crosshair",
            Self::Transform => "move",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FillReference {
    ActiveLayer,
    AllLayers,
}

impl FillReference {
    fn label(self) -> &'static str {
        match self {
            Self::ActiveLayer => "Active layer",
            Self::AllLayers => "All layers",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuickAction {
    Brush,
    Fill,
    Transform,
    ToggleInspector,
    CanvasFocus,
}

impl QuickAction {
    const ALL: [Self; 5] = [
        Self::Brush,
        Self::Fill,
        Self::Transform,
        Self::ToggleInspector,
        Self::CanvasFocus,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Brush => "Brush",
            Self::Fill => "Fill",
            Self::Transform => "Transform",
            Self::ToggleInspector => "Toggle inspector",
            Self::CanvasFocus => "Toggle canvas focus",
        }
    }
}

struct Layer {
    name: String,
    visible: bool,
    surface: cairo::ImageSurface,
}

struct PaintDoc {
    layers: Vec<Layer>,
    active: usize,
    tool: Tool,
    brush_size: f64,
    brush_opacity: f64,
    color: DrawingColor,
    fill_tolerance: f64,
    fill_reference: FillReference,
    transform_offset: (f64, f64),
    favorites: [bool; QuickAction::ALL.len()],
}

impl PaintDoc {
    fn new() -> Self {
        let layers = build_sample_layers();
        let active = layers.len().saturating_sub(1);
        Self {
            layers,
            active,
            tool: Tool::Brush,
            brush_size: 24.0,
            brush_opacity: 1.0,
            color: DrawingColor::from_rgb(0x7c, 0x3a, 0xed),
            fill_tolerance: 18.0,
            fill_reference: FillReference::AllLayers,
            transform_offset: (0.0, 0.0),
            favorites: [true; QuickAction::ALL.len()],
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ViewTransform {
    x: f64,
    y: f64,
    scale: f64,
}

#[derive(Clone, Copy, Debug)]
enum DragState {
    Brush {
        last: (f64, f64),
    },
    Fill {
        start: (f64, f64),
    },
    Transform {
        start: (f64, f64),
        base: (f64, f64),
    },
}

#[derive(Clone)]
struct LayerRow {
    index: usize,
    root: GtkBox,
    thumbnail: DrawingArea,
    visibility_button: Button,
    visibility_icon: Image,
}

struct Shared {
    window: TupaiWindow,
    doc: Rc<RefCell<PaintDoc>>,
    color_syncing: Cell<bool>,
    focus_mode: Cell<bool>,
    canvas: DrawingArea,
    hover: Cell<Option<(f64, f64)>>,
    drag: Cell<Option<DragState>>,
    status_label: Label,
    tool_rail: TupaiToolRail,
    inspector: TupaiInspector,
    options_bar: GtkBox,
    status_bar: GtkBox,
    options_stack: Stack,
    brush_size_scale: Scale,
    brush_size_value: Label,
    brush_opacity_scale: Scale,
    brush_opacity_value: Label,
    fill_tolerance_scale: Scale,
    fill_tolerance_value: Label,
    fill_ref_active: CheckButton,
    fill_ref_all: CheckButton,
    transform_label: Label,
    apply_button: Button,
    cancel_button: Button,
    color_button: TupaiColorButton,
    color_picker: TupaiColorPicker,
    layer_list: GtkBox,
    layer_rows: RefCell<Vec<LayerRow>>,
    quick_popover: Popover,
    quick_body: GtkBox,
    quick_button: Button,
    focus_button: Button,
    focus_button_icon: Image,
    focus_exit_button: Button,
    active_layer_menu: Rc<RefCell<Option<Popover>>>,
}

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
    /// Keeps the single Paint prototype state alive for the widgets whose
    /// callbacks hold weak references to it.
    static ACTIVE_PAINT: RefCell<Option<Rc<Shared>>> = const { RefCell::new(None) };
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
        provider.load_from_string(PAINT_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 12,
        );
        installed.set(true);
    });
}

/// Builds and presents the Paint prototype window.
pub(crate) fn build(application: &gtk::Application, theme: &ThemeManager, no_glass: bool) -> TupaiWindow {
    install_style();

    let window = TupaiWindow::new(application, "Tupai Paint");
    window.window().set_default_size(1080, 700);
    // Several compositors open a fresh toplevel at its minimum request; a
    // short-lived floor opens Paint at a comfortable editing size, then drops
    // back so the window can still be narrowed.
    window.window().set_size_request(920, 620);
    window
        .header()
        .set_subtitle(Some("Sample document · 3 layers"));
    if no_glass {
        window.set_glass(false);
    }

    // Header: theme toggle + canvas focus toggle.
    let theme_icon = Image::from_icon_name(crate::icon_for(theme.is_dark()));
    let theme_button = Button::new();
    theme_button.add_css_class("tupai-header-icon-btn");
    theme_button.set_child(Some(&theme_icon));
    theme_button.set_tooltip_text(Some("Toggle light/dark"));
    theme_button.update_property(&[gtk::accessible::Property::Label(
        "Toggle light or dark appearance",
    )]);
    window.header().pack_end(&theme_button);

    let focus_button_icon = Image::from_icon_name("view-fullscreen-symbolic");
    let focus_button = Button::new();
    focus_button.add_css_class("tupai-header-icon-btn");
    focus_button.set_child(Some(&focus_button_icon));
    focus_button.set_tooltip_text(Some("Focus canvas (F9)"));
    focus_button.update_property(&[gtk::accessible::Property::Label("Focus canvas")]);
    window.header().pack_end(&focus_button);

    {
        let theme = theme.clone();
        let icon = theme_icon.clone();
        theme_button.connect_clicked(move |_| {
            let next = if theme.is_dark() {
                ColorScheme::Light
            } else {
                ColorScheme::Dark
            };
            theme.set_scheme(next);
            icon.set_icon_name(Some(crate::icon_for(theme.is_dark())));
        });
    }
    {
        let icon = theme_icon;
        theme.connect_changed(move |dark| icon.set_icon_name(Some(crate::icon_for(dark))));
    }

    let doc = Rc::new(RefCell::new(PaintDoc::new()));
    let initial_color = doc.borrow().color;

    // Left tool rail: original Cairo glyphs so the icons stay crisp at any scale.
    let tool_rail = TupaiToolRail::new();
    let brush_tool = tool_rail.add_tool_widget(TOOL_BRUSH, &tool_glyph(Tool::Brush), "Brush");
    let _fill_tool = tool_rail.add_tool_widget(TOOL_FILL, &tool_glyph(Tool::Fill), "Fill");
    let _transform_tool =
        tool_rail.add_tool_widget(TOOL_TRANSFORM, &tool_glyph(Tool::Transform), "Transform");

    // Drawing color controls: contextual button + inline inspector picker.
    let color_button = TupaiColorButton::new(initial_color);
    let color_picker = TupaiColorPicker::new(initial_color);

    // Contextual tool options.
    let options_stack = Stack::new();
    options_stack.set_hhomogeneous(false);
    options_stack.set_vhomogeneous(false);
    options_stack.set_hexpand(false);
    options_stack.set_vexpand(false);

    let (brush_size_group, brush_size_scale, brush_size_value) = scale_group(
        "Size",
        "Brush size in pixels",
        1.0,
        96.0,
        1.0,
        24.0,
        78,
    );
    brush_size_value.set_label("24 px");
    let (brush_opacity_group, brush_opacity_scale, brush_opacity_value) = scale_group(
        "Opacity",
        "Brush opacity percentage",
        0.0,
        100.0,
        1.0,
        100.0,
        68,
    );
    brush_opacity_value.set_label("100%");
    let brush_page = GtkBox::new(Orientation::Horizontal, 8);
    brush_page.set_valign(Align::Center);
    brush_page.append(&option_title("Brush"));
    brush_page.append(&brush_size_group);
    brush_page.append(&brush_opacity_group);
    options_stack.add_named(&brush_page, Some(TOOL_BRUSH));

    let (fill_tolerance_group, fill_tolerance_scale, fill_tolerance_value) = scale_group(
        "Tolerance",
        "Fill tolerance percentage",
        0.0,
        100.0,
        1.0,
        18.0,
        64,
    );
    fill_tolerance_value.set_label("18%");
    let fill_ref_active = CheckButton::with_label("Active layer");
    let fill_ref_all = CheckButton::with_label("All layers");
    fill_ref_all.set_group(Some(&fill_ref_active));
    fill_ref_all.set_active(true);
    fill_ref_active.set_tooltip_text(Some("Sample colors from the active layer only"));
    fill_ref_all.set_tooltip_text(Some("Sample colors from all visible layers composite"));
    let fill_ref_group = GtkBox::new(Orientation::Horizontal, 6);
    fill_ref_group.set_valign(Align::Center);
    let fill_ref_label = Label::new(Some("Reference"));
    fill_ref_label.add_css_class("paint-option-label");
    fill_ref_group.append(&fill_ref_label);
    fill_ref_group.append(&fill_ref_active);
    fill_ref_group.append(&fill_ref_all);
    let fill_page = GtkBox::new(Orientation::Horizontal, 6);
    fill_page.set_valign(Align::Center);
    fill_page.append(&option_title("Fill"));
    fill_page.append(&fill_tolerance_group);
    fill_page.append(&fill_ref_group);
    options_stack.add_named(&fill_page, Some(TOOL_FILL));

    let transform_label = Label::new(Some(""));
    transform_label.add_css_class("paint-option-caption");
    transform_label.set_halign(Align::Start);
    transform_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    transform_label.set_max_width_chars(30);
    let apply_button = Button::with_label("Apply");
    apply_button.add_css_class(style::PRIMARY);
    apply_button.set_tooltip_text(Some("Commit the move to the active layer"));
    apply_button.update_property(&[gtk::accessible::Property::Label("Apply transform")]);
    let cancel_button = Button::with_label("Cancel");
    cancel_button.add_css_class(style::SECONDARY);
    cancel_button.set_tooltip_text(Some("Discard the transform preview"));
    cancel_button.update_property(&[gtk::accessible::Property::Label("Cancel transform")]);
    let transform_buttons = GtkBox::new(Orientation::Horizontal, 6);
    transform_buttons.set_valign(Align::Center);
    transform_buttons.append(&apply_button);
    transform_buttons.append(&cancel_button);
    let transform_page = GtkBox::new(Orientation::Horizontal, 8);
    transform_page.set_valign(Align::Center);
    transform_page.append(&option_title("Transform"));
    transform_page.append(&transform_label);
    transform_page.append(&transform_buttons);
    options_stack.add_named(&transform_page, Some(TOOL_TRANSFORM));

    let color_group = GtkBox::new(Orientation::Horizontal, 6);
    color_group.set_valign(Align::Center);
    let color_label = Label::new(Some("Color"));
    color_label.add_css_class("paint-option-label");
    color_button.set_label_visible(false);
    color_group.append(&color_label);
    color_group.append(color_button.widget());

    let options_separator = Separator::new(Orientation::Vertical);
    options_separator.add_css_class("paint-option-separator");
    let options_content = GtkBox::new(Orientation::Horizontal, 6);
    options_content.add_css_class("paint-options-content");
    options_content.set_valign(Align::Center);
    options_content.append(&options_stack);
    options_content.append(&options_separator);
    options_content.append(&color_group);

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
    canvas.set_focusable(false);
    canvas.set_tooltip_text(Some("Drag to paint · Right-click for QuickMenu"));
    canvas.update_property(&[gtk::accessible::Property::Label(
        "Paint canvas: sample landscape with three layers",
    )]);
    canvas.set_cursor_from_name(Some(Tool::Brush.cursor()));

    let exit_content = GtkBox::new(Orientation::Horizontal, 6);
    exit_content.append(&Image::from_icon_name("view-restore-symbolic"));
    exit_content.append(&Label::new(Some("Exit focus (Esc)")));
    let focus_exit_button = Button::new();
    focus_exit_button.add_css_class("paint-focus-exit");
    focus_exit_button.set_child(Some(&exit_content));
    focus_exit_button.set_halign(Align::End);
    focus_exit_button.set_valign(Align::Start);
    focus_exit_button.set_margin_top(12);
    focus_exit_button.set_margin_end(12);
    focus_exit_button.set_tooltip_text(Some("Return to the editing layout (Esc)"));
    focus_exit_button.update_property(&[gtk::accessible::Property::Label("Exit canvas focus")]);
    focus_exit_button.set_visible(false);

    let overlay = Overlay::new();
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);
    overlay.set_child(Some(&canvas));
    overlay.add_overlay(&focus_exit_button);

    let status_label = Label::new(Some("Brush ready — drag on the canvas to paint."));
    status_label.add_css_class("paint-status-label");
    status_label.set_halign(Align::Start);
    status_label.set_hexpand(true);
    status_label.set_xalign(0.0);
    status_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let quick_button = Button::new();
    quick_button.add_css_class("paint-quick-button");
    quick_button.set_child(Some(&Image::from_icon_name("open-menu-symbolic")));
    quick_button.set_valign(Align::Center);
    quick_button.set_tooltip_text(Some(
        "Open the canvas QuickMenu (or right-click the canvas)",
    ));
    quick_button.update_property(&[gtk::accessible::Property::Label("Open canvas QuickMenu")]);
    let status_bar = GtkBox::new(Orientation::Horizontal, 8);
    status_bar.add_css_class("paint-statusbar");
    status_bar.append(&status_label);
    status_bar.append(&quick_button);

    let canvas_area = GtkBox::new(Orientation::Vertical, 0);
    canvas_area.add_css_class("paint-canvas-area");
    canvas_area.set_hexpand(true);
    canvas_area.set_vexpand(true);
    canvas_area.append(&overlay);
    canvas_area.append(&status_bar);

    // Right inspector: Layers, Brush, QuickMenu.
    let inspector = TupaiInspector::new("Layers & Brush", 280);
    let layers_section = inspector.add_section("Layers");
    let layer_list = GtkBox::new(Orientation::Vertical, 2);
    layer_list.set_hexpand(true);
    layers_section.content().append(&layer_list);
    let layer_caption = Label::new(Some(
        "Select a layer to edit. Add, duplicate and delete layers are placeholders in this prototype.",
    ));
    layer_caption.add_css_class("paint-layer-caption");
    layer_caption.set_wrap(true);
    layer_caption.set_max_width_chars(34);
    layer_caption.set_xalign(0.0);
    layer_caption.set_halign(Align::Start);
    layers_section.content().append(&layer_caption);

    let brush_section = inspector.add_section("Brush");
    let color_caption = Label::new(Some("Drawing color (RGBA) — shared by Brush and Fill."));
    color_caption.add_css_class("paint-layer-caption");
    color_caption.set_wrap(true);
    color_caption.set_xalign(0.0);
    color_caption.set_halign(Align::Start);
    brush_section.content().append(&color_caption);
    brush_section.content().append(color_picker.widget());
    let picker_hint = Label::new(Some(
        "Wheel picks hue/saturation/value; alpha and hex are keyboard-editable (#RRGGBB or #RRGGBBAA).",
    ));
    picker_hint.add_css_class("paint-layer-caption");
    picker_hint.set_wrap(true);
    picker_hint.set_xalign(0.0);
    picker_hint.set_halign(Align::Start);
    brush_section.content().append(&picker_hint);

    let quick_section = inspector.add_section("QuickMenu");
    let quick_caption = Label::new(Some(
        "Favorites shown in the canvas QuickMenu (right-click the canvas).",
    ));
    quick_caption.add_css_class("paint-layer-caption");
    quick_caption.set_wrap(true);
    quick_caption.set_xalign(0.0);
    quick_caption.set_halign(Align::Start);
    quick_section.content().append(&quick_caption);
    let mut favorite_checks: Vec<(QuickAction, CheckButton)> = Vec::new();
    {
        let favorites = doc.borrow().favorites;
        for (index, action) in QuickAction::ALL.iter().enumerate() {
            let check = CheckButton::with_label(action.label());
            check.set_active(favorites[index]);
            check.set_halign(Align::Start);
            quick_section.content().append(&check);
            favorite_checks.push((*action, check));
        }
    }

    // Persistent canvas QuickMenu popover (rows are rebuilt from favorites).
    let quick_body = context_menu::body();
    let quick_popover = Popover::new();
    quick_popover.set_has_arrow(false);
    quick_popover.set_child(Some(&quick_body));
    quick_popover.set_parent(&canvas);
    context_menu::install(&quick_popover, &quick_body);

    let shared = Rc::new(Shared {
        window: window.clone(),
        doc,
        color_syncing: Cell::new(false),
        focus_mode: Cell::new(false),
        canvas: canvas.clone(),
        hover: Cell::new(None),
        drag: Cell::new(None),
        status_label,
        tool_rail,
        inspector,
        options_bar,
        status_bar,
        options_stack,
        brush_size_scale,
        brush_size_value,
        brush_opacity_scale,
        brush_opacity_value,
        fill_tolerance_scale,
        fill_tolerance_value,
        fill_ref_active,
        fill_ref_all,
        transform_label,
        apply_button,
        cancel_button,
        color_button,
        color_picker,
        layer_list,
        layer_rows: RefCell::new(Vec::new()),
        quick_popover,
        quick_body,
        quick_button,
        focus_button,
        focus_button_icon,
        focus_exit_button,
        active_layer_menu: Rc::new(RefCell::new(None)),
    });

    wire_focus(&shared);
    wire_tool_rail(&shared);
    wire_color(&shared);
    wire_brush_and_fill(&shared);
    wire_transform(&shared);
    wire_quick_menu(&shared);
    wire_canvas(&shared);
    wire_favorites(&shared, favorite_checks);
    build_layer_rows(&shared);
    ACTIVE_PAINT.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&shared)));

    // Assemble the window content.
    let workspace = GtkBox::new(Orientation::Horizontal, 0);
    workspace.set_hexpand(true);
    workspace.set_vexpand(true);
    workspace.append(shared.tool_rail.widget());
    workspace.append(&canvas_area);
    workspace.append(shared.inspector.widget());

    let root = GtkBox::new(Orientation::Vertical, 0);
    root.add_css_class("paint-root");
    root.set_hexpand(true);
    root.set_vexpand(true);
    root.append(&shared.options_bar);
    root.append(&workspace);

    window.content().set_spacing(0);
    window.content().append(&root);

    // Initial state: Brush active, canvas visible, controls live.
    shared.tool_rail.select(TOOL_BRUSH);
    update_layer_selection(&shared);
    update_transform_label(&shared);
    update_doc_subtitle(&shared);

    shared.canvas.queue_draw();
    window.present();
    {
        let window_handle = window.window().clone();
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(120), move || {
            // 520×360 keeps the contextual bar and inspector usable while
            // remaining much narrower than Tupai's default window.
            window_handle.set_size_request(520, 360);
        });
    }

    // Put keyboard focus on the active tool so arrow keys work immediately.
    let brush_focus = brush_tool.clone();
    gtk::glib::idle_add_local_once(move || {
        brush_focus.widget().grab_focus();
    });

    window
}

fn wire_focus(shared: &Rc<Shared>) {
    // Header focus button toggles canvas focus mode.
    {
        let weak = Rc::downgrade(shared);
        shared.focus_button.connect_clicked(move |_| {
            if let Some(shared) = weak.upgrade() {
                let next = !shared.focus_mode.get();
                set_focus_mode(&shared, next);
            }
        });
    }
    {
        let weak = Rc::downgrade(shared);
        shared.focus_exit_button.connect_clicked(move |_| {
            if let Some(shared) = weak.upgrade() {
                set_focus_mode(&shared, false);
            }
        });
    }
    // Keyboard: F9 toggles focus mode; Escape leaves it.
    {
        let weak = Rc::downgrade(shared);
        let key = EventControllerKey::new();
        key.connect_key_pressed(move |_, keyval, _, _| {
            let Some(shared) = weak.upgrade() else {
                return Propagation::Proceed;
            };
            match keyval {
                gdk::Key::F9 => {
                    let next = !shared.focus_mode.get();
                    set_focus_mode(&shared, next);
                    Propagation::Stop
                }
                gdk::Key::Escape if shared.focus_mode.get() => {
                    set_focus_mode(&shared, false);
                    Propagation::Stop
                }
                _ => Propagation::Proceed,
            }
        });
        shared.window.window().add_controller(key);
    }
}

fn wire_tool_rail(shared: &Rc<Shared>) {
    let weak = Rc::downgrade(shared);
    shared.tool_rail.connect_changed(move |id| {
        let Some(shared) = weak.upgrade() else {
            return;
        };
        let Some(tool) = Tool::from_id(id) else {
            return;
        };
        apply_tool(&shared, tool);
    });
}

fn apply_tool(shared: &Shared, tool: Tool) {
    let changed = {
        let mut doc = shared.doc.borrow_mut();
        let changed = doc.tool != tool;
        doc.tool = tool;
        if changed {
            doc.transform_offset = (0.0, 0.0);
        }
        changed
    };
    shared.options_stack.set_visible_child_name(tool.id());
    shared
        .canvas
        .set_cursor_from_name(Some(tool.cursor()));
    update_transform_label(shared);
    if changed {
        set_status(shared, tool.hint());
    }
    shared.canvas.queue_draw();
}

fn wire_color(shared: &Rc<Shared>) {
    {
        let weak = Rc::downgrade(shared);
        shared.color_button.connect_changed(move |color| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            if shared.color_syncing.get() {
                return;
            }
            shared.doc.borrow_mut().color = color;
            shared.color_syncing.set(true);
            shared.color_picker.set_color(color);
            shared.color_syncing.set(false);
            shared.canvas.queue_draw();
            set_status(
                &shared,
                &format!(
                    "Drawing color {} · alpha {:.0}%",
                    color.to_hex(),
                    color.opacity() * 100.0
                ),
            );
        });
    }
    {
        let weak = Rc::downgrade(shared);
        shared.color_picker.connect_changed(move |color| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            if shared.color_syncing.get() {
                return;
            }
            shared.doc.borrow_mut().color = color;
            shared.color_syncing.set(true);
            shared.color_button.set_color(color);
            shared.color_syncing.set(false);
            shared.canvas.queue_draw();
            set_status(
                &shared,
                &format!(
                    "Drawing color {} · alpha {:.0}%",
                    color.to_hex(),
                    color.opacity() * 100.0
                ),
            );
        });
    }
}

fn wire_brush_and_fill(shared: &Rc<Shared>) {
    {
        let weak = Rc::downgrade(shared);
        shared.brush_size_scale.connect_value_changed(move |scale| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            let value = scale.value().round().clamp(1.0, 96.0);
            shared.doc.borrow_mut().brush_size = value;
            shared
                .brush_size_value
                .set_label(&format!("{value:.0} px"));
            shared.canvas.queue_draw();
        });
    }
    {
        let weak = Rc::downgrade(shared);
        shared
            .brush_opacity_scale
            .connect_value_changed(move |scale| {
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                let value = scale.value().clamp(0.0, 100.0);
                shared.doc.borrow_mut().brush_opacity = value / 100.0;
                shared
                    .brush_opacity_value
                    .set_label(&format!("{value:.0}%"));
                shared.canvas.queue_draw();
            });
    }
    {
        let weak = Rc::downgrade(shared);
        shared
            .fill_tolerance_scale
            .connect_value_changed(move |scale| {
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                let value = scale.value().clamp(0.0, 100.0);
                shared.doc.borrow_mut().fill_tolerance = value;
                shared
                    .fill_tolerance_value
                    .set_label(&format!("{value:.0}%"));
            });
    }
    {
        let weak = Rc::downgrade(shared);
        shared.fill_ref_active.connect_toggled(move |button| {
            if button.is_active()
                && let Some(shared) = weak.upgrade()
            {
                shared.doc.borrow_mut().fill_reference = FillReference::ActiveLayer;
            }
        });
    }
    {
        let weak = Rc::downgrade(shared);
        shared.fill_ref_all.connect_toggled(move |button| {
            if button.is_active()
                && let Some(shared) = weak.upgrade()
            {
                shared.doc.borrow_mut().fill_reference = FillReference::AllLayers;
            }
        });
    }
}

fn wire_transform(shared: &Rc<Shared>) {
    {
        let weak = Rc::downgrade(shared);
        shared.apply_button.connect_clicked(move |_| {
            if let Some(shared) = weak.upgrade() {
                apply_transform(&shared);
            }
        });
    }
    {
        let weak = Rc::downgrade(shared);
        shared.cancel_button.connect_clicked(move |_| {
            if let Some(shared) = weak.upgrade() {
                cancel_transform(&shared);
            }
        });
    }
}

fn wire_quick_menu(shared: &Rc<Shared>) {
    {
        let weak = Rc::downgrade(shared);
        shared.quick_button.connect_clicked(move |_| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            let x = f64::from(shared.canvas.width()) / 2.0;
            let y = f64::from(shared.canvas.height()) / 2.0;
            open_quick_menu(&shared, x, y);
        });
    }
    {
        let weak = Rc::downgrade(shared);
        let click = GestureClick::new();
        click.set_button(gdk::BUTTON_SECONDARY);
        click.connect_pressed(move |gesture, _, x, y| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            open_quick_menu(&shared, x, y);
        });
        shared.canvas.add_controller(click);
    }
}

fn wire_canvas(shared: &Rc<Shared>) {
    {
        let weak = Rc::downgrade(shared);
        shared.canvas.set_draw_func(move |area, cr, width, height| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            draw_canvas(&shared, area, cr, width, height);
        });
    }
    {
        let weak = Rc::downgrade(shared);
        let motion = EventControllerMotion::new();
        motion.connect_motion(move |_, x, y| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            if matches!(shared.doc.borrow().tool, Tool::Brush) {
                shared.hover.set(Some((x, y)));
                shared.canvas.queue_draw();
            }
        });
        let weak_leave = Rc::downgrade(shared);
        motion.connect_leave(move |_| {
            if let Some(shared) = weak_leave.upgrade() {
                shared.hover.set(None);
                shared.canvas.queue_draw();
            }
        });
        shared.canvas.add_controller(motion);
    }
    {
        let weak = Rc::downgrade(shared);
        let drag = GestureDrag::new();
        drag.set_button(gdk::BUTTON_PRIMARY);
        drag.connect_drag_begin(move |_, wx, wy| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            let Some(point) = canvas_point(&shared.canvas, wx, wy) else {
                shared.drag.set(None);
                return;
            };
            let tool = shared.doc.borrow().tool;
            match tool {
                Tool::Brush => {
                    shared.drag.set(Some(DragState::Brush { last: point }));
                    paint_stroke(&shared, point, point, true);
                }
                Tool::Fill => {
                    shared.drag.set(Some(DragState::Fill { start: point }));
                }
                Tool::Transform => {
                    let base = shared.doc.borrow().transform_offset;
                    shared
                        .drag
                        .set(Some(DragState::Transform { start: point, base }));
                }
            }
        });
        let weak_update = Rc::downgrade(shared);
        drag.connect_drag_update(move |gesture, dx, dy| {
            let Some(shared) = weak_update.upgrade() else {
                return;
            };
            let Some(state) = shared.drag.get() else {
                return;
            };
            let Some((sx, sy)) = gesture.start_point() else {
                return;
            };
            match state {
                DragState::Brush { last } => {
                    let Some(current) =
                        canvas_point_clamped(&shared.canvas, sx + dx, sy + dy)
                    else {
                        return;
                    };
                    paint_stroke(&shared, last, current, false);
                    shared
                        .drag
                        .set(Some(DragState::Brush { last: current }));
                }
                DragState::Transform { start, base } => {
                    let Some(current) =
                        canvas_point_clamped(&shared.canvas, sx + dx, sy + dy)
                    else {
                        return;
                    };
                    let offset = (base.0 + current.0 - start.0, base.1 + current.1 - start.1);
                    shared.doc.borrow_mut().transform_offset = offset;
                    update_transform_label(&shared);
                    shared.canvas.queue_draw();
                }
                DragState::Fill { .. } => {}
            }
        });
        let weak_end = Rc::downgrade(shared);
        drag.connect_drag_end(move |_, _, _| {
            let Some(shared) = weak_end.upgrade() else {
                return;
            };
            let Some(state) = shared.drag.take() else {
                return;
            };
            match state {
                DragState::Fill { start } => {
                    let result = fill_at(&shared, start);
                    match result {
                        Ok(message) => set_status(&shared, &message),
                        Err(message) => set_status(&shared, &message),
                    }
                }
                DragState::Brush { .. } => {
                    let doc = shared.doc.borrow();
                    let name = doc
                        .layers
                        .get(doc.active)
                        .map(|layer| layer.name.as_str())
                        .unwrap_or("layer");
                    let message = format!(
                        "Brush stroke on {name} · {:.0} px · {:.0}% opacity.",
                        doc.brush_size,
                        doc.brush_opacity * 100.0
                    );
                    drop(doc);
                    set_status(&shared, &message);
                }
                DragState::Transform { .. } => {
                    set_status(
                        &shared,
                        "Transform preview — choose Apply to commit or Cancel to discard.",
                    );
                }
            }
        });
        shared.canvas.add_controller(drag);
    }
}

fn wire_favorites(shared: &Rc<Shared>, checks: Vec<(QuickAction, CheckButton)>) {
    for (action, check) in checks {
        let weak = Rc::downgrade(shared);
        check.connect_toggled(move |button| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            let index = QuickAction::ALL
                .iter()
                .position(|candidate| *candidate == action);
            if let Some(index) = index {
                shared.doc.borrow_mut().favorites[index] = button.is_active();
            }
        });
    }
}

fn build_layer_rows(shared: &Rc<Shared>) {
    let count = shared.doc.borrow().layers.len();
    for index in (0..count).rev() {
        let (name, visible) = {
            let doc = shared.doc.borrow();
            (doc.layers[index].name.clone(), doc.layers[index].visible)
        };

        let thumbnail = DrawingArea::new();
        thumbnail.add_css_class("paint-layer-thumb");
        thumbnail.set_content_width(46);
        thumbnail.set_content_height(29);
        thumbnail.set_halign(Align::Center);
        thumbnail.set_valign(Align::Center);
        thumbnail.update_property(&[gtk::accessible::Property::Label(&format!(
            "Thumbnail for layer {name}"
        ))]);
        {
            let weak = Rc::downgrade(shared);
            thumbnail.set_draw_func(move |area, cr, width, height| {
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                let doc = shared.doc.borrow();
                let Some(layer) = doc.layers.get(index) else {
                    return;
                };
                draw_thumbnail(
                    cr,
                    area,
                    f64::from(width),
                    f64::from(height),
                    &layer.surface,
                    layer.visible,
                );
            });
        }

        let name_label = Label::new(Some(&name));
        name_label.add_css_class("paint-layer-name");
        name_label.set_halign(Align::Start);
        name_label.set_xalign(0.0);
        name_label.set_hexpand(true);
        name_label.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let select_content = GtkBox::new(Orientation::Horizontal, 8);
        select_content.set_valign(Align::Center);
        select_content.append(&thumbnail);
        select_content.append(&name_label);
        let select_button = Button::new();
        select_button.add_css_class("paint-layer-select");
        select_button.set_child(Some(&select_content));
        select_button.set_hexpand(true);
        select_button.set_tooltip_text(Some(&format!("Select layer {name}")));
        select_button.update_property(&[gtk::accessible::Property::Label(&format!(
            "Select layer {name}"
        ))]);
        {
            let weak = Rc::downgrade(shared);
            select_button.connect_clicked(move |_| {
                if let Some(shared) = weak.upgrade() {
                    select_layer(&shared, index);
                }
            });
        }

        let visibility_icon = Image::from_icon_name(visibility_icon_name(visible));
        let visibility_button = Button::new();
        visibility_button.add_css_class("paint-layer-icon-button");
        visibility_button.set_child(Some(&visibility_icon));
        visibility_button.set_tooltip_text(Some(visibility_tooltip(visible)));
        visibility_button
            .update_property(&[gtk::accessible::Property::Label(&visibility_label(
                &name, visible,
            ))]);
        {
            let weak = Rc::downgrade(shared);
            visibility_button.connect_clicked(move |_| {
                if let Some(shared) = weak.upgrade() {
                    toggle_layer_visibility(&shared, index);
                }
            });
        }

        let menu_button = Button::new();
        menu_button.add_css_class("paint-layer-icon-button");
        menu_button.set_child(Some(&Image::from_icon_name("view-more-symbolic")));
        menu_button.set_tooltip_text(Some("Layer actions"));
        menu_button.update_property(&[gtk::accessible::Property::Label(&format!(
            "Layer actions for {name}"
        ))]);

        let row_root = GtkBox::new(Orientation::Horizontal, 2);
        row_root.add_css_class("paint-layer-row");
        row_root.set_valign(Align::Center);
        row_root.append(&visibility_button);
        row_root.append(&select_button);
        row_root.append(&menu_button);

        {
            let weak = Rc::downgrade(shared);
            let anchor = row_root.clone();
            menu_button.connect_clicked(move |_| {
                if let Some(shared) = weak.upgrade() {
                    open_layer_menu(&shared, index, &anchor, None);
                }
            });
        }
        {
            let weak = Rc::downgrade(shared);
            let click = GestureClick::new();
            click.set_button(gdk::BUTTON_SECONDARY);
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let anchor = row_root.clone();
            click.connect_pressed(move |gesture, _, x, y| {
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                gesture.set_state(gtk::EventSequenceState::Claimed);
                open_layer_menu(&shared, index, &anchor, Some((x, y)));
            });
            row_root.add_controller(click);
        }

        shared.layer_list.append(&row_root);
        shared.layer_rows.borrow_mut().push(LayerRow {
            index,
            root: row_root,
            thumbnail,
            visibility_button,
            visibility_icon,
        });
    }
}

fn open_layer_menu(
    shared: &Rc<Shared>,
    index: usize,
    anchor: &impl IsA<gtk::Widget>,
    point: Option<(f64, f64)>,
) {
    close_active_layer_menu(&shared.active_layer_menu);
    let (name, visible) = {
        let doc = shared.doc.borrow();
        match doc.layers.get(index) {
            Some(layer) => (layer.name.clone(), layer.visible),
            None => return,
        }
    };

    let popover = Popover::new();
    popover.set_has_arrow(false);
    let body = context_menu::body();
    let popover_for_rows = popover.clone();

    let row = context_item(&format!("Select {name}"), None);
    {
        let popover = popover_for_rows.clone();
        let weak = Rc::downgrade(shared);
        row.connect_clicked(move |_| {
            popover.popdown();
            if let Some(shared) = weak.upgrade() {
                select_layer(&shared, index);
            }
        });
    }
    body.append(&row);

    let row = context_item(
        if visible {
            "Hide layer"
        } else {
            "Show layer"
        },
        None,
    );
    {
        let popover = popover_for_rows.clone();
        let weak = Rc::downgrade(shared);
        row.connect_clicked(move |_| {
            popover.popdown();
            if let Some(shared) = weak.upgrade() {
                toggle_layer_visibility(&shared, index);
            }
        });
    }
    body.append(&row);

    let row = context_item("Clear layer", None);
    row.add_css_class("tupai-context-destructive");
    {
        let popover = popover_for_rows.clone();
        let weak = Rc::downgrade(shared);
        row.connect_clicked(move |_| {
            popover.popdown();
            if let Some(shared) = weak.upgrade() {
                clear_layer(&shared, index);
            }
        });
    }
    body.append(&row);

    body.append(&Separator::new(Orientation::Horizontal));

    let row = context_item("Duplicate layer — placeholder", None);
    {
        let popover = popover_for_rows.clone();
        let weak = Rc::downgrade(shared);
        row.connect_clicked(move |_| {
            popover.popdown();
            if let Some(shared) = weak.upgrade() {
                set_status(
                    &shared,
                    "Placeholder: duplicating layers is not implemented in this prototype.",
                );
            }
        });
    }
    body.append(&row);

    let row = context_item("Delete layer — placeholder", None);
    {
        let popover = popover_for_rows;
        let weak = Rc::downgrade(shared);
        row.connect_clicked(move |_| {
            popover.popdown();
            if let Some(shared) = weak.upgrade() {
                set_status(
                    &shared,
                    "Placeholder: deleting layers is not implemented in this prototype.",
                );
            }
        });
    }
    body.append(&row);

    context_menu::install(&popover, &body);
    popover.set_child(Some(&body));
    popover.set_parent(anchor);
    if let Some((x, y)) = point {
        popover.set_pointing_to(Some(&Rectangle::new(
            x.round() as i32,
            y.round() as i32,
            1,
            1,
        )));
    }

    *shared.active_layer_menu.borrow_mut() = Some(popover.clone());
    let slot = Rc::clone(&shared.active_layer_menu);
    popover.connect_closed(move |popover| {
        let ours = slot
            .borrow()
            .as_ref()
            .is_some_and(|active| active == popover);
        if ours {
            slot.borrow_mut().take();
        }
        if popover.parent().is_some() {
            popover.unparent();
        }
    });
    context_menu::present(&popover, &body);
}

fn close_active_layer_menu(slot: &Rc<RefCell<Option<Popover>>>) {
    let active = slot.borrow_mut().take();
    if let Some(popover) = active {
        popover.popdown();
        if popover.parent().is_some() && !popover.is_mapped() {
            popover.unparent();
        }
    }
}

fn context_item(label: &str, accel: Option<&str>) -> Button {
    let row = GtkBox::new(Orientation::Horizontal, 0);
    row.set_can_target(false);
    let text = Label::new(Some(label));
    text.set_halign(Align::Start);
    text.set_hexpand(true);
    text.set_focusable(false);
    text.set_can_target(false);
    row.append(&text);
    if let Some(accel) = accel {
        let hint = Label::new(Some(accel));
        hint.add_css_class("tupai-menu-accel");
        hint.set_halign(Align::End);
        hint.set_focusable(false);
        hint.set_can_target(false);
        row.append(&hint);
    }
    context_menu::item(&row)
}

fn open_quick_menu(shared: &Rc<Shared>, x: f64, y: f64) {
    while let Some(child) = shared.quick_body.first_child() {
        child.unparent();
    }
    let favorites = shared.doc.borrow().favorites;
    let mut shown = 0usize;
    for (index, action) in QuickAction::ALL.iter().enumerate() {
        if !favorites[index] {
            continue;
        }
        shown += 1;
        let row = context_item(action.label(), None);
        let popover = shared.quick_popover.clone();
        let weak = Rc::downgrade(shared);
        let action = *action;
        row.connect_clicked(move |_| {
            popover.popdown();
            if let Some(shared) = weak.upgrade() {
                perform_quick_action(&shared, action);
            }
        });
        shared.quick_body.append(&row);
    }
    if shown == 0 {
        let empty = Label::new(Some("No favorites selected — add them in the Inspector"));
        empty.add_css_class("tupai-caption");
        empty.set_margin_top(6);
        empty.set_margin_bottom(6);
        empty.set_margin_start(10);
        empty.set_margin_end(10);
        shared.quick_body.append(&empty);
    }
    shared.quick_popover.set_pointing_to(Some(&Rectangle::new(
        x.round() as i32,
        y.round() as i32,
        1,
        1,
    )));
    context_menu::present(&shared.quick_popover, &shared.quick_body);
}

fn perform_quick_action(shared: &Shared, action: QuickAction) {
    match action {
        QuickAction::Brush => select_tool(shared, Tool::Brush),
        QuickAction::Fill => select_tool(shared, Tool::Fill),
        QuickAction::Transform => select_tool(shared, Tool::Transform),
        QuickAction::ToggleInspector => {
            let collapsed = !shared.inspector.is_collapsed();
            shared.inspector.set_collapsed(collapsed);
            set_status(
                shared,
                if collapsed {
                    "Inspector collapsed — use the header arrow to expand it."
                } else {
                    "Inspector expanded."
                },
            );
        }
        QuickAction::CanvasFocus => {
            let next = !shared.focus_mode.get();
            set_focus_mode(shared, next);
        }
    }
}

fn select_tool(shared: &Shared, tool: Tool) {
    if shared.tool_rail.selected().as_deref() != Some(tool.id()) {
        shared.tool_rail.select(tool.id());
    } else {
        apply_tool(shared, tool);
    }
}

fn set_focus_mode(shared: &Shared, focus: bool) {
    if shared.focus_mode.replace(focus) == focus {
        return;
    }
    if focus {
        shared.options_bar.set_visible(false);
        shared.tool_rail.widget().set_visible(false);
        shared.inspector.widget().set_visible(false);
        shared.status_bar.set_visible(false);
        shared.focus_exit_button.set_visible(true);
        shared
            .focus_button_icon
            .set_icon_name(Some("view-restore-symbolic"));
        shared
            .focus_button
            .set_tooltip_text(Some("Exit canvas focus (Esc)"));
        shared
            .focus_button
            .update_property(&[gtk::accessible::Property::Label("Exit canvas focus")]);
        shared
            .window
            .header()
            .set_subtitle(Some("Canvas focus · Esc exits"));
    } else {
        shared.options_bar.set_visible(true);
        shared.tool_rail.widget().set_visible(true);
        shared.inspector.widget().set_visible(true);
        shared.status_bar.set_visible(true);
        shared.focus_exit_button.set_visible(false);
        shared
            .focus_button_icon
            .set_icon_name(Some("view-fullscreen-symbolic"));
        shared
            .focus_button
            .set_tooltip_text(Some("Focus canvas (F9)"));
        shared
            .focus_button
            .update_property(&[gtk::accessible::Property::Label("Focus canvas")]);
        shared
            .window
            .header()
            .set_subtitle(Some("Sample document · 3 layers"));
    }
    shared.canvas.queue_draw();
}

fn set_status(shared: &Shared, text: &str) {
    shared.status_label.set_label(text);
}

fn update_doc_subtitle(shared: &Shared) {
    let count = shared.doc.borrow().layers.len();
    if !shared.focus_mode.get() {
        shared
            .window
            .header()
            .set_subtitle(Some(&format!("Sample document · {count} layers")));
    }
}

fn update_transform_label(shared: &Shared) {
    let doc = shared.doc.borrow();
    let name = doc
        .layers
        .get(doc.active)
        .map(|layer| layer.name.as_str())
        .unwrap_or("layer");
    let (dx, dy) = doc.transform_offset;
    shared.transform_label.set_label(&format!(
        "Drag on the canvas to move “{name}” · offset {dx:.0}, {dy:.0} px"
    ));
}

fn update_layer_selection(shared: &Shared) {
    let active = shared.doc.borrow().active;
    for row in shared.layer_rows.borrow().iter() {
        if row.index == active {
            row.root.add_css_class(style::SELECTED);
        } else {
            row.root.remove_css_class(style::SELECTED);
        }
    }
}

fn select_layer(shared: &Shared, index: usize) {
    let name = {
        let mut doc = shared.doc.borrow_mut();
        let Some(layer) = doc.layers.get(index) else {
            return;
        };
        let changed = doc.active != index;
        let name = layer.name.clone();
        doc.active = index;
        if changed {
            doc.transform_offset = (0.0, 0.0);
        }
        name
    };
    update_layer_selection(shared);
    update_transform_label(shared);
    shared.canvas.queue_draw();
    set_status(shared, &format!("Active layer: {name}."));
}

fn toggle_layer_visibility(shared: &Shared, index: usize) {
    let Some((visible, name)) = ({
        let mut doc = shared.doc.borrow_mut();
        match doc.layers.get_mut(index) {
            Some(layer) => {
                layer.visible = !layer.visible;
                Some((layer.visible, layer.name.clone()))
            }
            None => None,
        }
    }) else {
        return;
    };
    if let Some(row) = shared.layer_rows.borrow().iter().find(|row| row.index == index) {
        row.visibility_icon
            .set_icon_name(Some(visibility_icon_name(visible)));
        row.visibility_button
            .set_tooltip_text(Some(visibility_tooltip(visible)));
        row.visibility_button
            .update_property(&[gtk::accessible::Property::Label(&visibility_label(
                &name, visible,
            ))]);
        row.thumbnail.queue_draw();
    }
    shared.canvas.queue_draw();
    set_status(
        shared,
        &format!(
            "Layer {name} {}.",
            if visible { "shown" } else { "hidden" }
        ),
    );
}

fn clear_layer(shared: &Shared, index: usize) {
    let name = {
        let mut doc = shared.doc.borrow_mut();
        let Some(layer) = doc.layers.get_mut(index) else {
            return;
        };
        let name = layer.name.clone();
        match new_canvas_surface() {
            Some(surface) => layer.surface = surface,
            None => {
                drop(doc);
                set_status(shared, "Could not allocate a surface for layer clear.");
                return;
            }
        }
        if doc.active == index {
            doc.transform_offset = (0.0, 0.0);
        }
        name
    };
    if let Some(row) = shared.layer_rows.borrow().iter().find(|row| row.index == index) {
        row.thumbnail.queue_draw();
    }
    update_transform_label(shared);
    shared.canvas.queue_draw();
    set_status(shared, &format!("Cleared layer {name}."));
}

fn visibility_icon_name(visible: bool) -> &'static str {
    if visible {
        "view-reveal-symbolic"
    } else {
        "view-conceal-symbolic"
    }
}

fn visibility_tooltip(visible: bool) -> &'static str {
    if visible {
        "Hide layer"
    } else {
        "Show layer"
    }
}

fn visibility_label(name: &str, visible: bool) -> String {
    if visible {
        format!("Hide layer {name}")
    } else {
        format!("Show layer {name}")
    }
}

fn option_title(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("paint-options-title");
    label.set_valign(Align::Center);
    label
}

fn scale_group(
    label: &str,
    accessible: &str,
    min: f64,
    max: f64,
    step: f64,
    value: f64,
    width: i32,
) -> (GtkBox, Scale, Label) {
    let group = GtkBox::new(Orientation::Horizontal, 4);
    group.set_valign(Align::Center);
    let text = Label::new(Some(label));
    text.add_css_class("paint-option-label");
    text.set_valign(Align::Center);

    let scale = Scale::with_range(Orientation::Horizontal, min, max, step);
    scale.set_draw_value(false);
    scale.set_digits(0);
    scale.set_size_request(width, -1);
    scale.set_hexpand(false);
    scale.set_valign(Align::Center);
    scale.set_value(value);
    scale.update_property(&[gtk::accessible::Property::Label(accessible)]);
    scale.set_tooltip_text(Some(accessible));

    let value_label = Label::new(Some(""));
    value_label.add_css_class("paint-option-value");
    value_label.set_valign(Align::Center);
    value_label.set_xalign(1.0);

    group.append(&text);
    group.append(&scale);
    group.append(&value_label);
    (group, scale, value_label)
}

// ------------------------------------------------------------------ canvas

fn view_transform(width: f64, height: f64) -> ViewTransform {
    let margin = 24.0_f64.min(width.min(height) * 0.1);
    let available_w = (width - margin * 2.0).max(1.0);
    let available_h = (height - margin * 2.0).max(1.0);
    let scale = (available_w / f64::from(CANVAS_W))
        .min(available_h / f64::from(CANVAS_H))
        .max(0.01);
    let drawn_w = f64::from(CANVAS_W) * scale;
    let drawn_h = f64::from(CANVAS_H) * scale;
    ViewTransform {
        x: (width - drawn_w) / 2.0,
        y: (height - drawn_h) / 2.0,
        scale,
    }
}

fn canvas_point(canvas: &DrawingArea, widget_x: f64, widget_y: f64) -> Option<(f64, f64)> {
    let width = f64::from(canvas.width());
    let height = f64::from(canvas.height());
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let view = view_transform(width, height);
    let x = (widget_x - view.x) / view.scale;
    let y = (widget_y - view.y) / view.scale;
    if x >= 0.0 && y >= 0.0 && x <= f64::from(CANVAS_W) && y <= f64::from(CANVAS_H) {
        Some((x, y))
    } else {
        None
    }
}

fn canvas_point_clamped(
    canvas: &DrawingArea,
    widget_x: f64,
    widget_y: f64,
) -> Option<(f64, f64)> {
    let width = f64::from(canvas.width());
    let height = f64::from(canvas.height());
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let view = view_transform(width, height);
    let x = ((widget_x - view.x) / view.scale).clamp(0.0, f64::from(CANVAS_W));
    let y = ((widget_y - view.y) / view.scale).clamp(0.0, f64::from(CANVAS_H));
    Some((x, y))
}

fn draw_canvas(
    shared: &Shared,
    area: &DrawingArea,
    cr: &cairo::Context,
    width: i32,
    height: i32,
) {
    let w = f64::from(width);
    let h = f64::from(height);
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let view = view_transform(w, h);
    let canvas_w = f64::from(CANVAS_W) * view.scale;
    let canvas_h = f64::from(CANVAS_H) * view.scale;

    // Soft drop shadow behind the canvas.
    cr.save().ok();
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.22);
    cr.rectangle(view.x + 3.0, view.y + 5.0, canvas_w, canvas_h);
    let _ = cr.fill();
    cr.restore().ok();

    paint_checkerboard(cr, view.x, view.y, canvas_w, canvas_h);

    let doc = shared.doc.borrow();
    cr.save().ok();
    cr.rectangle(view.x, view.y, canvas_w, canvas_h);
    cr.clip();
    for (index, layer) in doc.layers.iter().enumerate() {
        if !layer.visible {
            continue;
        }
        let (dx, dy) = if doc.tool == Tool::Transform && index == doc.active {
            doc.transform_offset
        } else {
            (0.0, 0.0)
        };
        cr.save().ok();
        cr.translate(
            view.x + dx * view.scale,
            view.y + dy * view.scale,
        );
        cr.scale(view.scale, view.scale);
        let _ = cr.set_source_surface(&layer.surface, 0.0, 0.0);
        let _ = cr.paint();
        cr.restore().ok();
    }
    cr.restore().ok();

    // Canvas hairline border.
    cr.save().ok();
    cr.set_line_width(1.0);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.35);
    cr.rectangle(
        view.x + 0.5,
        view.y + 0.5,
        (canvas_w - 1.0).max(0.0),
        (canvas_h - 1.0).max(0.0),
    );
    let _ = cr.stroke();
    cr.restore().ok();

    if doc.tool == Tool::Transform
        && (doc.transform_offset.0.abs() > 0.01 || doc.transform_offset.1.abs() > 0.01)
    {
        let ox = view.x + doc.transform_offset.0 * view.scale;
        let oy = view.y + doc.transform_offset.1 * view.scale;
        cr.save().ok();
        cr.set_dash(&[6.0, 4.0], 0.0);
        cr.set_line_width(2.5);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.92);
        cr.rectangle(ox, oy, canvas_w, canvas_h);
        let _ = cr.stroke();
        cr.set_line_width(1.0);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.85);
        cr.rectangle(ox, oy, canvas_w, canvas_h);
        let _ = cr.stroke();
        cr.restore().ok();
    }

    if doc.tool == Tool::Brush
        && let Some((wx, wy)) = shared.hover.get()
    {
        let inside = wx >= view.x
            && wy >= view.y
            && wx <= view.x + canvas_w
            && wy <= view.y + canvas_h;
        if inside {
            let radius = (doc.brush_size * 0.5 * view.scale).max(2.0);
            let color = doc.color;
            cr.save().ok();
            cr.set_line_width(1.5);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.55);
            cr.arc(wx, wy, radius + 1.0, 0.0, TAU);
            let _ = cr.stroke();
            cr.set_source_rgba(
                f64::from(color.r) / 255.0,
                f64::from(color.g) / 255.0,
                f64::from(color.b) / 255.0,
                (color.opacity() * doc.brush_opacity).max(0.25),
            );
            cr.arc(wx, wy, radius, 0.0, TAU);
            let _ = cr.stroke();
            cr.restore().ok();
        }
    }
    let _ = area;
}

fn paint_checkerboard(cr: &cairo::Context, x: f64, y: f64, width: f64, height: f64) {
    cr.save().ok();
    cr.rectangle(x, y, width, height);
    cr.clip();
    let cell = 14.0;
    let mut row = 0usize;
    let mut cy = y;
    while cy < y + height {
        let mut col = 0usize;
        let mut cx = x;
        while cx < x + width {
            if (row + col) % 2 == 0 {
                cr.set_source_rgb(0.95, 0.96, 0.97);
            } else {
                cr.set_source_rgb(0.86, 0.88, 0.91);
            }
            cr.rectangle(cx, cy, cell, cell);
            let _ = cr.fill();
            cx += cell;
            col += 1;
        }
        cy += cell;
        row += 1;
    }
    cr.restore().ok();
}

fn draw_thumbnail(
    cr: &cairo::Context,
    area: &DrawingArea,
    width: f64,
    height: f64,
    surface: &cairo::ImageSurface,
    visible: bool,
) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    paint_checkerboard(cr, 0.0, 0.0, width, height);
    let scale = (width / f64::from(CANVAS_W)).min(height / f64::from(CANVAS_H));
    let draw_w = f64::from(CANVAS_W) * scale;
    let draw_h = f64::from(CANVAS_H) * scale;
    cr.save().ok();
    cr.translate((width - draw_w) / 2.0, (height - draw_h) / 2.0);
    cr.scale(scale, scale);
    let _ = cr.set_source_surface(surface, 0.0, 0.0);
    let alpha = if visible { 1.0 } else { 0.28 };
    let _ = cr.paint_with_alpha(alpha);
    cr.restore().ok();
    cr.save().ok();
    cr.set_line_width(1.0);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.25);
    cr.rectangle(0.5, 0.5, (width - 1.0).max(0.0), (height - 1.0).max(0.0));
    let _ = cr.stroke();
    cr.restore().ok();
    let _ = area;
}

fn paint_stroke(shared: &Shared, from: (f64, f64), to: (f64, f64), dot: bool) {
    let (active, color, size, opacity) = {
        let doc = shared.doc.borrow();
        (doc.active, doc.color, doc.brush_size, doc.brush_opacity)
    };
    let alpha = color.opacity() * opacity;
    if alpha <= 0.0 {
        return;
    }
    let (r, g, b) = (
        f64::from(color.r) / 255.0,
        f64::from(color.g) / 255.0,
        f64::from(color.b) / 255.0,
    );
    {
        let mut doc = shared.doc.borrow_mut();
        let Some(layer) = doc.layers.get_mut(active) else {
            return;
        };
        let Ok(context) = cairo::Context::new(&layer.surface) else {
            return;
        };
        context.set_source_rgba(r, g, b, alpha);
        context.set_line_cap(cairo::LineCap::Round);
        context.set_line_join(cairo::LineJoin::Round);
        if dot {
            context.arc(from.0, from.1, (size * 0.5).max(0.5), 0.0, TAU);
            let _ = context.fill();
        } else {
            context.set_line_width(size.max(1.0));
            context.move_to(from.0, from.1);
            context.line_to(to.0, to.1);
            let _ = context.stroke();
        }
        drop(context);
        layer.surface.flush();
    }
    refresh_thumbnail(shared, active);
    shared.canvas.queue_draw();
}

fn refresh_thumbnail(shared: &Shared, index: usize) {
    if let Some(row) = shared
        .layer_rows
        .borrow()
        .iter()
        .find(|row| row.index == index)
    {
        row.thumbnail.queue_draw();
    }
}

fn apply_transform(shared: &Shared) {
    let (active, offset, name) = {
        let doc = shared.doc.borrow();
        (
            doc.active,
            doc.transform_offset,
            doc.layers
                .get(doc.active)
                .map(|layer| layer.name.clone())
                .unwrap_or_else(|| "layer".to_string()),
        )
    };
    if offset.0.abs() < 0.01 && offset.1.abs() < 0.01 {
        set_status(
            shared,
            "Transform: nothing to apply — drag the canvas to move the layer first.",
        );
        return;
    }
    let result = {
        let mut doc = shared.doc.borrow_mut();
        let Some(layer) = doc.layers.get_mut(active) else {
            return;
        };
        apply_surface_translate(&mut layer.surface, offset.0, offset.1)
    };
    match result {
        Ok(()) => {
            shared.doc.borrow_mut().transform_offset = (0.0, 0.0);
            update_transform_label(shared);
            refresh_thumbnail(shared, active);
            shared.canvas.queue_draw();
            set_status(
                shared,
                &format!(
                    "Transform applied to {name}: offset {:.0}, {:.0} px.",
                    offset.0, offset.1
                ),
            );
        }
        Err(error) => set_status(shared, &format!("Transform failed: {error}")),
    }
}

fn cancel_transform(shared: &Shared) {
    shared.doc.borrow_mut().transform_offset = (0.0, 0.0);
    update_transform_label(shared);
    shared.canvas.queue_draw();
    set_status(shared, "Transform cancelled — preview discarded.");
}

fn apply_surface_translate(
    surface: &mut cairo::ImageSurface,
    dx: f64,
    dy: f64,
) -> Result<(), String> {
    let next = cairo::ImageSurface::create(cairo::Format::ARgb32, CANVAS_W, CANVAS_H)
        .map_err(|error| format!("create surface: {error}"))?;
    {
        let context =
            cairo::Context::new(&next).map_err(|error| format!("create context: {error}"))?;
        context
            .set_source_surface(&*surface, dx, dy)
            .map_err(|error| format!("set source: {error}"))?;
        context.paint().map_err(|error| format!("paint: {error}"))?;
    }
    *surface = next;
    surface.flush();
    Ok(())
}

// ------------------------------------------------------------- flood fill

fn argb32_indices() -> (usize, usize, usize, usize) {
    if cfg!(target_endian = "little") {
        // 0xAARRGGBB in a little-endian word: B, G, R, A.
        (2, 1, 0, 3)
    } else {
        (1, 2, 3, 0)
    }
}

fn premultiply(channel: u8, alpha: u8) -> u8 {
    ((u32::from(channel) * u32::from(alpha) + 127) / 255).min(255) as u8
}

fn surface_pixels(surface: &mut cairo::ImageSurface) -> Result<Vec<u8>, String> {
    let width = surface.width() as usize;
    let height = surface.height() as usize;
    let stride = surface.stride() as usize;
    let (ri, gi, bi, ai) = argb32_indices();
    let data = surface
        .data()
        .map_err(|error| format!("cannot read layer pixels: {error}"))?;
    if width != CANVAS_W as usize || height != CANVAS_H as usize {
        return Err("layer surface has an unexpected size".to_string());
    }
    let mut out = vec![0u8; width * height * 4];
    for y in 0..height {
        for x in 0..width {
            let source = y * stride + x * 4;
            let target = (y * width + x) * 4;
            out[target] = data[source + ri];
            out[target + 1] = data[source + gi];
            out[target + 2] = data[source + bi];
            out[target + 3] = data[source + ai];
        }
    }
    Ok(out)
}

fn composite_visible(layers: &mut [Layer]) -> Result<Vec<u8>, String> {
    let mut composite = vec![0u8; CANVAS_W as usize * CANVAS_H as usize * 4];
    for layer in layers.iter_mut() {
        if !layer.visible {
            continue;
        }
        let source = surface_pixels(&mut layer.surface)?;
        for pixel in 0..composite.len() / 4 {
            let index = pixel * 4;
            let source_alpha = f64::from(source[index + 3]) / 255.0;
            let inverse = 1.0 - source_alpha;
            for channel in 0..3 {
                composite[index + channel] = (f64::from(source[index + channel])
                    + f64::from(composite[index + channel]) * inverse)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
            composite[index + 3] = (f64::from(source[index + 3])
                + f64::from(composite[index + 3]) * inverse)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
    Ok(composite)
}

fn flood_mask(
    reference: &[u8],
    width: usize,
    height: usize,
    start: (usize, usize),
    threshold: u8,
) -> Vec<bool> {
    let mut mask = vec![false; width * height];
    if start.0 >= width || start.1 >= height {
        return mask;
    }
    let start_index = start.1 * width + start.0;
    let target = [
        reference[start_index * 4],
        reference[start_index * 4 + 1],
        reference[start_index * 4 + 2],
        reference[start_index * 4 + 3],
    ];
    let matches = |index: usize| -> bool {
        let offset = index * 4;
        for channel in 0..4 {
            let difference = reference[offset + channel].abs_diff(target[channel]);
            if difference > threshold {
                return false;
            }
        }
        true
    };
    let mut stack = vec![start_index];
    mask[start_index] = true;
    while let Some(index) = stack.pop() {
        let x = index % width;
        let y = index / width;
        let mut push = |neighbor: usize| {
            if !mask[neighbor] && matches(neighbor) {
                mask[neighbor] = true;
                stack.push(neighbor);
            }
        };
        if x > 0 {
            push(index - 1);
        }
        if x + 1 < width {
            push(index + 1);
        }
        if y > 0 {
            push(index - width);
        }
        if y + 1 < height {
            push(index + width);
        }
    }
    mask
}

fn fill_at(shared: &Shared, point: (f64, f64)) -> Result<String, String> {
    let x = point.0.floor() as i32;
    let y = point.1.floor() as i32;
    if x < 0 || y < 0 || x >= CANVAS_W || y >= CANVAS_H {
        return Err("Fill: the click was outside the canvas.".to_string());
    }
    let (active, tolerance, reference, color) = {
        let doc = shared.doc.borrow();
        (
            doc.active,
            doc.fill_tolerance,
            doc.fill_reference,
            doc.color,
        )
    };
    let threshold = ((tolerance.clamp(0.0, 100.0) / 100.0) * 255.0).round() as u8;

    let reference_pixels = {
        let mut doc = shared.doc.borrow_mut();
        match reference {
            FillReference::ActiveLayer => {
                let layer = doc
                    .layers
                    .get_mut(active)
                    .ok_or_else(|| "Fill: no active layer.".to_string())?;
                surface_pixels(&mut layer.surface)?
            }
            FillReference::AllLayers => composite_visible(&mut doc.layers)?,
        }
    };
    let mask = flood_mask(
        &reference_pixels,
        CANVAS_W as usize,
        CANVAS_H as usize,
        (x as usize, y as usize),
        threshold,
    );

    let (ri, gi, bi, ai) = argb32_indices();
    let fill_alpha = color.a;
    let fill_source = [
        premultiply(color.r, fill_alpha),
        premultiply(color.g, fill_alpha),
        premultiply(color.b, fill_alpha),
        fill_alpha,
    ];
    let inverse_alpha = 1.0 - f64::from(fill_alpha) / 255.0;
    let width = CANVAS_W as usize;
    let height = CANVAS_H as usize;

    let (count, layer_name) = {
        let mut doc = shared.doc.borrow_mut();
        let layer = doc
            .layers
            .get_mut(active)
            .ok_or_else(|| "Fill: no active layer.".to_string())?;
        let name = layer.name.clone();
        let stride = layer.surface.stride() as usize;
        let mut data = layer
            .surface
            .data()
            .map_err(|error| format!("cannot write layer pixels: {error}"))?;
        let mut count = 0usize;
        for row in 0..height {
            for col in 0..width {
                let pixel = row * width + col;
                if !mask[pixel] {
                    continue;
                }
                count += 1;
                let offset = row * stride + col * 4;
                if fill_alpha == 255 {
                    data[offset + ri] = fill_source[0];
                    data[offset + gi] = fill_source[1];
                    data[offset + bi] = fill_source[2];
                    data[offset + ai] = 255;
                } else {
                    let channels = [ri, gi, bi];
                    for (source_channel, target_channel) in channels.iter().enumerate() {
                        let destination = data[offset + *target_channel];
                        data[offset + *target_channel] = (f64::from(fill_source[source_channel])
                            + f64::from(destination) * inverse_alpha)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                    }
                    let destination_alpha = data[offset + ai];
                    data[offset + ai] = (f64::from(fill_source[3])
                        + f64::from(destination_alpha) * inverse_alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }
        drop(data);
        layer.surface.flush();
        (count, name)
    };

    refresh_thumbnail(shared, active);
    shared.canvas.queue_draw();
    Ok(format!(
        "Filled {count} px on {layer_name} · tolerance {tolerance:.0}% · reference {}.",
        reference.label()
    ))
}

// -------------------------------------------------------------- sample art

fn new_canvas_surface() -> Option<cairo::ImageSurface> {
    cairo::ImageSurface::create(cairo::Format::ARgb32, CANVAS_W, CANVAS_H).ok()
}

fn build_sample_layers() -> Vec<Layer> {
    let mut layers = Vec::new();
    if let Some(surface) = new_canvas_surface() {
        if let Ok(cr) = cairo::Context::new(&surface) {
            draw_sky_layer(&cr);
        }
        surface.flush();
        layers.push(Layer {
            name: "Sky & sun".to_string(),
            visible: true,
            surface,
        });
    }
    if let Some(surface) = new_canvas_surface() {
        if let Ok(cr) = cairo::Context::new(&surface) {
            draw_hills_layer(&cr);
        }
        surface.flush();
        layers.push(Layer {
            name: "Folded hills".to_string(),
            visible: true,
            surface,
        });
    }
    if let Some(surface) = new_canvas_surface() {
        if let Ok(cr) = cairo::Context::new(&surface) {
            draw_accents_layer(&cr);
        }
        surface.flush();
        layers.push(Layer {
            name: "Ink & accents".to_string(),
            visible: true,
            surface,
        });
    }
    if layers.is_empty() {
        // Keep the document non-empty even if surface allocation fails.
        if let Some(surface) = new_canvas_surface() {
            layers.push(Layer {
                name: "Layer 1".to_string(),
                visible: true,
                surface,
            });
        }
    }
    layers
}

fn draw_sky_layer(cr: &cairo::Context) {
    let w = f64::from(CANVAS_W);
    let h = f64::from(CANVAS_H);
    let sky = cairo::LinearGradient::new(0.0, 0.0, 0.0, h);
    sky.add_color_stop_rgb(0.0, 0.07, 0.13, 0.31);
    sky.add_color_stop_rgb(0.45, 0.29, 0.24, 0.55);
    sky.add_color_stop_rgb(0.78, 0.82, 0.42, 0.46);
    sky.add_color_stop_rgb(1.0, 0.98, 0.67, 0.45);
    cr.set_source(&sky).ok();
    cr.rectangle(0.0, 0.0, w, h);
    let _ = cr.fill();

    // Sun halo and disc.
    let sun_x = 744.0;
    let sun_y = 212.0;
    cr.set_source_rgba(1.0, 0.94, 0.72, 0.10);
    cr.arc(sun_x, sun_y, 168.0, 0.0, TAU);
    let _ = cr.fill();
    cr.set_source_rgba(1.0, 0.93, 0.70, 0.16);
    cr.arc(sun_x, sun_y, 126.0, 0.0, TAU);
    let _ = cr.fill();
    cr.set_source_rgb(1.0, 0.91, 0.68);
    cr.arc(sun_x, sun_y, 88.0, 0.0, TAU);
    let _ = cr.fill();

    // Original constellation: small dots and connecting segments.
    let stars = [
        (118.0, 122.0, 3.0),
        (196.0, 86.0, 2.0),
        (280.0, 150.0, 2.5),
        (342.0, 78.0, 1.6),
        (420.0, 132.0, 2.2),
        (92.0, 232.0, 1.8),
        (240.0, 262.0, 1.6),
        (498.0, 82.0, 2.0),
    ];
    cr.set_source_rgba(1.0, 0.97, 0.88, 0.86);
    for (x, y, radius) in stars {
        cr.arc(x, y, radius, 0.0, TAU);
        let _ = cr.fill();
    }
    cr.set_line_width(1.0);
    cr.set_source_rgba(1.0, 0.97, 0.88, 0.35);
    cr.move_to(118.0, 122.0);
    cr.line_to(196.0, 86.0);
    cr.line_to(280.0, 150.0);
    cr.move_to(342.0, 78.0);
    cr.line_to(420.0, 132.0);
    cr.line_to(498.0, 82.0);
    let _ = cr.stroke();

    // Thin orbit ring around the sun.
    cr.set_line_width(2.0);
    cr.set_dash(&[4.0, 10.0], 0.0);
    cr.set_source_rgba(1.0, 0.96, 0.86, 0.45);
    cr.arc(sun_x, sun_y, 118.0, 0.0, TAU);
    let _ = cr.stroke();
    cr.set_dash(&[], 0.0);
}

fn draw_hills_layer(cr: &cairo::Context) {
    let w = f64::from(CANVAS_W);
    let h = f64::from(CANVAS_H);

    // Distant plum ridge.
    cr.set_source_rgb(0.34, 0.28, 0.49);
    cr.move_to(0.0, 420.0);
    cr.curve_to(180.0, 330.0, 280.0, 390.0, 420.0, 348.0);
    cr.curve_to(560.0, 306.0, 660.0, 388.0, 800.0, 356.0);
    cr.curve_to(900.0, 332.0, 982.0, 374.0, w, 352.0);
    cr.line_to(w, h);
    cr.line_to(0.0, h);
    cr.close_path();
    let _ = cr.fill();

    // Mid teal ridge with a light rim.
    let mid = cairo::LinearGradient::new(0.0, 360.0, 0.0, 640.0);
    mid.add_color_stop_rgb(0.0, 0.22, 0.52, 0.53);
    mid.add_color_stop_rgb(1.0, 0.12, 0.34, 0.42);
    cr.set_source(&mid).ok();
    cr.move_to(0.0, 492.0);
    cr.curve_to(160.0, 452.0, 310.0, 520.0, 470.0, 476.0);
    cr.curve_to(620.0, 436.0, 760.0, 510.0, 880.0, 472.0);
    cr.curve_to(950.0, 450.0, 1000.0, 466.0, w, 462.0);
    cr.line_to(w, h);
    cr.line_to(0.0, h);
    cr.close_path();
    let _ = cr.fill();
    cr.set_line_width(2.0);
    cr.set_source_rgba(0.84, 0.96, 0.90, 0.28);
    cr.move_to(0.0, 492.0);
    cr.curve_to(160.0, 452.0, 310.0, 520.0, 470.0, 476.0);
    cr.curve_to(620.0, 436.0, 760.0, 510.0, 880.0, 472.0);
    cr.curve_to(950.0, 450.0, 1000.0, 466.0, w, 462.0);
    let _ = cr.stroke();

    // Deep foreground ridge.
    cr.set_source_rgb(0.07, 0.23, 0.32);
    cr.move_to(0.0, 588.0);
    cr.curve_to(140.0, 552.0, 280.0, 612.0, 430.0, 584.0);
    cr.curve_to(600.0, 552.0, 720.0, 612.0, 880.0, 578.0);
    cr.curve_to(950.0, 562.0, 1000.0, 574.0, w, 568.0);
    cr.line_to(w, h);
    cr.line_to(0.0, h);
    cr.close_path();
    let _ = cr.fill();

    // Winding river catching the sunset.
    cr.set_source_rgba(0.98, 0.83, 0.63, 0.86);
    cr.move_to(462.0, 470.0);
    cr.curve_to(420.0, 520.0, 520.0, 548.0, 468.0, 594.0);
    cr.curve_to(444.0, 616.0, 490.0, 632.0, 520.0, 644.0);
    cr.line_to(610.0, 644.0);
    cr.curve_to(560.0, 618.0, 520.0, 602.0, 544.0, 566.0);
    cr.curve_to(574.0, 526.0, 500.0, 504.0, 504.0, 470.0);
    cr.close_path();
    let _ = cr.fill();
}

fn draw_accents_layer(cr: &cairo::Context) {
    // Clouds: original double-arc ink strokes.
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_width(3.0);
    cr.set_source_rgba(1.0, 0.97, 0.90, 0.72);
    for (x, y, span) in [(132.0, 300.0, 64.0), (252.0, 238.0, 48.0), (586.0, 148.0, 56.0)] {
        cr.move_to(x, y);
        cr.curve_to(x + span * 0.25, y - 16.0, x + span * 0.5, y - 16.0, x + span * 0.55, y);
        cr.curve_to(x + span * 0.68, y - 11.0, x + span * 0.86, y - 11.0, x + span, y);
        let _ = cr.stroke();
    }

    // Birds near the sun.
    cr.set_line_width(2.2);
    cr.set_source_rgba(1.0, 0.97, 0.90, 0.82);
    for (x, y, size) in [(596.0, 250.0, 12.0), (640.0, 226.0, 9.0), (678.0, 282.0, 10.0)] {
        cr.move_to(x - size, y);
        cr.curve_to(x - size * 0.4, y - size * 0.75, x - size * 0.1, y - size * 0.2, x, y);
        cr.curve_to(x + size * 0.1, y - size * 0.2, x + size * 0.4, y - size * 0.75, x + size, y);
        let _ = cr.stroke();
    }

    // Stylized foreground pines (left): three stacked triangles each.
    let pines = [
        (104.0, 580.0, 132.0, (0.91, 0.42, 0.33), (0.98, 0.73, 0.42)),
        (196.0, 602.0, 102.0, (0.95, 0.55, 0.36), (0.99, 0.80, 0.52)),
        (288.0, 590.0, 116.0, (0.87, 0.34, 0.38), (0.98, 0.68, 0.44)),
    ];
    for (x, base_y, height, lower, upper) in pines {
        cr.set_source_rgb(0.12, 0.16, 0.22);
        cr.rectangle(x - 4.0, base_y - height * 0.26, 8.0, height * 0.26);
        let _ = cr.fill();
        for (tier, color) in [(0.0, lower), (0.18, upper)] {
            let top = base_y - height * (0.58 + tier * 0.5);
            let half = height * (0.24 - tier * 0.06);
            cr.set_source_rgb(color.0, color.1, color.2);
            cr.move_to(x, top);
            cr.line_to(x + half, top + height * 0.34);
            cr.line_to(x - half, top + height * 0.34);
            cr.close_path();
            let _ = cr.fill();
        }
    }

    // Geometric sailboat on the river.
    cr.set_source_rgb(0.16, 0.14, 0.24);
    cr.move_to(738.0, 552.0);
    cr.line_to(832.0, 552.0);
    cr.line_to(810.0, 578.0);
    cr.line_to(758.0, 578.0);
    cr.close_path();
    let _ = cr.fill();
    cr.set_line_width(3.0);
    cr.set_source_rgb(0.98, 0.93, 0.80);
    cr.move_to(782.0, 548.0);
    cr.line_to(782.0, 486.0);
    let _ = cr.stroke();
    cr.set_source_rgb(0.99, 0.88, 0.67);
    cr.move_to(786.0, 492.0);
    cr.line_to(824.0, 540.0);
    cr.line_to(786.0, 540.0);
    cr.close_path();
    let _ = cr.fill();
    cr.set_source_rgba(0.96, 0.44, 0.35, 0.95);
    cr.move_to(778.0, 500.0);
    cr.line_to(750.0, 540.0);
    cr.line_to(778.0, 540.0);
    cr.close_path();
    let _ = cr.fill();

    // Ink contours along the river and foreground.
    cr.set_line_width(2.0);
    cr.set_source_rgba(0.96, 0.97, 0.92, 0.72);
    cr.move_to(488.0, 520.0);
    cr.curve_to(520.0, 536.0, 556.0, 548.0, 594.0, 552.0);
    cr.move_to(474.0, 604.0);
    cr.curve_to(510.0, 616.0, 548.0, 624.0, 584.0, 628.0);
    let _ = cr.stroke();

    // Scattered accent dots.
    cr.set_source_rgba(0.98, 0.82, 0.48, 0.92);
    for (x, y, radius) in [
        (372.0, 560.0, 5.0),
        (398.0, 542.0, 3.0),
        (882.0, 506.0, 4.5),
        (912.0, 528.0, 3.0),
        (660.0, 308.0, 4.0),
    ] {
        cr.arc(x, y, radius, 0.0, TAU);
        let _ = cr.fill();
    }
}

fn tool_glyph(tool: Tool) -> DrawingArea {
    let area = DrawingArea::new();
    area.set_content_width(22);
    area.set_content_height(22);
    area.set_halign(Align::Center);
    area.set_valign(Align::Center);
    area.set_can_target(false);
    area.set_draw_func(move |area, cr, width, height| {
        let color = area.color();
        let _ = cr.save();
        cr.scale(f64::from(width) / 22.0, f64::from(height) / 22.0);
        cr.set_source_rgba(
            f64::from(color.red()),
            f64::from(color.green()),
            f64::from(color.blue()),
            f64::from(color.alpha()),
        );
        cr.set_line_cap(cairo::LineCap::Round);
        cr.set_line_join(cairo::LineJoin::Round);
        match tool {
            Tool::Brush => {
                cr.set_line_width(3.2);
                cr.move_to(5.5, 16.5);
                cr.line_to(13.0, 9.0);
                let _ = cr.stroke();
                cr.move_to(12.2, 7.6);
                cr.curve_to(15.0, 5.0, 18.2, 7.4, 15.0, 10.4);
                cr.close_path();
                let _ = cr.fill();
            }
            Tool::Fill => {
                cr.set_line_width(2.0);
                cr.move_to(11.0, 3.6);
                cr.curve_to(8.5, 8.0, 5.0, 11.2, 5.0, 14.4);
                cr.curve_to(5.0, 17.8, 7.8, 19.8, 11.0, 19.8);
                cr.curve_to(14.2, 19.8, 17.0, 17.8, 17.0, 14.4);
                cr.curve_to(17.0, 11.2, 13.5, 8.0, 11.0, 3.6);
                cr.close_path();
                let _ = cr.stroke();
                cr.arc(11.0, 15.0, 2.3, 0.0, TAU);
                let _ = cr.fill();
            }
            Tool::Transform => {
                cr.set_line_width(2.0);
                cr.move_to(4.0, 9.5);
                cr.line_to(4.0, 4.0);
                cr.line_to(9.5, 4.0);
                cr.move_to(12.5, 4.0);
                cr.line_to(18.0, 4.0);
                cr.line_to(18.0, 9.5);
                cr.move_to(18.0, 12.5);
                cr.line_to(18.0, 18.0);
                cr.line_to(12.5, 18.0);
                cr.move_to(9.5, 18.0);
                cr.line_to(4.0, 18.0);
                cr.line_to(4.0, 12.5);
                let _ = cr.stroke();
                cr.move_to(8.0, 14.0);
                cr.line_to(14.0, 8.0);
                let _ = cr.stroke();
                cr.move_to(14.0, 8.0);
                cr.line_to(10.4, 8.4);
                cr.move_to(14.0, 8.0);
                cr.line_to(13.6, 11.6);
                let _ = cr.stroke();
            }
        }
        let _ = cr.restore();
    });
    area
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_transform_fits_and_centres_the_canvas() {
        let view = view_transform(800.0, 600.0);
        assert!(view.scale > 0.0);
        let drawn_w = f64::from(CANVAS_W) * view.scale;
        let drawn_h = f64::from(CANVAS_H) * view.scale;
        assert!(drawn_w <= 800.0 - 48.0 + 0.01);
        assert!(drawn_h <= 600.0 - 48.0 + 0.01);
        assert!((view.x + drawn_w / 2.0 - 400.0).abs() < 0.01);
        assert!((view.y + drawn_h / 2.0 - 300.0).abs() < 0.01);
    }

    #[test]
    fn flood_mask_respects_tolerance_and_neighbours() {
        // 3x2 image: a 2x2 left block is (10,10,10,255), the right column is
        // (40,40,40,255).
        let mut pixels = vec![0u8; 3 * 2 * 4];
        for pixel in [0usize, 1, 3, 4] {
            pixels[pixel * 4..pixel * 4 + 4].copy_from_slice(&[10, 10, 10, 255]);
        }
        for pixel in [2usize, 5] {
            pixels[pixel * 4..pixel * 4 + 4].copy_from_slice(&[40, 40, 40, 255]);
        }
        // Left region is 2x2 (pixels 0,1,3,4); right column is separate.
        let mask = flood_mask(&pixels, 3, 2, (0, 0), 0);
        assert_eq!(
            mask,
            vec![true, true, false, true, true, false],
            "exact tolerance stays inside the equal-colour region"
        );
        let mask = flood_mask(&pixels, 3, 2, (0, 0), 30);
        assert!(mask.iter().all(|selected| *selected), "30+ difference fills all");
    }

    #[test]
    fn drawing_color_round_trips_through_premultiply() {
        assert_eq!(premultiply(255, 128), 128);
        assert_eq!(premultiply(0, 0), 0);
        assert_eq!(premultiply(255, 255), 255);
    }
}
