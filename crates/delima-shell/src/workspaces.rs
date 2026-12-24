//! Workspace overview: a single continuous, horizontally joined strip of
//! workspace cells (`[ WS 1 | WS 2 | WS 3 | WS 4 ... ]`) drawing live miniature
//! previews of windows across the desktop strip.
//!
//! The strip mirrors the compositor's continuous `world_x` strip: clicking a
//! cell switches workspaces, clicking a miniature focuses its window, `+` adds
//! a workspace, and `×` (or a right-click on a cell) removes one. Windows
//! dragged across a workspace edge visibly span across the `1px` divider.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

use gtk::cairo;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DrawingArea, EventControllerScroll, EventControllerScrollFlags,
    Fixed, GestureClick, Image, Orientation, Overlay, PropagationPhase, ScrolledWindow,
};

use crate::desktop_apps::{self, DesktopApp, WindowApp};
use crate::pin_state::PinState;
use crate::shell_ui::{glass_box, install_menu_keyboard, surface_popover};
use crate::taskbar::{RunningWindow, WindowFeed};

/// Width of one workspace cell inside the continuous strip, in logical pixels.
pub const CELL_W: i32 = 300;
/// Height of one workspace cell inside the continuous strip, in logical pixels.
pub const CELL_H: i32 = 170;
/// Smallest legible miniature, so a tiny window stays clickable.
const MINI_MIN_W: i32 = 12;
const MINI_MIN_H: i32 = 10;
/// Miniature app icon, hidden when the rectangle cannot hold it.
const MINI_ICON: i32 = 14;

/// What the overview asks the shell to do.
#[derive(Clone)]
pub struct WorkspaceActions {
    /// Switch to the workspace at this `0`-based index.
    pub select: Rc<dyn Fn(usize)>,
    /// Add a workspace after the last one.
    pub add: Rc<dyn Fn()>,
    /// Remove the workspace at this `0`-based index.
    pub remove: Rc<dyn Fn(usize)>,
    /// Focus a window by compositor id.
    pub focus: Rc<dyn Fn(u32)>,
    /// Move window `id` to the `1`-based `workspace`.
    pub move_window: Rc<dyn Fn(u32, usize)>,
    /// Center on the dominant window (`SnapDominant`), shared with the
    /// workspace indicator's middle-click.
    pub snap: Rc<dyn Fn()>,
}

impl WorkspaceActions {
    /// Builds the action set.
    pub fn new(
        select: impl Fn(usize) + 'static,
        add: impl Fn() + 'static,
        remove: impl Fn(usize) + 'static,
        focus: impl Fn(u32) + 'static,
        move_window: impl Fn(u32, usize) + 'static,
        snap: impl Fn() + 'static,
    ) -> Self {
        Self {
            select: Rc::new(select),
            add: Rc::new(add),
            remove: Rc::new(remove),
            focus: Rc::new(focus),
            move_window: Rc::new(move_window),
            snap: Rc::new(snap),
        }
    }
}
/// Whether a running window identifies Waydroid by app id or title.
pub(crate) fn is_waydroid_window_record(window: &RunningWindow) -> bool {
    let app_id = window.app_id.trim().to_ascii_lowercase();
    if !app_id.is_empty() {
        return app_id == "waydroid"
            || app_id.starts_with("waydroid.")
            || app_id.starts_with("waydroid-");
    }
    let title = window.title.trim().to_ascii_lowercase();
    title == "waydroid"
        || title.starts_with("waydroid.")
        || title.starts_with("waydroid ")
        || title.starts_with("waydroid-")
        || title.starts_with("waydroid:")
}

/// Whether a live Waydroid window is currently assigned to `workspace`
/// (`1`-based).
pub(crate) fn workspace_has_waydroid_window(windows: &[RunningWindow], workspace: usize) -> bool {
    windows
        .iter()
        .any(|window| window.workspace == workspace && is_waydroid_window_record(window))
}

/// Whether the workspace at `index` (`0`-based) cannot be removed because a
/// Waydroid window lives there.
pub(crate) fn workspace_index_is_immortal(
    windows: &[RunningWindow],
    index: usize,
) -> bool {
    workspace_has_waydroid_window(windows, index + 1)
}

/// One miniature window inside the continuous strip canvas.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MiniWindow {
    id: u32,
    workspace: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    focused: bool,
}

/// Scales all non-minimized windows into the continuous joined strip canvas.
///
/// Pure: each window's workspace-local permille geometry is placed relative to
/// its workspace cell (`(workspace - 1) * CELL_W`), preserving negative or
/// `> 1000` horizontal overhang so a window straddling two workspaces spans
/// across the `1px` divider between them.
fn mini_layout_continuous(windows: &[RunningWindow], workspace_count: usize) -> Vec<MiniWindow> {
    let strip_w = (workspace_count.max(1) as i32) * CELL_W;
    let mut out = Vec::new();
    for window in windows {
        if window.minimized || !(1..=workspace_count).contains(&window.workspace) {
            continue;
        }
        let cell_origin_x = (window.workspace as i32 - 1) * CELL_W;
        let (local_x, local_y, w, h) = window.geometry.scaled(CELL_W, CELL_H);
        let width = w.clamp(MINI_MIN_W, strip_w);
        let height = h.clamp(MINI_MIN_H, CELL_H);
        out.push(MiniWindow {
            id: window.id,
            workspace: window.workspace,
            x: (cell_origin_x + local_x).clamp(0, strip_w - width),
            y: local_y.clamp(0, CELL_H - height),
            width,
            height,
            focused: window.focused,
        });
    }
    out
}

/// The overview's public handle: every listener clones this cheaply.
#[derive(Clone)]
pub struct WorkspaceOverviewHandle {
    inner: Rc<RefCell<OverviewInner>>,
}

struct OverviewInner {
    root: GtkBox,
    #[cfg_attr(not(feature = "layer-shell"), allow(dead_code))]
    strip_card: GtkBox,
    scroller: ScrolledWindow,
    strip_overlay: Overlay,
    /// Keyboard-reachable `SnapDominant` action below the strip.
    center: Button,
    cells: Vec<GtkBox>,
    /// Per-cell wallpaper backdrop, repainted by `refresh_wallpaper`.
    backdrops: Vec<DrawingArea>,
    canvas: Fixed,
    add: Button,
    remove: Button,
    pins: PinState,
    windows: WindowFeed,
    apps: Rc<Vec<DesktopApp>>,
    actions: WorkspaceActions,
    /// Cached downscaled wallpaper surface (`None` = built-in gradient).
    /// Shared with the per-cell draw functions.
    wallpaper: Rc<RefCell<Option<cairo::ImageSurface>>>,
    /// Path the cached surface was decoded from, so a changed wallpaper is
    /// re-decoded while a repeated refresh stays free.
    wallpaper_path: RefCell<Option<PathBuf>>,
    open: Cell<bool>,
    dirty: Cell<bool>,
    /// Live window snapshots by compositor id, with the generation that
    /// produced each one (an older capture never replaces a newer texture).
    thumbnails: RefCell<HashMap<u32, (u64, gtk::gdk::Texture)>>,
}

/// Downscaled wallpaper texture inside each workspace cell: `CELL_W * 2` x
/// `CELL_H * 2` keeps HiDPI crisp without wasting memory, decoded once and
/// reused by every cell (no re-decode per overview toggle).
const BACKDROP_W: i32 = CELL_W * 2;
const BACKDROP_H: i32 = CELL_H * 2;

/// Decodes `path` and downscales it to the backdrop cache size, so a 6K
/// wallpaper never sits in memory just to fill a 180x100 cell.
///
/// The result is a premultiplied ARGB32 surface ready for Cairo: the cell draw
/// functions paint it with a cover fit. `None` when the file is missing or
/// unreadable, so the cells fall back to the built-in gradient.
fn backdrop_surface(path: &PathBuf) -> Option<cairo::ImageSurface> {
    // `preserve_aspect_ratio = false`: the exact cell texture size, so the
    // declared stride always matches the pixbuf's (the cells paint a cover fit
    // anyway, which stretches it back).
    let scaled =
        gtk::gdk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, BACKDROP_W, BACKDROP_H, false)
            .ok()?;
    let (width, height) = (scaled.width(), scaled.height());
    if width <= 0 || height <= 0 {
        return None;
    }
    let channels = scaled.n_channels() as usize;
    let alpha = scaled.has_alpha() && channels == 4;
    if !alpha && channels < 3 {
        return None;
    }
    let (row_stride, dst_stride) = (scaled.rowstride() as usize, width as usize * 4);
    let pixels = scaled.read_pixel_bytes();
    let source = pixels.as_ref();
    let mut data = vec![0u8; dst_stride * height as usize];
    for row in 0..height as usize {
        let start = row * row_stride;
        let source_row = &source[start..start + width as usize * channels];
        let dest_row = &mut data[row * dst_stride..(row + 1) * dst_stride];
        let (dest_pixels, _) = dest_row.as_chunks_mut::<4>();
        for (index, dest) in dest_pixels.iter_mut().enumerate() {
            let (r, g, b, a) = if alpha {
                (
                    source_row[index * 4],
                    source_row[index * 4 + 1],
                    source_row[index * 4 + 2],
                    source_row[index * 4 + 3],
                )
            } else {
                (
                    source_row[index * channels],
                    source_row[index * channels + 1],
                    source_row[index * channels + 2],
                    255,
                )
            };
            // Cairo's ARGB32 is native-endian premultiplied BGRA on little
            // endian, which is the byte order used here.
            let premultiply = |channel: u8| ((u16::from(channel) * u16::from(a) + 127) / 255) as u8;
            dest[0] = premultiply(b);
            dest[1] = premultiply(g);
            dest[2] = premultiply(r);
            dest[3] = a;
        }
    }
    cairo::ImageSurface::create_for_data(
        data,
        cairo::Format::ARgb32,
        width,
        height,
        dst_stride as i32,
    )
    .ok()
}

/// Paints the cached wallpaper into a cell, cropped like `Cover`: the surface
/// fills the allocation, centred, with the excess clipped away.
fn paint_cover(context: &cairo::Context, surface: &cairo::ImageSurface, width: i32, height: i32) {
    let (surface_w, surface_h) = (f64::from(surface.width()), f64::from(surface.height()));
    if surface_w <= 0.0 || surface_h <= 0.0 || width <= 0 || height <= 0 {
        return;
    }
    let scale = (f64::from(width) / surface_w).max(f64::from(height) / surface_h);
    let (scaled_w, scaled_h) = (surface_w * scale, surface_h * scale);
    context.translate(
        (f64::from(width) - scaled_w) / 2.0,
        (f64::from(height) - scaled_h) / 2.0,
    );
    context.scale(scale, scale);
    if context.set_source_surface(surface, 0.0, 0.0).is_ok() {
        context.source().set_filter(cairo::Filter::Good);
        let _ = context.paint();
    }
}

/// Resolved app icon/name for one miniature window, shared with the panel.
fn mini_app(windows: &[RunningWindow], apps: &[DesktopApp], id: u32) -> Option<WindowApp> {
    mini_app_id(windows, id).map(|app_id| desktop_apps::resolve_window_app(apps, app_id))
}

/// Converts a scroll event into horizontal strip travel in logical pixels.
fn strip_scroll_delta(is_wheel: bool, dy: f64) -> f64 {
    if dy == 0.0 || !dy.is_finite() {
        return 0.0;
    }
    if is_wheel {
        dy.signum() * crate::panel::PAN_NOTCH_PIXELS
    } else {
        dy * crate::panel::PAN_SMOOTH_GAIN
    }
}

/// Applies a horizontal pan to `adjustment`, clamped to the scrollable range.
fn pan_strip_adjustment(adjustment: &gtk::Adjustment, delta: f64) -> f64 {
    if delta == 0.0 || !delta.is_finite() {
        return adjustment.value();
    }
    let lower = adjustment.lower();
    let upper = (adjustment.upper() - adjustment.page_size()).max(lower);
    let next = (adjustment.value() + delta).clamp(lower, upper);
    adjustment.set_value(next);
    next
}

/// Builds one clickable miniature window preview with subtle chrome and icon.
fn mini_button(
    windows: &[RunningWindow],
    apps: &[DesktopApp],
    actions: &WorkspaceActions,
    mini: MiniWindow,
    workspace_count: usize,
    thumbnail: Option<&gtk::gdk::Texture>,
) -> Button {
    let button = Button::new();
    button.add_css_class("tupai-workspace-mini");
    if mini.focused {
        button.add_css_class("tupai-workspace-mini-focused");
    }
    button.set_size_request(mini.width, mini.height);

    let body = GtkBox::new(Orientation::Vertical, 0);
    body.set_hexpand(true);
    body.set_vexpand(true);
    let app = if mini.width >= 20 && mini.height >= 16 {
        mini_app(windows, apps, mini.id)
    } else {
        None
    };
    if let Some(texture) = thumbnail {
        // A real snapshot: fill the miniature, with a small app badge when the
        // rectangle can carry it. The focused border comes from the button's
        // existing CSS class.
        let overlay = Overlay::new();
        // `gtk::Fixed` allocates children at their natural size, and
        // `gtk::Picture` reports the texture's natural size even with
        // `can_shrink`. Hold the miniature cell open with an exact-size spacer
        // and let the picture fill that allocation as a clipped overlay, so a
        // 247x150 texture never grows the 180x100 cell.
        let spacer = GtkBox::new(Orientation::Vertical, 0);
        spacer.set_size_request(mini.width, mini.height);
        overlay.set_child(Some(&spacer));
        let picture = gtk::Picture::for_paintable(texture);
        // The thumbnail keeps the window's aspect ratio; `Contain` letterboxes
        // the sub-pixel difference inside the cell instead of stretching or
        // clipping the preview.
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_overflow(gtk::Overflow::Hidden);
        picture.add_css_class("tupai-workspace-thumb");
        overlay.add_overlay(&picture);
        overlay.set_measure_overlay(&picture, false);
        overlay.set_clip_overlay(&picture, true);
        if mini.width >= 36
            && mini.height >= 28
            && let Some(app) = app.as_ref()
        {
            let badge = Image::from_icon_name(&app.icon);
            badge.set_pixel_size(12);
            badge.add_css_class("tupai-workspace-badge");
            badge.set_halign(Align::End);
            badge.set_valign(Align::End);
            badge.set_margin_end(2);
            badge.set_margin_bottom(2);
            overlay.add_overlay(&badge);
        }
        body.append(&overlay);
    } else {
        if mini.height >= 20 {
            let chrome = GtkBox::new(Orientation::Horizontal, 0);
            chrome.add_css_class("tupai-workspace-mini-chrome");
            body.append(&chrome);
        }
        if let Some(app) = app.as_ref() {
            let image = crate::panel::app_icon(&app.icon, MINI_ICON);
            image.set_halign(Align::Center);
            image.set_valign(Align::Center);
            image.set_vexpand(true);
            body.append(&image);
        }
    }
    button.set_child(Some(&body));

    let tip = windows
        .iter()
        .find(|window| window.id == mini.id)
        .map(|window| {
            if window.title.is_empty() {
                format!("Window {}", window.id)
            } else {
                window.title.clone()
            }
        })
        .unwrap_or_default();
    button.set_tooltip_text(Some(&tip));
    button.update_property(&[gtk::accessible::Property::Label(&tip)]);
    let click_actions = actions.clone();
    button.connect_clicked(move |_| (click_actions.focus)(mini.id));

    // Right-click opens the move-to-workspace menu on this window.
    let menu_actions = actions.clone();
    let menu = GestureClick::new();
    menu.set_button(gtk::gdk::BUTTON_SECONDARY);
    menu.set_propagation_phase(PropagationPhase::Capture);
    menu.connect_pressed(move |gesture, _, x, y| {
        let Some(anchor) = gesture.widget() else {
            return;
        };
        show_window_move_menu(
            &anchor,
            x,
            y,
            mini.id,
            mini.workspace,
            workspace_count,
            &menu_actions,
        );
    });
    button.add_controller(menu);
    button
}

/// True when `widget` belongs to one of the miniature window buttons.
fn is_workspace_mini(widget: &gtk::Widget) -> bool {
    let mut current = Some(widget.clone());
    while let Some(widget) = current {
        if widget.has_css_class("tupai-workspace-mini") {
            return true;
        }
        current = widget.parent();
    }
    false
}

/// Right-click menu on a window miniature: move it to another workspace.
fn show_window_move_menu(
    anchor: &gtk::Widget,
    x: f64,
    y: f64,
    id: u32,
    current_workspace: usize,
    workspace_count: usize,
    actions: &WorkspaceActions,
) {
    let targets = crate::panel::workspace_move_targets(current_workspace, workspace_count);
    if targets.is_empty() {
        return;
    }
    let popover = surface_popover("tupai-context-menu");
    popover.set_parent(anchor);

    let content = GtkBox::new(Orientation::Vertical, 2);
    install_menu_keyboard(&popover, &content);
    let title = crate::shell_ui::label("Move Window", Some("tupai-popover-key"));
    title.set_margin_bottom(4);
    content.append(&title);
    for workspace in targets {
        let button = crate::panel::menu_button(
            &format!("Move to Workspace {workspace}"),
            "go-next-symbolic",
        );
        let move_window = actions.move_window.clone();
        let popover = popover.clone();
        button.connect_clicked(move |_| {
            move_window(id, workspace);
            popover.popdown();
        });
        content.append(&button);
    }
    popover.set_child(Some(&content));
    let rect = gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1);
    popover.set_pointing_to(Some(&rect));
    tupai::context_menu::present(&popover, &content);
}

/// Repaints every cell backdrop from the shared cache, or clears it back to
/// the built-in gradient (`None` surface).
fn apply_wallpaper(inner: &OverviewInner) {
    for backdrop in &inner.backdrops {
        backdrop.queue_draw();
    }
}

/// Application id of one running window.
fn mini_app_id(windows: &[RunningWindow], id: u32) -> Option<&str> {
    windows
        .iter()
        .find(|window| window.id == id)
        .map(|window| window.app_id.as_str())
}

impl WorkspaceOverviewHandle {
    /// Builds the continuous joined Workspace Overview strip.
    pub fn new(
        pins: PinState,
        windows: WindowFeed,
        apps: Rc<Vec<DesktopApp>>,
        actions: WorkspaceActions,
    ) -> Self {
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("tupai-overview-workspaces");
        root.set_halign(Align::Center);

        let strip_card = glass_box(Orientation::Horizontal, 6, "tupai-workspace-strip");
        strip_card.set_halign(Align::Center);
        strip_card.set_valign(Align::Center);

        let cells_row = GtkBox::new(Orientation::Horizontal, 0);
        cells_row.add_css_class("tupai-workspace-cells");
        cells_row.set_valign(Align::Center);

        let wallpaper: Rc<RefCell<Option<cairo::ImageSurface>>> = Rc::new(RefCell::new(None));
        let mut backdrops: Vec<DrawingArea> = Vec::with_capacity(PinState::MAX_WORKSPACES);
        let mut cells = Vec::with_capacity(PinState::MAX_WORKSPACES);
        for index in 0..PinState::MAX_WORKSPACES {
            let cell = GtkBox::new(Orientation::Vertical, 0);
            cell.add_css_class("tupai-workspace-cell");
            if index > 0 {
                cell.add_css_class("tupai-workspace-cell-joined");
            }
            cell.set_size_request(CELL_W, CELL_H);
            cell.set_hexpand(false);
            cell.set_vexpand(false);

            // Wallpaper backdrop under the miniatures: a Cairo surface fills
            // the cell (a DrawingArea never lets the wallpaper's own size
            // stretch the cell), a scrim overlay keeps dividers, miniatures
            // and the active accent border crisp over any wallpaper.
            let backdrop = DrawingArea::new();
            backdrop.add_css_class("tupai-workspace-backdrop");
            backdrop.set_size_request(CELL_W, CELL_H);
            backdrop.set_hexpand(true);
            backdrop.set_vexpand(true);
            {
                let cache = wallpaper.clone();
                backdrop.set_draw_func(move |_area, context, width, height| {
                    if let Some(surface) = cache.borrow().as_ref() {
                        paint_cover(context, surface, width, height);
                    }
                });
            }
            let scrim = GtkBox::new(Orientation::Vertical, 0);
            scrim.add_css_class("tupai-workspace-scrim");
            let layers = Overlay::new();
            layers.set_child(Some(&backdrop));
            layers.add_overlay(&scrim);
            cell.append(&layers);

            cells_row.append(&cell);
            cells.push(cell);
            backdrops.push(backdrop);
        }

        let canvas = Fixed::new();
        canvas.add_css_class("tupai-workspace-canvas");
        canvas.set_size_request(CELL_W * PinState::MIN_WORKSPACES as i32, CELL_H);
        canvas.set_halign(Align::Start);
        canvas.set_valign(Align::Center);

        let strip_overlay = Overlay::new();
        strip_overlay.add_css_class("tupai-workspace-joined");
        strip_overlay.set_child(Some(&cells_row));
        strip_overlay.add_overlay(&canvas);
        strip_overlay.set_halign(Align::Start);
        strip_overlay.set_valign(Align::Center);

        let scroller = ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_width(true)
            .propagate_natural_height(true)
            .max_content_width(CELL_W * 6)
            .max_content_height(CELL_H)
            .kinetic_scrolling(false)
            .child(&strip_overlay)
            .build();
        scroller.add_css_class("tupai-workspace-scroller");

        let controls = GtkBox::new(Orientation::Vertical, 4);
        controls.set_valign(Align::Center);
        let add = Button::with_label("+");
        add.add_css_class("tupai-workspace-add");
        add.set_valign(Align::Center);
        add.set_tooltip_text(Some("Add workspace"));
        add.update_property(&[gtk::accessible::Property::Label("Add workspace")]);
        let remove = Button::with_label("×");
        remove.add_css_class("tupai-workspace-add");
        remove.set_valign(Align::Center);
        remove.set_tooltip_text(Some("Remove last workspace"));
        remove.update_property(&[gtk::accessible::Property::Label("Remove workspace")]);
        controls.append(&add);
        controls.append(&remove);

        strip_card.append(&scroller);
        strip_card.append(&controls);
        root.append(&strip_card);

        // Keyboard-reachable counterpart to the workspace indicator's
        // middle-click: both dispatch the same `SnapDominant` action.
        let center = Button::with_label("Center Workspace");
        center.add_css_class("tupai-workspace-center");
        center.set_halign(Align::Center);
        center.set_margin_top(8);
        center.set_tooltip_text(Some("Center the workspace on its dominant window"));
        center.update_property(&[gtk::accessible::Property::Label("Center Workspace")]);
        {
            let snap = actions.snap.clone();
            center.connect_clicked(move |_| snap());
        }
        root.append(&center);

        let handle = Self {
            inner: Rc::new(RefCell::new(OverviewInner {
                root,
                strip_card,
                scroller,
                strip_overlay,
                center: center.clone(),
                cells,
                backdrops,
                canvas,
                add,
                remove,
                pins,
                windows,
                apps,
                actions,
                wallpaper,
                wallpaper_path: RefCell::new(None),
                open: Cell::new(false),
                dirty: Cell::new(true),
                thumbnails: RefCell::new(HashMap::new()),
            })),
        };
        handle.wire();
        handle.render();
        handle
    }

    /// Repaints every cell backdrop from `path`, caching one downscaled
    /// texture. `None` restores the built-in gradient.
    pub fn refresh_wallpaper(&self, path: Option<PathBuf>) {
        let inner = self.inner.borrow();
        if *inner.wallpaper_path.borrow() == path {
            // Same backdrop: nothing to decode or repaint.
            return;
        }
        let surface = path.as_ref().and_then(backdrop_surface);
        *inner.wallpaper.borrow_mut() = surface;
        *inner.wallpaper_path.borrow_mut() = path;
        apply_wallpaper(&inner);
    }

    pub fn widget(&self) -> GtkBox {
        self.inner.borrow().root.clone()
    }

    /// The `SnapDominant` action shared by the Center Workspace button and
    /// the workspace indicator's middle-click.
    pub fn snap_action(&self) -> Rc<dyn Fn()> {
        self.inner.borrow().actions.snap.clone()
    }

    /// Limits the scrollable strip viewport width to fit the current output.
    pub fn set_max_strip_width(&self, max_width: i32) {
        self.inner
            .borrow()
            .scroller
            .set_max_content_width(max_width.max(CELL_W));
    }

    /// The continuous strip card and its Center Workspace button.
    #[cfg_attr(not(feature = "layer-shell"), allow(dead_code))]
    pub fn card_widgets(&self) -> Vec<gtk::Widget> {
        let inner = self.inner.borrow();
        vec![
            inner.strip_card.clone().upcast(),
            inner.center.clone().upcast(),
        ]
    }

    /// Defers rendering while the overview is hidden, and repaints on open.
    ///
    /// Cached thumbnails survive close/reopen so the panel hover preview and
    /// the next overview opening show immediately; entries for closed windows
    /// are still pruned against the live window snapshot.
    /// Returns `true` only for the closed → open transition, which the caller
    /// uses to request live thumbnails exactly once per opening.
    pub fn set_open(&self, open: bool) -> bool {
        let inner = self.inner.borrow();
        let was_open = inner.open.replace(open);
        let opened = open && !was_open;
        if !open {
            let windows = inner.windows.get_panel_visible();
            inner
                .thumbnails
                .borrow_mut()
                .retain(|id, _| windows.iter().any(|window| window.id == *id));
            inner.dirty.set(true);
        } else if inner.dirty.replace(false) {
            render(&inner);
        }
        opened
    }

    /// Stores one thumbnail, ignoring captures older than the cached one.
    pub fn set_thumbnail(&self, id: u32, generation: u64, texture: gtk::gdk::Texture) {
        let inner = self.inner.borrow();
        {
            let mut cache = inner.thumbnails.borrow_mut();
            if cache
                .get(&id)
                .is_some_and(|(current, _)| *current > generation)
            {
                return;
            }
            cache.insert(id, (generation, texture));
        }
        if inner.open.get() {
            render(&inner);
        } else {
            inner.dirty.set(true);
        }
    }

    /// Cached live thumbnail for `id`, when the compositor has sent one.
    pub fn cached_thumbnail(&self, id: u32) -> Option<gtk::gdk::Texture> {
        self.inner
            .borrow()
            .thumbnails
            .borrow()
            .get(&id)
            .map(|(_, texture)| texture.clone())
    }

    /// True while a visible, non-minimized window still lacks a cached preview.
    pub fn has_missing_thumbnails(&self) -> bool {
        let inner = self.inner.borrow();
        let windows = inner.windows.get_panel_visible();
        let cache = inner.thumbnails.borrow();
        windows.iter().any(|window| {
            !window.minimized
                && window.visible
                && window.geometry.width > 0
                && window.geometry.height > 0
                && !cache.contains_key(&window.id)
        })
    }

    /// Drops one window's snapshot after the compositor reports it closed.
    pub fn remove_thumbnail(&self, id: u32) {
        let inner = self.inner.borrow();
        inner.thumbnails.borrow_mut().remove(&id);
        if inner.open.get() {
            render(&inner);
        } else {
            inner.dirty.set(true);
        }
    }

    fn wire(&self) {
        let inner = self.inner.borrow();
        {
            let actions = inner.actions.clone();
            let pins = inner.pins.clone();
            let click = GestureClick::new();
            click.set_button(gtk::gdk::BUTTON_PRIMARY);
            click.set_propagation_phase(PropagationPhase::Bubble);
            click.connect_released(move |_, _, x, _| {
                let count = pins.workspace_count().max(1);
                let index = ((x as i32) / CELL_W).clamp(0, count as i32 - 1) as usize;
                (actions.select)(index);
            });
            inner.strip_overlay.add_controller(click);
        }
        {
            let actions = inner.actions.clone();
            let pins = inner.pins.clone();
            let windows = inner.windows.clone();
            let gesture = GestureClick::new();
            gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
            gesture.set_propagation_phase(PropagationPhase::Capture);
            gesture.connect_pressed(move |gesture, _, x, y| {
                // A right-click on a window miniature belongs to its move
                // menu; only empty cell space removes a workspace.
                if let Some(widget) = gesture.widget()
                    && widget
                        .pick(x, y, gtk::PickFlags::DEFAULT)
                        .as_ref()
                        .is_some_and(is_workspace_mini)
                {
                    return;
                }
                let count = pins.workspace_count();
                if count > PinState::MIN_WORKSPACES {
                    let index = ((x as i32) / CELL_W).clamp(0, count as i32 - 1) as usize;
                    if !workspace_index_is_immortal(&windows.get(), index) {
                        (actions.remove)(index);
                    }
                }
            });
            inner.strip_overlay.add_controller(gesture);
        }
        {
            let actions = inner.actions.clone();
            inner.add.connect_clicked(move |_| (actions.add)());
        }
        {
            let actions = inner.actions.clone();
            let pins = inner.pins.clone();
            let windows = inner.windows.clone();
            inner.remove.connect_clicked(move |_| {
                let count = pins.workspace_count();
                if count > PinState::MIN_WORKSPACES
                    && !workspace_index_is_immortal(&windows.get(), count - 1)
                {
                    (actions.remove)(count - 1);
                }
            });
        }
        // Vertical wheel + smooth touchpad deltas pan the horizontal strip;
        // horizontal-dominant gestures fall through to the ScrolledWindow's
        // own horizontal handling.
        {
            let scroller = inner.scroller.clone();
            let scroll = EventControllerScroll::new(
                EventControllerScrollFlags::VERTICAL | EventControllerScrollFlags::HORIZONTAL,
            );
            scroll.set_name(Some("tupai-workspace-strip-pan"));
            scroll.set_propagation_phase(PropagationPhase::Capture);
            scroll.connect_scroll(move |controller, dx, dy| {
                if dy == 0.0 || !dy.is_finite() || dy.abs() < dx.abs() {
                    return gtk::glib::Propagation::Proceed;
                }
                let is_wheel = controller.unit() == gtk::gdk::ScrollUnit::Wheel;
                let delta = strip_scroll_delta(is_wheel, dy);
                if delta != 0.0 {
                    pan_strip_adjustment(&scroller.hadjustment(), delta);
                }
                gtk::glib::Propagation::Stop
            });
            inner.scroller.add_controller(scroll);
        }
        // Rebuild the strip whenever the shared workspace state or the
        // compositor's window snapshot changes.
        {
            let weak_pins = inner.pins.downgrade();
            let handle = WeakOverview {
                inner: Rc::downgrade(&self.inner),
            };
            inner.pins.connect_changed(move || {
                if weak_pins.upgrade().is_some() {
                    handle.refresh();
                }
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            let handle = WeakOverview { inner: weak };
            inner.windows.connect_changed(move || handle.refresh());
        }
    }

    fn render(&self) {
        render(&self.inner.borrow());
    }
}

/// Weak handle used by the model listeners, so neither side owns the other.
#[derive(Clone)]
struct WeakOverview {
    inner: Weak<RefCell<OverviewInner>>,
}

impl WeakOverview {
    fn refresh(&self) {
        if let Some(inner) = self.inner.upgrade() {
            let inner = inner.borrow();
            if !inner.open.get() {
                inner.dirty.set(true);
                return;
            }
            render(&inner);
        }
    }
}

/// Paints the continuous joined strip and all window miniatures.
fn render(inner: &OverviewInner) {
    let active = inner.pins.workspace();
    let count = inner.pins.workspace_count();
    let windows = inner.windows.get_panel_visible();

    for (index, cell) in inner.cells.iter().enumerate() {
        let visible = index < count;
        cell.set_visible(visible);
        if visible {
            if index == active {
                cell.add_css_class("tupai-workspace-cell-active");
            } else {
                cell.remove_css_class("tupai-workspace-cell-active");
            }
            cell.update_property(&[gtk::accessible::Property::Label(&format!(
                "Workspace {}{}",
                index + 1,
                if index == active { " (active)" } else { "" }
            ))]);
        }
    }

    let strip_w = (count.max(1) as i32) * CELL_W;
    inner.canvas.set_size_request(strip_w, CELL_H);
    while let Some(child) = inner.canvas.first_child() {
        inner.canvas.remove(&child);
    }
    // A thumbnail for a window that no longer exists is dead weight; the
    // compositor's `ThumbnailRemoved` is the fast path, this is the safety net.
    inner
        .thumbnails
        .borrow_mut()
        .retain(|id, _| windows.iter().any(|window| window.id == *id));
    for mini in mini_layout_continuous(&windows, count) {
        let thumbnail = inner
            .thumbnails
            .borrow()
            .get(&mini.id)
            .map(|(_, texture)| texture.clone());
        let button = mini_button(
            &windows,
            &inner.apps,
            &inner.actions,
            mini,
            count,
            thumbnail.as_ref(),
        );
        inner
            .canvas
            .put(&button, f64::from(mini.x), f64::from(mini.y));
    }

    inner.add.set_sensitive(count < PinState::MAX_WORKSPACES);
    // The overview hides `skip_taskbar` miniatures, but a skipped Waydroid
    // window still owns its workspace; keep the guard on the unfiltered feed.
    let last_immortal = count > 0 && workspace_index_is_immortal(&inner.windows.get(), count - 1);
    inner
        .remove
        .set_sensitive(count > PinState::MIN_WORKSPACES && !last_immortal);
    inner.remove.set_tooltip_text(Some(&if last_immortal {
        "Workspace with Waydroid cannot be removed".to_string()
    } else {
        format!("Remove workspace {count}")
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use delima_ipc::WindowGeometry;

    fn window(id: u32, workspace: usize, geometry: WindowGeometry) -> RunningWindow {
        RunningWindow {
            id,
            app_id: format!("app{id}"),
            title: format!("Window {id}"),
            workspace,
            focused: false,
            minimized: false,
            visible: workspace == 1,
            geometry,
            parent_id: None,
            skip_taskbar: false,
        }
    }

    #[test]
    fn miniatures_scale_the_workspace_layout() {
        let windows = vec![
            window(
                1,
                1,
                WindowGeometry {
                    x: 0,
                    y: 0,
                    width: 500,
                    height: 1000,
                },
            ),
            window(
                2,
                2,
                WindowGeometry {
                    x: 500,
                    y: 0,
                    width: 500,
                    height: 500,
                },
            ),
        ];
        let minis = mini_layout_continuous(&windows, 4);
        assert_eq!(minis.len(), 2);
        // WS 1 left half: CELL_W/2 = 90 wide, full cell height.
        assert_eq!((minis[0].x, minis[0].y), (0, 0));
        assert_eq!((minis[0].width, minis[0].height), (CELL_W / 2, CELL_H));
        // WS 2 right half, upper half: starts at CELL_W + CELL_W/2.
        assert_eq!((minis[1].x, minis[1].y), (CELL_W + CELL_W / 2, 0));
        assert_eq!((minis[1].width, minis[1].height), (CELL_W / 2, CELL_H / 2));
    }

    #[test]
    fn miniatures_skip_other_workspaces_and_minimized_windows() {
        let mut minimized = window(2, 1, WindowGeometry::default());
        minimized.minimized = true;
        let windows = vec![
            window(1, 1, WindowGeometry::default()),
            minimized,
            window(3, 5, WindowGeometry::default()),
        ];
        let ids: Vec<u32> = mini_layout_continuous(&windows, 4)
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![1]);
    }

    #[gtk::test]
    fn skipped_windows_produce_no_overview_miniature() {
        let _gtk = crate::gtk_test_lock::lock();
        let geometry = WindowGeometry {
            x: 0,
            y: 0,
            width: 500,
            height: 500,
        };
        let normal = window(1, 1, geometry);
        let mut skipped = window(2, 1, geometry);
        skipped.skip_taskbar = true;
        let (handle, _feed) = overview_for(vec![normal, skipped]);
        handle.set_open(true);

        let canvas = handle.inner.borrow().canvas.clone();
        let mut titles = Vec::new();
        let mut child = canvas.first_child();
        while let Some(widget) = child {
            if widget.has_css_class("tupai-workspace-mini") {
                titles.push(widget.tooltip_text().unwrap_or_default());
            }
            child = widget.next_sibling();
        }
        assert_eq!(titles, vec!["Window 1".to_string()]);
    }

    #[gtk::test]
    fn skipped_window_without_a_thumbnail_does_not_block_rendering() {
        let _gtk = crate::gtk_test_lock::lock();
        let geometry = WindowGeometry {
            x: 0,
            y: 0,
            width: 500,
            height: 500,
        };
        let normal = window(1, 1, geometry);
        let mut skipped = window(2, 1, geometry);
        skipped.skip_taskbar = true;
        let (handle, _feed) = overview_for(vec![normal, skipped]);
        handle.set_thumbnail(1, 1, test_texture());
        assert!(
            !handle.has_missing_thumbnails(),
            "the skipped window's missing thumbnail must not be requested"
        );
    }

    #[gtk::test]
    fn skipped_window_thumbnail_is_pruned_when_overview_closes() {
        let _gtk = crate::gtk_test_lock::lock();
        let geometry = WindowGeometry {
            x: 0,
            y: 0,
            width: 500,
            height: 500,
        };
        let normal = window(1, 1, geometry);
        let mut skipped = window(2, 1, geometry);
        skipped.skip_taskbar = true;
        let (handle, _feed) = overview_for(vec![normal, skipped]);
        handle.set_open(true);
        handle.set_thumbnail(1, 1, test_texture());
        handle.set_thumbnail(2, 1, test_texture());
        handle.set_open(false);
        assert!(handle.cached_thumbnail(1).is_some());
        assert!(
            handle.cached_thumbnail(2).is_none(),
            "a skipped window's cached thumbnail is pruned on close"
        );
    }

    #[test]
    fn skipped_waydroid_window_still_makes_its_workspace_immortal() {
        let mut waydroid = window(1, 2, WindowGeometry::default());
        waydroid.app_id = "waydroid".into();
        waydroid.skip_taskbar = true;
        let feed = WindowFeed::default();
        feed.set(vec![waydroid]);
        assert!(
            workspace_index_is_immortal(&feed.get(), 1),
            "the workspace guard must read the unfiltered snapshot"
        );
        assert!(
            !workspace_index_is_immortal(&feed.get_panel_visible(), 1),
            "the panel-visible snapshot does not carry the immortality guard"
        );
    }

    #[test]
    fn overhanging_window_spans_across_workspace_divider() {
        // Window on WS 1 dragged partway into WS 2.
        let ws1_overhang = window(
            1,
            1,
            WindowGeometry {
                x: 750,
                y: 100,
                width: 600,
                height: 600,
            },
        );
        // Same physical position once its center crosses into WS 2.
        let ws2_overhang = window(
            2,
            2,
            WindowGeometry {
                x: -250,
                y: 100,
                width: 600,
                height: 600,
            },
        );
        let minis = mini_layout_continuous(&[ws1_overhang, ws2_overhang], 4);
        assert_eq!(minis.len(), 2);
        for mini in minis {
            assert!(mini.x < CELL_W, "left edge must be in WS 1: {mini:?}");
            assert!(
                mini.x + mini.width > CELL_W,
                "right edge must cross into WS 2: {mini:?}"
            );
        }
    }

    #[test]
    fn miniatures_stay_inside_the_continuous_strip() {
        let windows = vec![
            window(1, 1, WindowGeometry::default()),
            window(
                2,
                4,
                WindowGeometry {
                    x: 900,
                    y: 900,
                    width: 1000,
                    height: 1000,
                },
            ),
        ];
        let strip_w = 4 * CELL_W;
        for mini in mini_layout_continuous(&windows, 4) {
            assert!(mini.x >= 0 && mini.y >= 0, "{mini:?}");
            assert!(mini.x + mini.width <= strip_w, "{mini:?}");
            assert!(mini.y + mini.height <= CELL_H, "{mini:?}");
        }
    }

    #[test]
    fn workspace_cells_are_large_enough_for_inspection() {
        assert!((280..=320).contains(&CELL_W), "CELL_W = {CELL_W}");
        assert!((160..=180).contains(&CELL_H), "CELL_H = {CELL_H}");
    }

    #[test]
    fn move_menu_excludes_the_windows_current_workspace() {
        assert_eq!(crate::panel::workspace_move_targets(2, 4), vec![1, 3, 4]);
        assert_eq!(crate::panel::workspace_move_targets(1, 4), vec![2, 3, 4]);
        assert!(crate::panel::workspace_move_targets(1, 1).is_empty());
    }

    fn test_texture() -> gtk::gdk::Texture {
        let bytes = gtk::glib::Bytes::from_static(&[255, 0, 0, 255]);
        gtk::gdk::MemoryTexture::new(1, 1, gtk::gdk::MemoryFormat::R8g8b8a8, &bytes, 4).upcast()
    }

    fn overview_for(windows: Vec<RunningWindow>) -> (WorkspaceOverviewHandle, WindowFeed) {
        let pins = PinState::new(Vec::new());
        let feed = WindowFeed::default();
        feed.set(windows);
        let apps = Rc::new(Vec::new());
        let actions = WorkspaceActions::new(|_| {}, || {}, |_| {}, |_| {}, |_, _| {}, || {});
        let handle = WorkspaceOverviewHandle::new(pins, feed.clone(), apps, actions);
        (handle, feed)
    }

    fn scroll_controllers(widget: &gtk::Widget) -> Vec<EventControllerScroll> {
        let controllers = widget.observe_controllers();
        let mut out = Vec::new();
        for index in 0..controllers.n_items() {
            if let Some(object) = controllers.item(index)
                && let Ok(scroll) = object.downcast::<EventControllerScroll>()
            {
                out.push(scroll);
            }
        }
        out
    }

    #[gtk::test]
    fn center_workspace_button_sits_below_strip_and_dispatches_snap() {
        let _gtk = crate::gtk_test_lock::lock();
        let pins = PinState::new(Vec::new());
        let feed = WindowFeed::default();
        let apps = Rc::new(Vec::new());
        let hits = Rc::new(Cell::new(0_u32));
        let snap_hits = hits.clone();
        let actions = WorkspaceActions::new(
            |_| {},
            || {},
            |_| {},
            |_| {},
            |_, _| {},
            move || snap_hits.set(snap_hits.get() + 1),
        );
        let handle = WorkspaceOverviewHandle::new(pins, feed, apps, actions);

        let root = handle.widget();
        let strip = handle.inner.borrow().strip_card.clone();
        assert_eq!(
            root.first_child().as_ref(),
            Some(strip.upcast_ref()),
            "the strip stays the first child"
        );
        let center_widget = strip
            .next_sibling()
            .expect("Center Workspace sits below the strip");
        let center = center_widget
            .clone()
            .downcast::<Button>()
            .expect("Center Workspace is a button");
        assert!(
            center_widget.next_sibling().is_none(),
            "the button is the last child, directly below the workspace list"
        );
        assert_eq!(center.label().as_deref(), Some("Center Workspace"));
        assert!(
            center.is_focusable() && center.can_focus(),
            "keyboard focus must reach the button"
        );
        assert!(center.has_css_class("tupai-workspace-center"));
        assert!(
            handle.card_widgets().contains(&center_widget),
            "click routing must accept the button, not dismiss the overview"
        );
        assert_eq!(
            center.tooltip_text().as_deref(),
            Some("Center the workspace on its dominant window")
        );

        // Panning the overview strip must not change what the button does.
        let adjustment = gtk::Adjustment::new(0.0, 0.0, 1200.0, 50.0, 200.0, 300.0);
        handle
            .inner
            .borrow()
            .scroller
            .set_hadjustment(Some(&adjustment));
        pan_strip_adjustment(&adjustment, crate::panel::PAN_NOTCH_PIXELS as f64);
        assert_eq!(adjustment.value(), crate::panel::PAN_NOTCH_PIXELS as f64);

        center.emit_clicked();
        assert_eq!(hits.get(), 1, "the button dispatches SnapDominant");
        handle.snap_action()();
        assert_eq!(
            hits.get(),
            2,
            "middle-click and the button share one snap action"
        );
    }

    #[gtk::test]
    fn vertical_wheel_scroll_pans_overview_strip_adjustment() {
        let _gtk = crate::gtk_test_lock::lock();
        let (handle, _feed) = overview_for(vec![window(
            1,
            1,
            WindowGeometry {
                x: 0,
                y: 0,
                width: 500,
                height: 500,
            },
        )]);
        let adjustment = gtk::Adjustment::new(0.0, 0.0, 1200.0, 50.0, 200.0, 300.0);
        let scroller = handle.inner.borrow().scroller.clone();
        scroller.set_hadjustment(Some(&adjustment));

        let controllers = scroll_controllers(scroller.upcast_ref());
        let scroll = controllers
            .iter()
            .find(|controller| controller.name().as_deref() == Some("tupai-workspace-strip-pan"))
            .expect("overview strip pan handler");
        assert_eq!(
            scroll.propagation_phase(),
            PropagationPhase::Capture,
            "vertical wheel pans before the ScrolledWindow's own handler"
        );
        assert!(
            scroll
                .flags()
                .contains(EventControllerScrollFlags::BOTH_AXES),
            "both wheel axes must reach the strip handler"
        );

        let _: bool = scroll.emit_by_name("scroll", &[&0.0_f64, &1.0_f64]);
        assert_eq!(
            adjustment.value(),
            crate::panel::PAN_NOTCH_PIXELS,
            "one vertical wheel notch pans the strip horizontally"
        );

        // Repeated notches clamp at `upper - page_size`.
        for _ in 0..20 {
            let _: bool = scroll.emit_by_name("scroll", &[&0.0_f64, &1.0_f64]);
        }
        assert_eq!(adjustment.value(), 900.0);
        for _ in 0..20 {
            let _: bool = scroll.emit_by_name("scroll", &[&0.0_f64, &-1.0_f64]);
        }
        assert_eq!(adjustment.value(), 0.0);

        // Horizontal-dominant gestures stay available to the ScrolledWindow.
        let _: bool = scroll.emit_by_name("scroll", &[&5.0_f64, &0.0_f64]);
        assert_eq!(adjustment.value(), 0.0);
        assert_eq!(strip_scroll_delta(false, 4.0), 10.0);
    }

    #[gtk::test]
    fn thumbnail_cache_survives_overview_close_and_reopen_and_prunes_closed_windows() {
        let _gtk = crate::gtk_test_lock::lock();
        let geometry = WindowGeometry {
            x: 0,
            y: 0,
            width: 500,
            height: 500,
        };
        let (handle, feed) = overview_for(vec![window(1, 1, geometry), window(2, 1, geometry)]);
        let texture = test_texture();
        assert!(handle.set_open(true));
        handle.set_thumbnail(1, 1, texture.clone());
        handle.set_thumbnail(2, 1, texture.clone());
        assert!(!handle.has_missing_thumbnails());

        handle.set_open(false);
        assert!(
            handle.cached_thumbnail(1).is_some(),
            "closing the overview must keep the panel's cached previews"
        );
        assert!(handle.cached_thumbnail(2).is_some());
        assert!(
            handle.set_open(true),
            "reopen is a fresh closed → open transition"
        );
        assert!(handle.cached_thumbnail(1).is_some());
        assert!(handle.cached_thumbnail(2).is_some());

        // A closed window is pruned from the retained cache even if its
        // explicit `remove_thumbnail` IPC notification never arrived.
        feed.set(vec![window(1, 1, geometry)]);
        handle.set_open(false);
        assert!(handle.cached_thumbnail(1).is_some());
        assert!(handle.cached_thumbnail(2).is_none());
        handle.set_open(true);
        assert!(handle.cached_thumbnail(1).is_some());
        handle.remove_thumbnail(1);
        assert!(handle.cached_thumbnail(1).is_none());
        assert!(handle.has_missing_thumbnails());
    }

    #[test]
    fn reverse_dns_window_app_id_resolves_desktop_entry_fallback_icon() {
        let mut terminal = window(
            7,
            1,
            WindowGeometry {
                x: 0,
                y: 0,
                width: 500,
                height: 500,
            },
        );
        terminal.app_id = "dev.delima.Terminal".into();
        let windows = vec![terminal.clone()];
        let apps = vec![
            DesktopApp {
                id: "delima-terminal".into(),
                name: "Terminal".into(),
                icon: "delima-terminal".into(),
                exec: "delima-terminal".into(),
                wm_class: Some("delima-terminal".into()),
            },
            DesktopApp {
                id: "firefox".into(),
                name: "Firefox".into(),
                icon: "firefox".into(),
                exec: "firefox".into(),
                wm_class: None,
            },
        ];
        let app = mini_app(&windows, &apps, 7).expect("terminal app resolved");
        assert_eq!(app.icon, "delima-terminal");

        // An unknown window shares the neutral non-terminal fallback icon.
        terminal.app_id = "com.example.Unknown".into();
        let windows = vec![terminal];
        let app = mini_app(&windows, &apps, 7).expect("unknown window still resolves");
        assert_eq!(app.icon, desktop_apps::FALLBACK_WINDOW_ICON);
        assert_ne!(app.icon, "application-x-executable-symbolic");
    }

    #[test]
    fn cards_scale_and_keep_a_legible_minimum() {
        let tiny = window(
            1,
            1,
            WindowGeometry {
                x: 500,
                y: 500,
                width: 1,
                height: 1,
            },
        );
        let minis = mini_layout_continuous(&[tiny], 4);
        assert_eq!(minis.len(), 1);
        assert_eq!(minis[0].width, MINI_MIN_W);
        assert_eq!(minis[0].height, MINI_MIN_H);
        assert!(minis[0].x + minis[0].width <= CELL_W * 4);
        assert!(minis[0].y + minis[0].height <= CELL_H);
    }
}
