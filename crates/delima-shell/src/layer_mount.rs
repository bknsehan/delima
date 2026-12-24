//! Native wlr-layer-shell mounting.
//!
//! `delima-shell` runs one process and mounts dedicated layer surfaces so each
//! surface has the exact layer, exclusive zone, and input region it needs:
//!
//! * `Layer::Background` — the wallpaper, full output, never takes keyboard.
//! * `Layer::Top` — the bottom panel, anchored to the bottom edge with an
//!   exclusive zone equal to its height. It stays visible while the Drawer or
//!   Workspace Overview is open.
//! * `Layer::Overlay` (`delima-overlay`) — scrim, the `Super` Overview, and the
//!   Drawer. Gated by the compositor's overlay gate
//!   (`shell_layer_gate.overlay`, open only while Drawer/Workspace Overview is
//!   up). It stops above the visible panel so the panel stays clickable.
//! * `Layer::Overlay` (`delima-toast`) — compact right-edge surface hosting
//!   the transient screenshot/system notification toast, anchored bottom-right
//!   in Normal mode and top-right while the bottom edge is obstructed. It lives on its own
//!   namespace so the compositor's overlay gate (`shell_layer_gate.overlay`,
//!   open only while Drawer/Workspace Overview is up) never drops clicks on
//!   the toast's action buttons.
//! * `Layer::Overlay` (`delima-alt-tab` / `delima-osd`) — full-output centered
//!   visual-only surfaces for the `Alt+Tab` switcher and volume/brightness
//!   OSD. They use `KeyboardMode::None`, an empty input region (clicks pass
//!   through), and their own namespace so the overlay gate can never hide the
//!   Alt+Tab HUD or OSD while the Desktop/Launcher are closed.
//! * `Layer::Overlay` (`delima-tray-popover`) — lightweight reusable tray
//!   flyout (Calendar, Wi-Fi, Audio, Power), leaving the desktop, open
//!   windows, and bottom panel unobstructed.
//! * `Layer::Overlay` (`delima-sidepanel`) — right-edge slide-out panel
//!   hosting Notification Center, Media/Display controls, and Background Apps.
//!
//! # Z-order and the bottom panel
//!
//! The panel lives on `Layer::Top` and the overlay on `Layer::Overlay`, so the
//! compositor always paints the overlay above the panel. While the panel is
//! shown, the overlay anchors its bottom edge above the panel and keeps an
//! empty input region over it, so the panel stays visible and clickable.

#![cfg(feature = "layer-shell")]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::shell_state::TrayPage;
use crate::shell_view::{ToastAnchor, ToastPlacement};

const PAGE_ACTIVE: &str = "active";
const PAGE_COLLAPSED: &str = "collapsed";
const PAGE_PANEL: &str = "panel";
const PAGE_ISLAND: &str = "island";

/// Unified bottom bar mode across `"delima-shell"`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BarMode {
    Hidden,
    Panel,
    Island,
}

/// Frame step shared by the shell's opacity fades.
const ANIM_STEP: Duration = Duration::from_millis(16);
/// `Super` full overlay fade in/out.
const OVERLAY_FADE_MS: u32 = 170;
/// A window at exactly `opacity == 0.0` renders no frame at all, so a fade that
/// starts there can never trigger the commit that would make it visible. Layer
/// windows therefore start a touch above zero; 2% is invisible in practice but
/// still forces GTK to paint and commit.
const OVERLAY_MIN_OPACITY: f64 = 0.02;
/// Below this opacity a fade-out is visually over, so a quick open → close
/// collapses the surface immediately instead of animating nothing for 170 ms.
const OVERLAY_INVISIBLE: f64 = 0.05;
/// Extra time after the nominal fade before the hard-deadline finalizer runs.
const FADE_DEADLINE_SLACK: u64 = 250;
/// Tray popover fade + micro slide-up.
const TRAY_FADE_MS: u32 = 150;
/// Side panel fade + slide-in from the right edge.
const SIDE_FADE_MS: u32 = 180;

/// Widgets that the native layer surfaces host.
pub struct NativeParts {
    /// Bottom panel bar widget.
    pub panel: gtk::Widget,
    /// Fullscreen quick-control island widget (shared into `"delima-shell"`).
    pub island: gtk::Widget,
    /// Dimming scrim behind the overlay sheets.
    pub scrim: gtk::Widget,
    /// Compact `Super` Start Sheet.
    pub drawer: gtk::Widget,
    /// Dedicated Workspace Overview strip.
    pub ws_overview: gtk::Widget,
    /// Notification toast.
    pub toast: gtk::Widget,
    /// Transient volume OSD pill.
    pub osd: gtk::Widget,
    /// Visual `Alt+Tab` switcher HUD.
    pub alt_tab: gtk::Widget,
    /// Compact tray Quick Popover card.
    pub quick_popover: gtk::Widget,
    /// Right-edge slide-out Side Panel.
    pub side_panel: gtk::Widget,
    /// Wallpaper widget, if one was built.
    pub wallpaper: Option<gtk::Widget>,
    /// On-screen keyboard widget (`delima-osk`).
    pub osk: gtk::Widget,
}

/// Handles for the mounted windows.
///
/// Cheap to clone: every field is a handle, a shared cell or an `Rc`, so a
/// clone refers to the same mounted surfaces.
#[derive(Clone)]
pub struct NativeWindows {
    /// Unified bottom bar / island surface (`delima-shell`).
    pub panel_window: gtk::Window,
    panel: PanelCtl,
    /// Fullscreen shell chrome (`Layer::Overlay`).
    pub overlay_window: gtk::Window,
    overlay: OverlayCtl,
    /// Compact transient notification toast surface (`Layer::Overlay`).
    pub toast_window: gtk::Window,
    toast: ToastCtl,
    /// Visual `Alt+Tab` HUD surface (`Layer::Overlay`, `delima-alt-tab`).
    pub alt_tab_window: gtk::Window,
    alt_tab: HudCtl,
    /// Transient volume/brightness OSD surface (`Layer::Overlay`, `delima-osd`).
    pub osd_window: gtk::Window,
    osd: HudCtl,
    /// Reusable tray popover surface (`Layer::Overlay`).
    pub tray_window: gtk::Window,
    tray: PopupCtl,
    tray_visible: Rc<Cell<bool>>,
    tray_anchor_left: Cell<Option<bool>>,
    /// Right-edge Side Panel surface (`Layer::Overlay`).
    pub sidepanel_window: gtk::Window,
    sidepanel: PopupCtl,
    sidepanel_visible: Rc<Cell<bool>>,
    /// On-screen keyboard surface (`Layer::Overlay`, `delima-osk`).
    pub osk_window: gtk::Window,
    osk: OskCtl,
    /// Wallpaper surface (`Layer::Background`).
    pub wallpaper_window: Option<gtk::Window>,
}

impl NativeWindows {
    /// Shows or hides the overlay surface.
    ///
    /// The overlay stops above a visible panel, so opening the Drawer or the
    /// Workspace Overview never hides or covers the bottom bar.
    pub fn set_overlay_visible(
        &self,
        visible: bool,
        exclusive_keyboard: bool,
        interactive_pointer: bool,
    ) {
        if visible {
            self.overlay.expand(exclusive_keyboard, interactive_pointer);
        } else {
            self.overlay.collapse();
        }
    }

    /// Shows or immediately collapses the dedicated `"delima-alt-tab"` HUD.
    ///
    /// Never takes keyboard focus (`KeyboardMode::None`), keeps an empty input
    /// region so clicks pass through to the desktop, and expands immediately
    /// without a fade race so a quick Alt+Tab always appears.
    pub fn set_alt_tab_visible(&self, visible: bool) {
        self.alt_tab.set(visible);
    }

    /// Shows or immediately collapses the dedicated `"delima-osd"` surface.
    pub fn set_osd_visible(&self, visible: bool) {
        self.osd.set(visible);
    }

    /// Shows or collapses the bottom-anchored `"delima-osk"` keyboard surface.
    pub fn set_osk_visible(&self, visible: bool) {
        self.osk.set(visible);
    }

    /// Shows the compact `"delima-toast"` surface sized to the toast content,
    /// or collapses it to `1x1` with an empty input region when hidden.
    ///
    /// The surface follows `placement`: always `Bottom | Right` with
    /// `SlideUp`, with the bottom margin clearing the current chrome. Because
    /// it is not gated by `shell_layer_gate.overlay`, toast action buttons
    /// stay clickable even while Drawer/Workspace Overview are closed.
    pub fn set_toast_visible(&self, visible: bool, placement: ToastPlacement) {
        if visible {
            self.toast.show(placement);
        } else {
            self.toast.hide();
        }
    }

    /// Re-applies the toast's placement after a panel height or mode change,
    /// repositioning a visible toast without replaying its reveal.
    pub fn set_toast_placement(&self, placement: ToastPlacement) {
        if self.toast.is_visible() {
            self.toast.show(placement);
        }
    }

    /// Shows or hides the bottom panel surface cleanly without zero-width errors.
    ///
    /// The request is remembered even while the overlay owns the screen: the
    /// panel expands as soon as the overlay's fade-out completed.
    /// Morphs the unified `"delima-shell"` bar between `Panel`, `Island`, and `Hidden`.
    pub fn set_bar_mode(&self, mode: BarMode) {
        self.panel.set_mode(mode);
    }

    /// Updates the panel height in logical pixels.
    ///
    /// The panel's exclusive zone follows immediately, and an open overlay
    /// keeps sitting exactly above the bar instead of using the old height.
    pub fn set_panel_height(&self, height: i32) {
        self.panel.set_height(height);
        self.osk.set_panel_height(height);
        if self.overlay.expanded.get() {
            self.overlay.apply_panel_clearance();
        }
    }

    /// Shows, switches anchor/size for, or hides the reusable tray popover.
    pub fn set_tray_visible(&self, page: Option<TrayPage>) {
        let visible = page.is_some();
        let was_visible = self.tray_visible.replace(visible);

        if let Some(page) = page {
            if self.sidepanel_visible.get() || self.sidepanel.is_active() {
                self.hide_sidepanel_immediately();
            }
            // Only the Calendar hugs the bottom-left clock that opens it. Every
            // other page belongs to the right-hand tray cluster, so it opens
            // straight above the icon that was clicked instead of jumping to
            // the far side of the screen.
            let anchor_left = matches!(page, TrayPage::Calendar);
            self.tray.stack.set_visible_child_name(PAGE_ACTIVE);
            self.tray.window.set_resizable(true);
            if self.tray_anchor_left.replace(Some(anchor_left)) != Some(anchor_left) || !was_visible
            {
                self.tray.window.set_anchor(Edge::Top, false);
                self.tray.window.set_anchor(Edge::Bottom, true);
                self.tray.window.set_anchor(Edge::Left, anchor_left);
                self.tray.window.set_anchor(Edge::Right, !anchor_left);
                self.tray
                    .window
                    .set_margin(Edge::Bottom, if self.panel.is_island() { 58 } else { 8 });
                self.tray
                    .window
                    .set_margin(Edge::Left, if anchor_left { 10 } else { 0 });
                self.tray
                    .window
                    .set_margin(Edge::Right, if anchor_left { 0 } else { 10 });
            }
            let (width, height) = self.tray.size();
            // Only request a new surface size when it actually changed: a page
            // switch that keeps the geometry must not queue a relayout (and a
            // redundant configure) of the tray surface.
            let resized = self.tray.window.width_request() != width
                || self.tray.window.height_request() != height;
            self.tray.window.set_size_request(width, height);
            self.tray.window.set_default_size(width, height);
            // On demand, never exclusive: an exclusive layer surface takes the
            // keyboard away from every client, which also clears their data
            // device focus and makes their clipboard reads come back empty.
            // `OnDemand` still delivers keys while the picker has focus.
            self.tray.window.set_keyboard_mode(KeyboardMode::OnDemand);
            if !was_visible && !self.tray.window.is_visible() {
                self.tray.window.present();
            }
            // Opening is the last chance to repaint before the first frame:
            // a popover that stayed closed across a Tinted Surfaces toggle
            // would otherwise present the tint it was last painted with.
            refresh_tree(self.tray.window.upcast_ref());
            apply_input_region(&self.tray.window, true);
            if !was_visible {
                self.tray.show();
            }
            if resized {
                self.tray.window.queue_resize();
            }
        } else {
            self.tray_anchor_left.set(None);
            self.tray.window.set_keyboard_mode(KeyboardMode::None);
            if !was_visible && !self.tray.is_active() {
                return;
            }
            if !self.tray.window.is_visible() {
                return;
            }
            // Input drops immediately; only the pixels fade and slide.
            apply_input_region(&self.tray.window, false);
            self.tray.hide();
        }
    }

    /// Shows or hides the right-edge Side Panel (`delima-sidepanel`).
    pub fn set_sidepanel_visible(&self, visible: bool) {
        let was_visible = self.sidepanel_visible.replace(visible);

        if visible {
            if self.tray_visible.get() || self.tray.is_active() {
                self.hide_tray_immediately();
            }
            self.sidepanel.stack.set_visible_child_name(PAGE_ACTIVE);
            self.sidepanel.window.set_resizable(true);
            if !was_visible {
                self.sidepanel.window.set_anchor(Edge::Left, false);
                self.sidepanel.window.set_anchor(Edge::Top, true);
                self.sidepanel.window.set_anchor(Edge::Bottom, true);
                self.sidepanel.window.set_anchor(Edge::Right, true);
                self.sidepanel.window.set_margin(Edge::Top, 10);
                self.sidepanel
                    .window
                    .set_margin(Edge::Bottom, if self.panel.is_island() { 58 } else { 10 });
                self.sidepanel.window.set_margin(Edge::Right, 10);
                self.sidepanel.window.set_margin(Edge::Left, 0);
                self.sidepanel.window.set_size_request(340, -1);
                self.sidepanel.window.set_default_size(340, -1);
                self.sidepanel
                    .window
                    .set_keyboard_mode(KeyboardMode::OnDemand);
                if !self.sidepanel.window.is_visible() {
                    self.sidepanel.window.present();
                }
            }
            refresh_tree(self.sidepanel.window.upcast_ref());
            apply_input_region(&self.sidepanel.window, true);
            if !was_visible {
                self.sidepanel.show();
            }
            self.sidepanel.window.queue_resize();
        } else {
            self.sidepanel.window.set_keyboard_mode(KeyboardMode::None);
            if !was_visible && !self.sidepanel.is_active() {
                return;
            }
            if !self.sidepanel.window.is_visible() {
                return;
            }
            apply_input_region(&self.sidepanel.window, false);
            self.sidepanel.hide();
        }
    }

    /// Immediately collapses `delima-tray-popover` without a fade-out so it
    /// cannot ghost over `delima-sidepanel` during direct transitions.
    fn hide_tray_immediately(&self) {
        self.tray_visible.set(false);
        self.tray_anchor_left.set(None);
        self.tray.collapse_now();
    }

    /// Immediately collapses `delima-sidepanel` without a fade-out so it
    /// cannot ghost over `delima-tray-popover` during direct transitions.
    fn hide_sidepanel_immediately(&self) {
        self.sidepanel_visible.set(false);
        self.sidepanel.collapse_now();
    }

    /// Applies the chrome treatment to every mounted layer surface.
    ///
    /// The layer windows are separate GTK roots, so the CSS class the view sets
    /// on its own root does not reach them. Transparent keeps the tint; Solid
    /// paints opaque chrome.
    pub fn apply_surface_mode(&self, mode: tupai::SurfaceMode) {
        for window in self.windows() {
            for class in tupai::SurfaceMode::ALL {
                window.remove_css_class(class.css_class());
            }
            window.add_css_class(mode.css_class());
            invalidate(&window);
        }
    }

    /// Applies the light/dark glass scope to every mounted layer window.
    ///
    /// Each layer window is a separate GTK root, so a class set on the view's
    /// own root never reaches them; without this the tray popover and the Side
    /// Panel keep the previous scheme until they are rebuilt.
    pub fn apply_glass_scheme(&self, dark: bool) {
        for window in self.windows() {
            apply_glass_class(&window, dark);
            invalidate(&window);
        }
    }

    /// Invalidates and repaints every mounted layer surface.
    ///
    /// An appearance change rewrites the palette tokens, but a surface that is
    /// not on screen has no frame to invalidate: GTK only rebuilds its style
    /// when it is next drawn. Asking every window and its whole widget tree to
    /// resize and redraw now means the popover that opens a moment later is
    /// painted with the tokens that are actually in effect.
    pub fn refresh_all(&self) {
        for window in self.windows() {
            refresh_tree(window.upcast_ref());
        }
    }

    /// Repaints only the tray popover and the Side Panel.
    ///
    /// A translucent-chrome slider moves no surface mode or scheme, but it does
    /// move the glass alpha: the two popups can be opened a moment later, so
    /// they are invalidated while the already-mapped surfaces are left to
    /// repaint themselves from the provider reload.
    pub fn refresh_popups(&self) {
        for window in [&self.tray_window, &self.sidepanel_window] {
            refresh_tree(window.upcast_ref());
        }
    }

    fn windows(&self) -> Vec<gtk::Window> {
        let mut windows = vec![
            self.panel_window.clone(),
            self.overlay_window.clone(),
            self.toast_window.clone(),
            self.alt_tab_window.clone(),
            self.osd_window.clone(),
            self.tray_window.clone(),
            self.sidepanel_window.clone(),
            self.osk_window.clone(),
        ];
        if let Some(wallpaper) = self.wallpaper_window.as_ref() {
            windows.push(wallpaper.clone());
        }
        windows
    }

    /// Re-measures an open Tray Popover after its content changed.
    pub fn refresh_tray(&self) {
        if self.tray_visible.get() {
            let (width, height) = self.tray.size();
            self.tray.window.set_default_size(width, height);
            self.tray.window.set_size_request(width, height);
            self.tray.window.queue_resize();
        }
    }
}

/// Bottom panel surface controller.
///
/// `wanted` is the last request, `visible` what the surface currently shows and
/// `blocked` the overlay's hold on the screen.
#[derive(Clone)]
struct PanelCtl {
    window: gtk::Window,
    stack: gtk::Stack,
    content: gtk::Box,
    height: Rc<Cell<i32>>,
    visible: Rc<Cell<bool>>,
    mode: Rc<Cell<BarMode>>,
    wanted: Rc<Cell<BarMode>>,
}

impl PanelCtl {
    fn is_island(&self) -> bool {
        self.wanted.get() == BarMode::Island
    }

    fn set_mode(&self, mode: BarMode) {
        self.wanted.set(mode);
        self.apply();
    }

    /// Morphs `"delima-shell"` to `wanted`.
    fn apply(&self) {
        let wanted = self.wanted.get();
        let active = wanted != BarMode::Hidden;
        if self.mode.get() == wanted {
            apply_input_region(&self.window, active);
            return;
        }
        self.mode.set(wanted);
        self.visible.set(active);
        match wanted {
            BarMode::Panel => self.expand_panel(),
            BarMode::Island => self.expand_island(),
            BarMode::Hidden => self.collapse(),
        }
    }

    fn set_height(&self, height: i32) {
        if self.height.replace(height) == height {
            return;
        }
        if self.mode.get() == BarMode::Panel {
            self.window.set_exclusive_zone(height);
            self.content.set_height_request(height);
            self.window.set_default_size(-1, height);
            self.window.set_size_request(-1, height);
            self.window.set_height_request(height);
            self.window.queue_resize();
        }
    }

    fn expand_panel(&self) {
        let height = self.height.get();
        self.window.set_layer(Layer::Top);
        self.window.set_keyboard_mode(KeyboardMode::None);
        self.content.set_height_request(height);
        self.stack.set_visible_child_name(PAGE_PANEL);
        self.window.set_resizable(true);
        self.window.set_anchor(Edge::Top, false);
        for edge in [Edge::Bottom, Edge::Left, Edge::Right] {
            self.window.set_anchor(edge, true);
        }
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            self.window.set_margin(edge, 0);
        }
        self.window.set_default_size(-1, height);
        self.window.set_size_request(-1, height);
        self.window.set_height_request(height);
        self.window.set_exclusive_zone(height);
        if !self.window.is_visible() {
            self.window.present();
        }
        apply_input_region(&self.window, true);
        self.window.queue_resize();
    }

    fn expand_island(&self) {
        self.window.set_layer(Layer::Overlay);
        self.window.set_keyboard_mode(KeyboardMode::None);
        self.window.set_exclusive_zone(-1);
        self.content.set_height_request(-1);
        self.stack.set_visible_child_name(PAGE_ISLAND);
        self.window.set_resizable(true);
        self.window.set_anchor(Edge::Top, false);
        self.window.set_anchor(Edge::Left, false);
        self.window.set_anchor(Edge::Right, false);
        self.window.set_anchor(Edge::Bottom, true);
        self.window.set_margin(Edge::Top, 0);
        self.window.set_margin(Edge::Left, 0);
        self.window.set_margin(Edge::Right, 0);
        self.window.set_margin(Edge::Bottom, 10);
        self.window.set_height_request(-1);
        self.window.set_size_request(1, 1);
        self.window.set_default_size(-1, -1);
        if !self.window.is_visible() {
            self.window.present();
        }
        apply_input_region(&self.window, true);
        self.window.queue_resize();
    }

    fn collapse(&self) {
        let already_collapsed = self.stack.visible_child_name().as_deref() == Some(PAGE_COLLAPSED);
        self.visible.set(false);
        self.mode.set(BarMode::Hidden);
        if already_collapsed {
            apply_input_region(&self.window, false);
            return;
        }
        self.window.set_layer(Layer::Top);
        self.window.set_exclusive_zone(-1);
        self.stack.set_visible_child_name(PAGE_COLLAPSED);
        self.window.set_resizable(true);
        self.content.set_height_request(1);
        self.window.set_size_request(1, 1);
        self.window.set_height_request(1);
        self.window.set_default_size(1, 1);
        self.window.set_anchor(Edge::Bottom, false);
        self.window.set_anchor(Edge::Right, false);
        self.window.set_anchor(Edge::Top, true);
        self.window.set_anchor(Edge::Left, true);
        self.window.set_margin(Edge::Bottom, 0);
        apply_input_region(&self.window, false);
        self.window.queue_resize();
        self.window.queue_draw();
    }
}

/// `Super` full overlay surface controller.
#[derive(Clone)]
struct OverlayCtl {
    window: gtk::Window,
    stack: gtk::Stack,
    container: gtk::Overlay,
    base: gtk::Box,
    input: Rc<RefCell<OverlayInput>>,
    /// Whether the surface currently owns the screen.
    expanded: Rc<Cell<bool>>,
    fade: Fade,
    panel: PanelCtl,
}

impl OverlayCtl {
    fn expand(&self, exclusive_keyboard: bool, interactive_pointer: bool) {
        let interactive = interactive_pointer;
        self.input.borrow_mut().interactive = interactive;
        self.container.set_can_target(interactive);
        self.base.set_can_target(interactive);
        self.window.set_keyboard_mode(if exclusive_keyboard {
            KeyboardMode::Exclusive
        } else {
            KeyboardMode::None
        });
        self.apply_panel_clearance();

        if self.expanded.replace(true) {
            // Already on screen: only the input/keyboard state can have changed.
            self.sync_input_region();
            return;
        }
        self.stack.set_visible_child_name(PAGE_ACTIVE);
        self.window.set_resizable(true);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            self.window.set_anchor(edge, true);
        }
        self.window.set_default_size(-1, -1);
        self.window.set_size_request(1, 1);
        // Never start at exactly zero: GTK elides the commit for a fully
        // transparent window, so the surface could stay unmapped until the
        // first fade tick. Re-opening during a fade-out keeps the current
        // opacity instead of snapping back to transparent.
        let start = if self.stack.visible_child_name().as_deref() == Some(PAGE_COLLAPSED) {
            OVERLAY_MIN_OPACITY
        } else {
            self.window.opacity().max(OVERLAY_MIN_OPACITY)
        };
        self.window.set_opacity(start);
        if !self.window.is_visible() {
            self.window.present();
        }
        self.sync_input_region();
        self.window.queue_resize();
        self.window.queue_draw();
        self.fade.to(1.0, None);
    }

    /// Keeps the overlay above a visible panel so the bar stays clickable.
    fn apply_panel_clearance(&self) {
        let clearance = if self.panel.wanted.get() == BarMode::Panel {
            self.panel.height.get().max(0)
        } else {
            0
        };
        self.window.set_margin(Edge::Bottom, clearance);
    }

    /// Applies the current full/empty input spec immediately.
    fn sync_input_region(&self) {
        let state = *self.input.borrow();
        apply_overlay_input_region(&self.window, state);
    }

    fn collapse(&self) {
        self.window.set_keyboard_mode(KeyboardMode::None);
        if !self.expanded.get() {
            return;
        }
        self.expanded.set(false);
        *self.input.borrow_mut() = OverlayInput { interactive: false };
        // Input drops at once; the pixels fade out on their own.
        self.sync_input_region();
        self.container.set_can_target(false);
        self.base.set_can_target(false);
        self.window.set_margin(Edge::Bottom, 0);
        let window = self.window.clone();
        let stack = self.stack.clone();
        let expanded = self.expanded.clone();
        let done: Box<dyn Fn()> = Box::new(move || {
            // A re-open during the fade keeps the surface as it is.
            if expanded.get() {
                return;
            }
            stack.set_visible_child_name(PAGE_COLLAPSED);
            // Restore opacity *before* the resize: a window at opacity 0
            // renders no frame, so GSK would elide the commit and the 1x1
            // buffer (the actual collapse) would never reach the compositor.
            window.set_opacity(1.0);
            window.set_resizable(true);
            window.set_size_request(1, 1);
            window.set_default_size(1, 1);
            // Keep one corner anchored (`Top | Left`) so opposing edges are
            // unlocked without centering a full-sized surface or triggering 0x0.
            window.set_anchor(Edge::Bottom, false);
            window.set_anchor(Edge::Right, false);
            window.set_anchor(Edge::Top, true);
            window.set_anchor(Edge::Left, true);
            apply_input_region(&window, false);
            window.queue_resize();
            window.queue_draw();
        });
        self.fade.to(0.0, Some(done));
    }
}

/// Compact transient toast surface controller (`delima-toast`).
#[derive(Clone)]
struct ToastCtl {
    window: gtk::Window,
    stack: gtk::Stack,
    /// The view's toast revealer, whose child is the toast card.
    revealer: Option<gtk::Revealer>,
    fade: Fade,
    visible: Rc<Cell<bool>>,
    /// Placement currently applied to the surface; `None` while collapsed.
    applied: Rc<RefCell<Option<ToastPlacement>>>,
    /// Surface size currently requested from the compositor.
    size: Rc<Cell<(i32, i32)>>,
}

impl ToastCtl {
    fn is_visible(&self) -> bool {
        self.visible.get()
    }

    /// The widget whose natural size defines the surface.
    fn content(&self) -> Option<gtk::Widget> {
        self.revealer.as_ref().and_then(|revealer| revealer.child())
    }

    /// Switches the surface anchors, margins and reveal transition to
    /// `placement`, clearing the opposite vertical anchor and unused margins.
    fn apply_placement(&self, placement: ToastPlacement) {
        apply_toast_placement(&self.window, self.revealer.as_ref(), placement);
    }

    /// Presents the toast surface sized to its content, anchored per
    /// `placement`.
    fn show(&self, placement: ToastPlacement) {
        let (min_w, nat_w, min_h, nat_h) = match self.content() {
            Some(content) => {
                let (min_w, nat_w, _, _) = content.measure(gtk::Orientation::Horizontal, -1);
                let (width, _) = toast_surface_size(min_w, nat_w, 1, 1);
                let (min_h, nat_h, _, _) = content.measure(gtk::Orientation::Vertical, width);
                (min_w, nat_w, min_h, nat_h)
            }
            None => (1, 1, 1, 1),
        };
        let (width, height) = toast_surface_size(min_w, nat_w, min_h, nat_h);

        let placement_changed = *self.applied.borrow() != Some(placement);
        let size_changed = self.size.get() != (width, height);
        let opening = !self.visible.get();
        if !opening && !placement_changed && !size_changed {
            return;
        }

        // Apply anchors, margins and transition BEFORE revealing so a mode
        // change never slides in from the stale edge.
        if placement_changed {
            self.apply_placement(placement);
            *self.applied.borrow_mut() = Some(placement);
        }
        if opening {
            self.visible.set(true);
            self.stack.set_visible_child_name(PAGE_ACTIVE);
            self.window.set_resizable(true);
            if !self.window.is_visible() {
                self.window.present();
            }
            if let Some(revealer) = self.revealer.as_ref() {
                revealer.set_can_target(true);
                revealer.set_reveal_child(true);
            }
            apply_input_region(&self.window, true);
            self.fade.to(1.0, None);
        }
        if size_changed {
            self.size.set((width, height));
            self.window.set_size_request(width, height);
            self.window.set_default_size(width, height);
        }
        if opening || placement_changed || size_changed {
            self.window.queue_resize();
            self.window.queue_draw();
        }
    }

    /// Fades the toast out, then collapses the surface to `1x1` with an empty
    /// input region so it can never intercept clicks meant for the desktop.
    fn hide(&self) {
        if !self.visible.replace(false) {
            // Already collapsing or collapsed: do not restart the fade or
            // re-apply an empty input region on every shell sync.
            return;
        }
        if let Some(revealer) = self.revealer.as_ref() {
            revealer.set_reveal_child(false);
            revealer.set_can_target(false);
        }
        apply_input_region(&self.window, false);
        let window = self.window.clone();
        let stack = self.stack.clone();
        let revealer = self.revealer.clone();
        let visible = self.visible.clone();
        let applied = self.applied.clone();
        let size = self.size.clone();
        let done: Box<dyn Fn()> = Box::new(move || {
            let reopened = visible.get()
                || revealer
                    .as_ref()
                    .is_some_and(|revealer| revealer.reveals_child());
            if reopened {
                // Re-shown while fading out: nothing to collapse.
                return;
            }
            stack.set_visible_child_name(PAGE_COLLAPSED);
            window.set_opacity(1.0);
            window.set_resizable(true);
            for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
                window.set_margin(edge, 0);
            }
            window.set_size_request(1, 1);
            window.set_default_size(1, 1);
            window.set_anchor(Edge::Bottom, false);
            window.set_anchor(Edge::Right, false);
            window.set_anchor(Edge::Top, true);
            window.set_anchor(Edge::Left, true);
            apply_input_region(&window, false);
            window.queue_resize();
            window.queue_draw();
            *applied.borrow_mut() = None;
            size.set((1, 1));
        });
        self.fade.to(0.0, Some(done));
    }
}

/// Result of applying a visibility request to a HUD surface model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HudChange {
    Expand,
    Collapse,
    Refresh,
    Noop,
}

/// Pure visibility model for a transient HUD surface.
///
/// Keeping the transition logic independent of GTK makes the fast
/// open → update → hide → reopen sequence unit-testable and guarantees a
/// repeated open never leaves the surface collapsed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HudVisibility {
    visible: bool,
}

impl HudVisibility {
    fn new() -> Self {
        Self { visible: false }
    }

    #[cfg(test)]
    fn is_visible(self) -> bool {
        self.visible
    }

    /// Applies a visibility request and reports what the surface must do.
    fn transition(&mut self, visible: bool) -> HudChange {
        if self.visible == visible {
            if visible {
                HudChange::Refresh
            } else {
                HudChange::Noop
            }
        } else {
            self.visible = visible;
            if visible {
                HudChange::Expand
            } else {
                HudChange::Collapse
            }
        }
    }
}

/// On-screen keyboard surface controller (`delima-osk`).
///
/// Bottom-anchored with exclusive zone `0` so showing it never shifts other
/// windows, and `KeyboardMode::None` so clicking a key never steals focus.
/// While hidden it collapses to `1x1` with an empty input region.
#[derive(Clone)]
struct OskCtl {
    window: gtk::Window,
    stack: gtk::Stack,
    content: gtk::Widget,
    visible: Rc<Cell<bool>>,
}

impl OskCtl {
    fn set(&self, visible: bool) {
        self.visible.set(visible);
        if visible {
            self.stack.set_visible_child_name(PAGE_ACTIVE);
            self.window.set_resizable(true);
            let (min_w, nat_w, _, _) = self.content.measure(gtk::Orientation::Horizontal, -1);
            let width = nat_w.max(min_w).max(1);
            let (min_h, nat_h, _, _) = self.content.measure(gtk::Orientation::Vertical, width);
            let height = nat_h.max(min_h).max(1);
            self.window.set_size_request(width, height);
            self.window.set_default_size(width, height);
            self.window.set_opacity(1.0);
            if !self.window.is_visible() {
                self.window.present();
            }
            apply_input_region(&self.window, true);
            self.window.queue_resize();
            self.window.queue_draw();
        } else {
            self.stack.set_visible_child_name(PAGE_COLLAPSED);
            apply_input_region(&self.window, false);
            self.window.set_size_request(1, 1);
            self.window.set_default_size(1, 1);
            self.window.set_opacity(1.0);
            self.window.queue_resize();
            self.window.queue_draw();
        }
    }

    fn set_panel_height(&self, height: i32) {
        self.window
            .set_margin(Edge::Bottom, osk_bottom_margin(height));
    }
}

/// Bottom margin that keeps the keyboard clear of the panel.
fn osk_bottom_margin(panel_height: i32) -> i32 {
    panel_height.max(0) + 8
}

/// Visual-only HUD surface controller (`delima-alt-tab`, `delima-osd`).
///
/// The surface spans the output while visible so GTK can center its content,
/// but it always keeps an empty input region and `KeyboardMode::None`: clicks
/// pass through and the compositor's Alt+Tab key handling is never disturbed.
/// Showing and hiding are immediate (no fade completion race).
#[derive(Clone)]
struct HudCtl {
    window: gtk::Window,
    stack: gtk::Stack,
    state: Rc<RefCell<HudVisibility>>,
}

impl HudCtl {
    /// Applies visibility immediately.
    fn set(&self, visible: bool) {
        let change = self.state.borrow_mut().transition(visible);
        match change {
            HudChange::Expand => self.expand(),
            HudChange::Collapse => self.collapse(),
            HudChange::Refresh | HudChange::Noop => {}
        }
    }

    fn expand(&self) {
        self.stack.set_visible_child_name(PAGE_ACTIVE);
        self.window.set_keyboard_mode(KeyboardMode::None);
        self.window.set_resizable(true);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            self.window.set_anchor(edge, true);
            self.window.set_margin(edge, 0);
        }
        self.window.set_default_size(-1, -1);
        self.window.set_size_request(1, 1);
        self.window.set_opacity(1.0);
        if !self.window.is_visible() {
            self.window.present();
        }
        apply_input_region(&self.window, false);
        self.window.queue_resize();
        self.window.queue_draw();
    }

    fn collapse(&self) {
        self.stack.set_visible_child_name(PAGE_COLLAPSED);
        self.window.set_keyboard_mode(KeyboardMode::None);
        self.window.set_opacity(1.0);
        self.window.set_resizable(true);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            self.window.set_margin(edge, 0);
        }
        self.window.set_size_request(1, 1);
        self.window.set_default_size(1, 1);
        self.window.set_anchor(Edge::Bottom, false);
        self.window.set_anchor(Edge::Right, false);
        self.window.set_anchor(Edge::Top, true);
        self.window.set_anchor(Edge::Left, true);
        apply_input_region(&self.window, false);
        self.window.queue_resize();
        self.window.queue_draw();
    }
}

/// Maximum width of the compact toast surface, in logical pixels.
const TOAST_MAX_WIDTH: i32 = 420;

/// Clamps the toast surface to its content bounds, capped at
/// [`TOAST_MAX_WIDTH`], so a long path never produces an oversized layer.
fn toast_surface_size(min_w: i32, nat_w: i32, min_h: i32, nat_h: i32) -> (i32, i32) {
    let width = nat_w.max(min_w).clamp(1, TOAST_MAX_WIDTH);
    let height = nat_h.max(min_h).max(1);
    (width, height)
}

/// Full anchor, margin and transition state of the toast surface.
///
/// Every field is absolute, so applying a placement never depends on the
/// previous state: switching between Top and Bottom cannot leave a stale
/// anchor or margin behind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ToastGeometry {
    anchor_top: bool,
    anchor_bottom: bool,
    anchor_left: bool,
    anchor_right: bool,
    margin_top: i32,
    margin_bottom: i32,
    margin_left: i32,
    margin_right: i32,
    transition: gtk::RevealerTransitionType,
}

impl ToastGeometry {
    fn from_placement(placement: ToastPlacement) -> Self {
        Self {
            anchor_top: placement.anchor == ToastAnchor::Top,
            anchor_bottom: placement.anchor == ToastAnchor::Bottom,
            anchor_left: false,
            anchor_right: true,
            margin_top: placement.margin_top.max(0),
            margin_bottom: placement.margin_bottom.max(0),
            margin_left: 0,
            margin_right: placement.margin_right.max(0),
            transition: placement.transition,
        }
    }

    fn apply(&self, window: &gtk::Window, revealer: Option<&gtk::Revealer>) {
        window.set_anchor(Edge::Top, self.anchor_top);
        window.set_anchor(Edge::Bottom, self.anchor_bottom);
        window.set_anchor(Edge::Left, self.anchor_left);
        window.set_anchor(Edge::Right, self.anchor_right);
        window.set_margin(Edge::Top, self.margin_top);
        window.set_margin(Edge::Bottom, self.margin_bottom);
        window.set_margin(Edge::Left, self.margin_left);
        window.set_margin(Edge::Right, self.margin_right);
        if let Some(revealer) = revealer {
            revealer.set_transition_type(self.transition);
        }
    }
}

/// Applies `placement` to a layer-shell toast window and its revealer.
fn apply_toast_placement(
    window: &gtk::Window,
    revealer: Option<&gtk::Revealer>,
    placement: ToastPlacement,
) {
    ToastGeometry::from_placement(placement).apply(window, revealer);
}

/// Tray popover / side panel surface controller.
#[derive(Clone)]
struct PopupCtl {
    window: gtk::Window,
    stack: gtk::Stack,
    /// Tray content box, measured to size its window (`None` for the panel).
    content: Option<gtk::Box>,
    /// Slide + clip container (`SlideUp` for the tray, `SlideLeft` for the panel).
    revealer: gtk::Revealer,
    fade: Fade,
}

impl PopupCtl {
    /// Natural `(width, height)` of the popover content.
    fn size(&self) -> (i32, i32) {
        self.content.as_ref().map_or((340, 200), tray_size)
    }

    fn is_active(&self) -> bool {
        self.fade.is_running()
            || self.stack.visible_child_name().as_deref() == Some(PAGE_ACTIVE)
            || self.window.width() > 1
            || self.window.height() > 1
    }

    fn show(&self) {
        // Input is granted here, at the start of the reveal, so the popover is
        // clickable the moment it appears rather than only once the slide ends.
        self.revealer.set_can_target(true);
        apply_input_region(&self.window, true);
        self.revealer.set_reveal_child(true);
        self.fade.to(1.0, None);
    }

    /// Fades and slides out, then collapses the surface to `1x1`.
    ///
    /// Input and keyboard focus drop *before* the animation starts, not when
    /// it finishes: a popover that kept its input region through the fade would
    /// swallow the very click that dismissed it, and the surface would then sit
    /// invisibly over the desktop until the next event.
    fn hide(&self) {
        self.revealer.set_reveal_child(false);
        self.revealer.set_can_target(false);
        apply_input_region(&self.window, false);
        self.window.set_keyboard_mode(KeyboardMode::None);
        let window = self.window.clone();
        let stack = self.stack.clone();
        let revealer = self.revealer.clone();
        let done: Box<dyn Fn()> = Box::new(move || {
            if revealer.reveals_child() {
                // Re-opened while fading out: nothing to collapse.
                return;
            }
            collapse_popup_window(&window, &stack);
        });
        self.fade.to(0.0, Some(done));
    }

    /// Immediately drops input, cancels any fade, and collapses to `1x1`.
    fn collapse_now(&self) {
        self.fade.cancel();
        self.revealer.set_reveal_child(false);
        self.revealer.set_can_target(false);
        self.window.set_keyboard_mode(KeyboardMode::None);
        collapse_popup_window(&self.window, &self.stack);
    }
}

fn collapse_popup_window(window: &gtk::Window, stack: &gtk::Stack) {
    stack.set_visible_child_name(PAGE_COLLAPSED);
    // Same reason as the overlay: opacity 0 elides the frame, so the
    // 1x1 collapse would never be committed.
    window.set_opacity(1.0);
    window.set_resizable(true);
    window.set_margin(Edge::Bottom, 0);
    window.set_margin(Edge::Left, 0);
    window.set_margin(Edge::Right, 0);
    window.set_size_request(1, 1);
    window.set_default_size(1, 1);
    window.set_anchor(Edge::Bottom, false);
    window.set_anchor(Edge::Right, false);
    window.set_anchor(Edge::Top, true);
    window.set_anchor(Edge::Left, true);
    apply_input_region(window, false);
    window.queue_resize();
    window.queue_draw();
}

/// Completion callback of a fade transition.
type FadeCompletion = Rc<RefCell<Option<Box<dyn Fn()>>>>;

/// One-shot opacity animation for a layer window.
#[derive(Clone)]
struct Fade {
    window: gtk::Window,
    duration_ms: f64,
    timer: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    /// Hard-deadline finalizer for the running transition.
    deadline: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    /// Completion callback of the running transition.
    done: FadeCompletion,
    /// Opacity the running transition ends at.
    target: Rc<Cell<f64>>,
    /// Identifies the current transition; stale timers become no-ops.
    generation: Rc<Cell<u64>>,
}

impl Fade {
    fn new(window: &gtk::Window, duration_ms: u32) -> Self {
        Self {
            window: window.clone(),
            duration_ms: f64::from(duration_ms.max(1)),
            timer: Rc::new(RefCell::new(None)),
            deadline: Rc::new(RefCell::new(None)),
            done: Rc::new(RefCell::new(None)),
            target: Rc::new(Cell::new(1.0)),
            generation: Rc::new(Cell::new(0)),
        }
    }

    fn is_running(&self) -> bool {
        self.timer.borrow().is_some() || self.deadline.borrow().is_some()
    }

    /// Drops the running transition and its completion callback.
    fn cancel(&self) {
        if let Some(source) = self.timer.borrow_mut().take() {
            source.remove();
        }
        if let Some(source) = self.deadline.borrow_mut().take() {
            source.remove();
        }
        self.done.borrow_mut().take();
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    /// Fades the window to `target`, then runs `done` exactly once.
    ///
    /// Retargeting mid-flight continues from the current opacity, so a re-open
    /// during a fade-out reverses smoothly instead of snapping.
    ///
    /// Every transition is backed by two timers: the 16 ms step timer and a
    /// hard deadline `FADE_DEADLINE_SLACK` after it. A frame skipped at
    /// `opacity == 0.0` therefore cannot strand the surface half-collapsed or
    /// keep `panel.blocked` set — the deadline finalizes the transition even if
    /// no frame is ever painted. A generation counter makes the completion
    /// idempotent and stops a superseded transition from running its callback.
    fn to(&self, target: f64, done: Option<Box<dyn Fn()>>) {
        self.cancel();
        let generation = self.generation.get();
        self.target.set(target);
        *self.done.borrow_mut() = done;
        let start = self.window.opacity();
        let invisible = target <= 0.0 && start < OVERLAY_INVISIBLE;
        if (start - target).abs() < 0.001 || invisible {
            self.window.set_opacity(target);
            self.finish(generation);
            return;
        }
        let duration = self.duration_ms;
        let started = Instant::now();

        let step = self.clone();
        let timer = self.timer.clone();
        let source = gtk::glib::timeout_add_local(ANIM_STEP, move || {
            if step.generation.get() != generation {
                // Stale source: leave any newer transition's slot untouched.
                return gtk::glib::ControlFlow::Break;
            }
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            let t = (elapsed / duration).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - t).powi(3);
            step.window.set_opacity(start + (target - start) * eased);
            if t < 1.0 {
                return gtk::glib::ControlFlow::Continue;
            }
            // Drop the id without removing it: this source is finishing anyway.
            *timer.borrow_mut() = None;
            step.finish(generation);
            gtk::glib::ControlFlow::Break
        });
        *self.timer.borrow_mut() = Some(source);

        let deadline = self.clone();
        let slot = self.deadline.clone();
        let wait = Duration::from_millis(duration.max(1.0) as u64 + FADE_DEADLINE_SLACK);
        let source = gtk::glib::timeout_add_local_once(wait, move || {
            if deadline.generation.get() != generation {
                return;
            }
            *slot.borrow_mut() = None;
            deadline.finish(generation);
        });
        *self.deadline.borrow_mut() = Some(source);
    }

    /// Completes transition `generation` if it is still the current one.
    ///
    /// Sets the exact target opacity and runs the completion callback, so a
    /// collapse always restores the panel even when the step timer was skipped.
    fn finish(&self, generation: u64) {
        if self.generation.get() != generation {
            return;
        }
        self.generation.set(generation.wrapping_add(1));
        if let Some(source) = self.timer.borrow_mut().take() {
            source.remove();
        }
        if let Some(source) = self.deadline.borrow_mut().take() {
            source.remove();
        }
        self.window.set_opacity(self.target.get());
        let done = self.done.borrow_mut().take();
        if let Some(done) = done {
            done();
        }
    }
}

/// Mounts the native layer surfaces.
pub fn mount(
    application: &gtk::Application,
    parts: NativeParts,
    panel_height: i32,
) -> NativeWindows {
    // ---- Background: wallpaper -------------------------------------------
    let wallpaper_window = parts.wallpaper.map(|wallpaper| {
        let window = gtk::Window::builder()
            .application(application)
            .decorated(false)
            .build();
        window.add_css_class("delima-layer");
        window.add_css_class("delima-native");
        window.set_default_size(1, 1);
        window.set_size_request(1, 1);
        window.set_child(Some(&wallpaper));
        configure(
            &window,
            Layer::Background,
            &[Edge::Top, Edge::Bottom, Edge::Left, Edge::Right],
            -1,
            KeyboardMode::None,
            "delima-wallpaper",
        );
        window.present();
        window
    });

    // ---- Unified Morphing Bar: Panel ↔ Island (`delima-shell`) -----------
    let panel_window = gtk::Window::builder()
        .application(application)
        .decorated(false)
        .build();
    panel_window.add_css_class("delima-layer");
    panel_window.add_css_class("delima-native");
    panel_window.set_default_size(-1, panel_height);
    panel_window.set_size_request(-1, panel_height);
    panel_window.set_height_request(panel_height);
    let panel_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    panel_box.set_valign(gtk::Align::End);
    panel_box.set_height_request(panel_height);
    panel_box.append(&parts.panel);
    let island_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    island_box.set_valign(gtk::Align::End);
    island_box.set_halign(gtk::Align::Center);
    island_box.append(&parts.island);

    let panel_stack = gtk::Stack::new();
    panel_stack.set_vhomogeneous(false);
    panel_stack.set_hhomogeneous(false);
    panel_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    panel_stack.set_transition_duration(140);
    let panel_collapsed = gtk::DrawingArea::new();
    panel_collapsed.set_content_width(1);
    panel_collapsed.set_content_height(1);
    panel_collapsed.set_size_request(1, 1);
    panel_collapsed.set_can_target(false);
    panel_collapsed.set_draw_func(|_, cr, _, _| {
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.004);
        let _ = cr.paint();
    });
    panel_stack.add_named(&panel_box, Some(PAGE_PANEL));
    panel_stack.add_named(&island_box, Some(PAGE_ISLAND));
    panel_stack.add_named(&panel_collapsed, Some(PAGE_COLLAPSED));
    panel_stack.set_visible_child_name(PAGE_PANEL);

    panel_window.set_child(Some(&panel_stack));
    configure(
        &panel_window,
        Layer::Top,
        &[Edge::Bottom, Edge::Left, Edge::Right],
        panel_height,
        KeyboardMode::None,
        "delima-shell",
    );
    let panel_visible = Rc::new(Cell::new(true));
    install_input_region_invariant(&panel_window, &panel_visible);
    {
        let stack = panel_stack.clone();
        panel_window.connect_realize(move |win| {
            if let Some(surface) = win.surface() {
                for prop in ["width", "height"] {
                    let w = win.clone();
                    let s = stack.clone();
                    surface.connect_notify_local(Some(prop), move |_, _| {
                        if s.visible_child_name().as_deref() == Some(PAGE_COLLAPSED) {
                            w.queue_draw();
                        }
                    });
                }
            }
        });
    }
    panel_window.present();

    // ---- Overlay: scrim, Start Sheet, Workspace Overview ----------------
    let overlay_window = gtk::Window::builder()
        .application(application)
        .decorated(false)
        .build();
    overlay_window.add_css_class("delima-layer");
    overlay_window.add_css_class("delima-native");
    overlay_window.set_default_size(1, 1);
    overlay_window.set_size_request(1, 1);
    let overlay_base = gtk::Box::new(gtk::Orientation::Vertical, 0);
    overlay_base.set_hexpand(true);
    overlay_base.set_vexpand(true);
    overlay_base.set_can_target(false);
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("delima-overlay-root");
    overlay.set_can_target(false);
    overlay.set_child(Some(&overlay_base));
    for widget in [&parts.scrim, &parts.drawer, &parts.ws_overview] {
        overlay.add_overlay(widget);
    }
    let overlay_stack = collapsible_stack(&overlay, PAGE_COLLAPSED);
    overlay_window.set_child(Some(&overlay_stack));
    configure(
        &overlay_window,
        Layer::Overlay,
        &[Edge::Top, Edge::Left],
        -1,
        KeyboardMode::None,
        "delima-overlay",
    );
    let overlay_input = Rc::new(RefCell::new(OverlayInput { interactive: false }));
    install_overlay_input_region(&overlay_window, &overlay_input);

    // ---- Overlay: compact transient toast (`delima-toast`) ----------------
    // Kept off `delima-overlay`: the compositor drops pointer input on that
    // namespace while the Drawer/Workspace Overview are closed, which made the
    // toast's "Open Folder" button unclickable. A dedicated layer surface has
    // no such gate and exposes only the toast's own bounds.
    let toast_window = gtk::Window::builder()
        .application(application)
        .decorated(false)
        .build();
    toast_window.add_css_class("delima-layer");
    toast_window.add_css_class("delima-native");
    toast_window.set_default_size(1, 1);
    toast_window.set_size_request(1, 1);
    // `parts.toast` is the view's own revealer wrapping the toast card;
    // hosting it directly lets the shell's show/hide logic drive the
    // animation while this controller owns surface geometry, placement and
    // input.
    let toast_stack = collapsible_stack(&parts.toast, PAGE_COLLAPSED);
    toast_window.set_child(Some(&toast_stack));
    configure(
        &toast_window,
        Layer::Overlay,
        &[Edge::Bottom, Edge::Right],
        // Measure the bottom margin strictly from the output's bottom edge so
        // the toast's placement doesn't stack the panel's exclusive zone on
        // top of its own margin.
        -1,
        KeyboardMode::None,
        "delima-toast",
    );
    let toast_visible = Rc::new(Cell::new(false));
    install_input_region_invariant(&toast_window, &toast_visible);

    // ---- Overlay: reusable per-item Tray Popover -------------------------
    let tray_window = gtk::Window::builder()
        .application(application)
        .decorated(false)
        .build();
    tray_window.add_css_class("delima-layer");
    tray_window.add_css_class("delima-native");
    tray_window.set_default_size(1, 1);
    tray_window.set_size_request(1, 1);
    let tray_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    tray_content.append(&parts.quick_popover);
    let tray_revealer = revealer(gtk::RevealerTransitionType::SlideUp, TRAY_FADE_MS);
    tray_revealer.set_child(Some(&tray_content));
    let tray_stack = collapsible_stack(&tray_revealer, PAGE_COLLAPSED);
    tray_window.set_child(Some(&tray_stack));
    configure(
        &tray_window,
        Layer::Overlay,
        &[Edge::Top, Edge::Left],
        0,
        KeyboardMode::None,
        "delima-tray-popover",
    );

    let tray_visible = Rc::new(Cell::new(false));
    install_input_region_invariant(&tray_window, &tray_visible);

    // ---- Overlay: right-edge Side Panel ----------------------------------
    let sidepanel_window = gtk::Window::builder()
        .application(application)
        .decorated(false)
        .build();
    sidepanel_window.add_css_class("delima-layer");
    sidepanel_window.add_css_class("delima-native");
    sidepanel_window.set_default_size(1, 1);
    sidepanel_window.set_size_request(1, 1);
    let sidepanel_revealer = revealer(gtk::RevealerTransitionType::SlideLeft, SIDE_FADE_MS);
    sidepanel_revealer.set_child(Some(&parts.side_panel));
    let sidepanel_stack = collapsible_stack(&sidepanel_revealer, PAGE_COLLAPSED);
    sidepanel_window.set_child(Some(&sidepanel_stack));
    configure(
        &sidepanel_window,
        Layer::Overlay,
        &[Edge::Top, Edge::Left],
        0,
        KeyboardMode::None,
        "delima-sidepanel",
    );

    let sidepanel_visible = Rc::new(Cell::new(false));
    install_input_region_invariant(&sidepanel_window, &sidepanel_visible);

    // ---- Overlay: standalone Alt+Tab HUD (`delima-alt-tab`) --------------
    // Kept off `delima-overlay` so the compositor's overlay gate (closed while
    // Drawer/Workspace Overview are not open) can never hide the switcher.
    // The surface is visual-only: `KeyboardMode::None` lets the compositor
    // own Alt+Tab keys, and the empty input region lets clicks pass through.
    let alt_tab_window = gtk::Window::builder()
        .application(application)
        .decorated(false)
        .build();
    alt_tab_window.add_css_class("delima-layer");
    alt_tab_window.add_css_class("delima-native");
    alt_tab_window.set_default_size(1, 1);
    alt_tab_window.set_size_request(1, 1);
    let alt_tab_page = hud_page(&parts.alt_tab);
    let alt_tab_stack = collapsible_stack(&alt_tab_page, PAGE_COLLAPSED);
    alt_tab_window.set_child(Some(&alt_tab_stack));
    configure(
        &alt_tab_window,
        Layer::Overlay,
        &[Edge::Top, Edge::Left],
        -1,
        KeyboardMode::None,
        "delima-alt-tab",
    );
    let alt_tab_ctl = HudCtl {
        window: alt_tab_window.clone(),
        stack: alt_tab_stack,
        state: Rc::new(RefCell::new(HudVisibility::new())),
    };
    install_input_region_invariant(&alt_tab_window, &Rc::new(Cell::new(false)));

    // ---- Overlay: standalone volume/brightness OSD (`delima-osd`) --------
    let osd_window = gtk::Window::builder()
        .application(application)
        .decorated(false)
        .build();
    osd_window.add_css_class("delima-layer");
    osd_window.add_css_class("delima-native");
    osd_window.set_default_size(1, 1);
    osd_window.set_size_request(1, 1);
    let osd_page = hud_page(&parts.osd);
    let osd_stack = collapsible_stack(&osd_page, PAGE_COLLAPSED);
    osd_window.set_child(Some(&osd_stack));
    configure(
        &osd_window,
        Layer::Overlay,
        &[Edge::Top, Edge::Left],
        -1,
        KeyboardMode::None,
        "delima-osd",
    );
    let osd_ctl = HudCtl {
        window: osd_window.clone(),
        stack: osd_stack,
        state: Rc::new(RefCell::new(HudVisibility::new())),
    };
    install_input_region_invariant(&osd_window, &Rc::new(Cell::new(false)));

    // ---- Overlay: on-screen keyboard (`delima-osk`) ----------------------
    // Bottom-anchored with exclusive zone 0 and KeyboardMode::None: the
    // keyboard never shifts windows and never steals focus from the app being
    // typed into. Hidden it collapses to 1x1 with an empty input region.
    let osk_window = gtk::Window::builder()
        .application(application)
        .decorated(false)
        .build();
    osk_window.add_css_class("delima-layer");
    osk_window.add_css_class("delima-native");
    osk_window.set_default_size(1, 1);
    osk_window.set_size_request(1, 1);
    let osk_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    osk_content.set_halign(gtk::Align::Center);
    osk_content.set_valign(gtk::Align::End);
    osk_content.append(&parts.osk);
    let osk_stack = collapsible_stack(&osk_content, PAGE_COLLAPSED);
    osk_window.set_child(Some(&osk_stack));
    configure(
        &osk_window,
        Layer::Overlay,
        &[Edge::Bottom],
        0,
        KeyboardMode::None,
        "delima-osk",
    );
    osk_window.set_margin(Edge::Bottom, osk_bottom_margin(panel_height));
    let osk_visible = Rc::new(Cell::new(false));
    install_input_region_invariant(&osk_window, &osk_visible);

    // Deterministic Layer::Overlay z-order (bottom -> top):
    //   delima-overlay < delima-toast < delima-tray-popover < delima-sidepanel
    //   < delima-osk < delima-osd < delima-alt-tab
    // Presenting all collapsed at startup ensures the Alt+Tab HUD and OSD sit
    // above every other shell surface.
    overlay_window.present();
    apply_input_region(&overlay_window, false);
    toast_window.present();
    apply_input_region(&toast_window, false);
    tray_window.present();
    apply_input_region(&tray_window, false);
    // Collapsed surfaces stay invisible; the popups fade in from here.
    tray_window.set_opacity(0.0);
    sidepanel_window.present();
    apply_input_region(&sidepanel_window, false);
    sidepanel_window.set_opacity(0.0);
    osd_window.present();
    apply_input_region(&osd_window, false);
    alt_tab_window.present();
    apply_input_region(&alt_tab_window, false);
    osk_window.present();
    apply_input_region(&osk_window, false);

    let panel = PanelCtl {
        window: panel_window.clone(),
        stack: panel_stack,
        content: panel_box,
        height: Rc::new(Cell::new(panel_height)),
        visible: panel_visible,
        mode: Rc::new(Cell::new(BarMode::Panel)),
        wanted: Rc::new(Cell::new(BarMode::Panel)),
    };
    let overlay_ctl = OverlayCtl {
        window: overlay_window.clone(),
        stack: overlay_stack,
        container: overlay,
        base: overlay_base,
        input: overlay_input,
        expanded: Rc::new(Cell::new(false)),
        fade: Fade::new(&overlay_window, OVERLAY_FADE_MS),
        panel: panel.clone(),
    };

    NativeWindows {
        panel_window,
        panel,
        overlay_window,
        overlay: overlay_ctl,
        toast: ToastCtl {
            window: toast_window.clone(),
            stack: toast_stack,
            revealer: parts.toast.clone().downcast::<gtk::Revealer>().ok(),
            fade: Fade::new(&toast_window, OVERLAY_FADE_MS),
            visible: toast_visible,
            applied: Rc::new(RefCell::new(None)),
            size: Rc::new(Cell::new((1, 1))),
        },
        toast_window,
        alt_tab: alt_tab_ctl,
        alt_tab_window,
        osd: osd_ctl,
        osd_window,
        tray: PopupCtl {
            window: tray_window.clone(),
            stack: tray_stack,
            content: Some(tray_content),
            revealer: tray_revealer,
            fade: Fade::new(&tray_window, TRAY_FADE_MS),
        },
        tray_window,
        tray_visible,
        tray_anchor_left: Cell::new(None),
        sidepanel: PopupCtl {
            window: sidepanel_window.clone(),
            stack: sidepanel_stack,
            content: None,
            revealer: sidepanel_revealer,
            fade: Fade::new(&sidepanel_window, SIDE_FADE_MS),
        },
        sidepanel_window,
        sidepanel_visible,
        osk: OskCtl {
            window: osk_window.clone(),
            stack: osk_stack,
            content: osk_content.upcast(),
            visible: osk_visible,
        },
        osk_window,
        wallpaper_window,
    }
}

/// Adds or removes the light-glass scope class on a layer window.
pub fn apply_glass_class(window: &gtk::Window, dark: bool) {
    if dark {
        window.remove_css_class("tupai-light-glass");
    } else {
        window.add_css_class("tupai-light-glass");
    }
}

/// Queues a layout and a full repaint of one layer window.
fn invalidate(window: &gtk::Window) {
    window.queue_resize();
    window.queue_draw();
}

/// Queues a resize and a redraw for `widget` and every descendant.
///
/// `queue_draw` alone only invalidates the widget itself; a popover whose rows
/// carry their own backgrounds (lists, sections, scales, switches) needs the
/// whole subtree invalidated for the new palette tokens to take effect.
fn refresh_tree(widget: &gtk::Widget) {
    widget.queue_resize();
    widget.queue_draw();
    let mut child = widget.first_child();
    while let Some(current) = child {
        refresh_tree(&current);
        child = current.next_sibling();
    }
}

fn revealer(transition: gtk::RevealerTransitionType, duration_ms: u32) -> gtk::Revealer {
    let revealer = gtk::Revealer::new();
    revealer.set_transition_type(transition);
    revealer.set_transition_duration(duration_ms);
    revealer.set_reveal_child(false);
    revealer.set_valign(gtk::Align::Fill);
    revealer.set_halign(gtk::Align::Fill);
    revealer
}

/// Wraps a centered HUD child in a full-output overlay so `halign`/`valign`
/// placement matches the preview root (`Align::Center` / `Align::End`).
fn hud_page(active: &impl IsA<gtk::Widget>) -> gtk::Overlay {
    let page = gtk::Overlay::new();
    page.set_hexpand(true);
    page.set_vexpand(true);
    let backdrop = gtk::Box::new(gtk::Orientation::Vertical, 0);
    backdrop.set_hexpand(true);
    backdrop.set_vexpand(true);
    page.set_child(Some(&backdrop));
    page.add_overlay(active);
    page
}

fn collapsible_stack(active: &impl IsA<gtk::Widget>, initial: &str) -> gtk::Stack {
    let stack = gtk::Stack::new();
    stack.set_vhomogeneous(false);
    stack.set_hhomogeneous(false);
    stack.set_transition_type(gtk::StackTransitionType::None);

    // Emit a tiny 1x1 render node so GTK4/Mesa swaps a real 1x1 wl_buffer
    // instead of eliding the frame and leaving the previous large buffer attached.
    let collapsed = gtk::DrawingArea::new();
    collapsed.set_content_width(1);
    collapsed.set_content_height(1);
    collapsed.set_size_request(1, 1);
    collapsed.set_can_target(false);
    collapsed.set_draw_func(|_, cr, _, _| {
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.004);
        let _ = cr.paint();
    });

    stack.add_named(active, Some(PAGE_ACTIVE));
    stack.add_named(&collapsed, Some(PAGE_COLLAPSED));
    stack.set_visible_child_name(initial);
    stack
}

fn tray_size(content: &gtk::Box) -> (i32, i32) {
    let (min_w, nat_w, _, _) = content.measure(gtk::Orientation::Horizontal, -1);
    let width = nat_w.max(min_w).clamp(280, 420);
    let (min_h, nat_h, _, _) = content.measure(gtk::Orientation::Vertical, width);
    (width, nat_h.max(min_h).clamp(80, 520))
}

fn apply_input_region(window: &gtk::Window, interactive: bool) {
    let Some(surface) = window.surface() else {
        return;
    };
    if interactive {
        surface.set_input_region(None);
    } else {
        let empty = gtk::cairo::Region::create();
        surface.set_input_region(Some(&empty));
    }
}

/// The overlay window's input-region modes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputRegionSpec {
    Full,
    Empty,
}

/// Shared state for the overlay window's input region.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct OverlayInput {
    /// A full-screen sheet (drawer/overview) owns the screen.
    interactive: bool,
}

fn choose_overlay_input_spec(interactive: bool) -> InputRegionSpec {
    if interactive {
        InputRegionSpec::Full
    } else {
        InputRegionSpec::Empty
    }
}

fn overlay_input_spec(input: OverlayInput) -> InputRegionSpec {
    choose_overlay_input_spec(input.interactive)
}

fn apply_input_spec(surface: &gtk::gdk::Surface, spec: InputRegionSpec) {
    match spec {
        InputRegionSpec::Full => surface.set_input_region(None),
        InputRegionSpec::Empty => {
            let empty = gtk::cairo::Region::create();
            surface.set_input_region(Some(&empty));
        }
    }
}

fn apply_overlay_input_region(window: &gtk::Window, input: OverlayInput) {
    let Some(surface) = window.surface() else {
        return;
    };
    apply_input_spec(&surface, overlay_input_spec(input));
}

/// Keeps the overlay's input region in step with sheet/toast visibility and
/// the toast widget's live allocation across map, layout, resize and paint.
fn install_overlay_input_region(window: &gtk::Window, input: &Rc<RefCell<OverlayInput>>) {
    let applied: Rc<RefCell<Option<InputRegionSpec>>> = Rc::new(RefCell::new(None));
    let apply = {
        let input = input.clone();
        let applied = applied.clone();
        Rc::new(move |window: &gtk::Window, force: bool| {
            let Some(surface) = window.surface() else {
                return;
            };
            let state = *input.borrow();
            let spec = overlay_input_spec(state);
            if !force && *applied.borrow() == Some(spec) {
                return;
            }
            apply_input_spec(&surface, spec);
            *applied.borrow_mut() = Some(spec);
        })
    };
    {
        let apply = apply.clone();
        window.connect_map(move |win| apply(win, true));
    }
    {
        let apply = apply.clone();
        window.connect_realize(move |win| {
            if let Some(surface) = win.surface() {
                let w = win.clone();
                let a = apply.clone();
                surface.connect_layout(move |_, _, _| a(&w, true));
                for prop in ["width", "height"] {
                    let w = win.clone();
                    let a = apply.clone();
                    surface.connect_notify_local(Some(prop), move |_, _| a(&w, true));
                }
            }
            if let Some(clock) = win.frame_clock() {
                let w = win.clone();
                let a = apply.clone();
                clock.connect_after_paint(move |_| a(&w, false));
            }
        });
    }
}

/// Pure bookkeeping for a layer window's input-region invariant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InputRegionTracker {
    /// A commit happened while inactive; the next paint must clear input.
    dirty: bool,
    /// The last applied region was the empty one.
    applied_empty: bool,
}

impl InputRegionTracker {
    fn new(active: bool) -> Self {
        Self {
            dirty: !active,
            applied_empty: !active,
        }
    }

    /// The surface was mapped: always enforce `active`.
    fn mapped(&mut self, active: bool) -> bool {
        self.dirty = !active;
        self.applied_empty = !active;
        active
    }

    /// Layout/width/height changed. An active surface always reasserts its
    /// interactive region: resizing (for example a panel expanding from its
    /// `1x1` collapsed page) creates fresh surface state, even when the region
    /// was already non-empty before.
    fn geometry_changed(&mut self, active: bool) -> bool {
        self.dirty = !active;
        self.applied_empty = !active;
        active
    }

    /// After a paint, repair whichever region the commit needs.
    fn after_paint(&mut self, active: bool) -> Option<bool> {
        if !active {
            self.dirty = false;
            self.applied_empty = true;
            Some(false)
        } else if self.dirty || self.applied_empty {
            self.dirty = false;
            self.applied_empty = false;
            Some(true)
        } else {
            None
        }
    }
}

/// Keeps a layer window's `wl_surface` input region matching `interactive`
/// across map, GTK layout passes, and post-paint commits with zero polling.
fn install_input_region_invariant(window: &gtk::Window, interactive: &Rc<Cell<bool>>) {
    let tracker = Rc::new(RefCell::new(InputRegionTracker::new(interactive.get())));
    {
        let flag = interactive.clone();
        let tracker = tracker.clone();
        window.connect_map(move |win| {
            let active = flag.get();
            tracker.borrow_mut().mapped(active);
            apply_input_region(win, active);
        });
    }
    let flag = interactive.clone();
    window.connect_realize(move |win| {
        if let Some(surface) = win.surface() {
            let w = win.clone();
            let f = flag.clone();
            let t = tracker.clone();
            surface.connect_layout(move |_, _, _| {
                let active = f.get();
                t.borrow_mut().geometry_changed(active);
                apply_input_region(&w, active);
            });
            for prop in ["width", "height"] {
                let w = win.clone();
                let f = flag.clone();
                let t = tracker.clone();
                surface.connect_notify_local(Some(prop), move |_, _| {
                    let active = f.get();
                    t.borrow_mut().geometry_changed(active);
                    apply_input_region(&w, active);
                });
            }
        }
        if let Some(clock) = win.frame_clock() {
            let w = win.clone();
            let f = flag.clone();
            let t = tracker.clone();
            clock.connect_after_paint(move |_| {
                let active = f.get();
                if let Some(apply) = t.borrow_mut().after_paint(active) {
                    apply_input_region(&w, apply);
                }
            });
        }
    });
}

/// Applies the common layer-shell configuration.
fn configure(
    window: &gtk::Window,
    layer: Layer,
    anchors: &[Edge],
    exclusive_zone: i32,
    keyboard: KeyboardMode,
    namespace: &str,
) {
    window.init_layer_shell();
    window.set_layer(layer);
    for edge in anchors {
        window.set_anchor(*edge, true);
    }
    for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
        window.set_margin(edge, 0);
    }
    window.set_exclusive_zone(exclusive_zone);
    window.set_keyboard_mode(keyboard);
    window.set_namespace(Some(namespace));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the GTK main context until `predicate` holds or `timeout` passes.
    fn spin_until(timeout: Duration, predicate: impl Fn() -> bool) -> bool {
        let context = gtk::glib::MainContext::default();
        let started = Instant::now();
        loop {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if predicate() {
                return true;
            }
            if started.elapsed() >= timeout {
                return predicate();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn osk_bottom_margin_clears_the_panel() {
        assert_eq!(osk_bottom_margin(0), 8);
        assert_eq!(osk_bottom_margin(38), 46);
        assert_eq!(osk_bottom_margin(-5), 8);
    }

    #[test]
    fn geometry_changes_reassert_the_interactive_input_region() {
        // Regression: expanding from the 1x1 collapsed page used to skip
        // `apply_input_region(true)` because the previous region was not
        // empty, leaving the panel/island unclickable after Overview closed.
        let mut tracker = InputRegionTracker::new(true);
        assert!(tracker.mapped(true));
        assert!(!tracker.applied_empty);
        assert!(tracker.geometry_changed(true));
        assert!(!tracker.applied_empty);
        assert_eq!(tracker.after_paint(true), None);

        // Collapsing enforces the empty region across subsequent geometry
        // changes; expanding again must reassert the interactive one.
        assert!(!tracker.geometry_changed(false));
        assert!(tracker.applied_empty);
        assert_eq!(tracker.after_paint(false), Some(false));
        assert!(tracker.geometry_changed(true));
        assert!(!tracker.applied_empty);
        assert_eq!(tracker.after_paint(true), None);
    }

    #[test]
    fn hud_visibility_handles_fast_open_update_hide_reopen() {
        let mut state = HudVisibility::new();
        assert!(!state.is_visible());
        assert_eq!(state.transition(true), HudChange::Expand);
        assert!(state.is_visible());
        // Update while already visible refreshes without collapsing.
        assert_eq!(state.transition(true), HudChange::Refresh);
        assert!(state.is_visible());
        assert_eq!(state.transition(false), HudChange::Collapse);
        assert!(!state.is_visible());
        // Reopen immediately after a hide must expand again, never stay stuck.
        assert_eq!(state.transition(true), HudChange::Expand);
        assert!(state.is_visible());
        assert_eq!(state.transition(false), HudChange::Collapse);
        assert!(!state.is_visible());
        // Duplicate hide is a no-op rather than a second collapse.
        assert_eq!(state.transition(false), HudChange::Noop);
    }

    #[test]
    fn overlay_input_region_is_full_only_while_a_sheet_is_open() {
        assert_eq!(
            choose_overlay_input_spec(true),
            InputRegionSpec::Full,
            "a full-screen sheet keeps the whole surface interactive"
        );
        assert_eq!(
            choose_overlay_input_spec(false),
            InputRegionSpec::Empty,
            "a transient OSD/Alt-Tab overlay passes every click through"
        );
    }

    #[test]
    fn toast_surface_is_clamped_to_its_compact_bounds() {
        // A short toast keeps its natural content size.
        assert_eq!(toast_surface_size(120, 180, 44, 60), (180, 60));
        // A long path never widens the surface past the compact cap.
        assert_eq!(toast_surface_size(900, 1200, 44, 60), (TOAST_MAX_WIDTH, 60));
        // Degenerate measurements still produce a valid surface.
        assert_eq!(toast_surface_size(0, 0, 0, 0), (1, 1));
    }

    #[test]
    fn toast_geometry_is_always_bottom_right_slide_up() {
        for mode in [
            crate::shell_state::ShellMode::Normal,
            crate::shell_state::ShellMode::Drawer,
            crate::shell_state::ShellMode::Fullscreen,
            crate::shell_state::ShellMode::WorkspaceOverview,
            crate::shell_state::ShellMode::FullscreenPeek,
            crate::shell_state::ShellMode::FullscreenDrawer,
        ] {
            let geometry =
                ToastGeometry::from_placement(crate::shell_view::toast_placement(mode, 38));
            assert!(geometry.anchor_bottom, "{mode:?}");
            assert!(!geometry.anchor_top, "{mode:?}");
            assert!(geometry.anchor_right, "{mode:?}");
            assert!(!geometry.anchor_left, "{mode:?}");
            assert_eq!(geometry.margin_top, 0, "{mode:?}");
            assert_eq!(
                geometry.margin_bottom,
                crate::shell_view::toast_margin_bottom(mode, 38),
                "{mode:?}"
            );
            let expected_bottom = match mode {
                crate::shell_state::ShellMode::Normal
                | crate::shell_state::ShellMode::Drawer
                | crate::shell_state::ShellMode::WorkspaceOverview => 46,
                crate::shell_state::ShellMode::FullscreenPeek
                | crate::shell_state::ShellMode::FullscreenDrawer => 60,
                crate::shell_state::ShellMode::Fullscreen => 10,
            };
            assert_eq!(geometry.margin_bottom, expected_bottom, "{mode:?}");
            assert_eq!(geometry.margin_right, 10, "{mode:?}");
            assert_eq!(geometry.margin_left, 0, "{mode:?}");
            assert_eq!(
                geometry.transition,
                gtk::RevealerTransitionType::SlideUp,
                "{mode:?}"
            );
        }
    }

    #[gtk::test]
    fn fade_transitions_always_finalize() {
        // GTK initialisation is process-global: serialise against the other
        // GTK tests in this binary.
        let _gtk = crate::gtk_test_lock::lock();

        // Close from an invisible surface: the quick open→close path must
        // collapse at once instead of waiting for a frame that is never drawn.
        let window = gtk::Window::new();
        let fade = Fade::new(&window, OVERLAY_FADE_MS);
        window.set_opacity(OVERLAY_MIN_OPACITY);
        let immediate = Rc::new(Cell::new(false));
        let flag = immediate.clone();
        fade.to(0.0, Some(Box::new(move || flag.set(true))));
        assert!(
            immediate.get(),
            "an invisible surface must collapse at once"
        );
        assert!(!fade.is_running());

        // An interrupted fade-out must never run its completion later.
        let window = gtk::Window::new();
        window.set_opacity(1.0);
        let fade = Fade::new(&window, 30);
        let stale = Rc::new(Cell::new(false));
        let flag = stale.clone();
        fade.to(0.0, Some(Box::new(move || flag.set(true))));
        fade.to(1.0, None);
        assert!(spin_until(Duration::from_millis(700), || {
            window.opacity() > 0.999
        }));
        assert!(!stale.get(), "a superseded completion must never run");

        // The hard deadline finalizes a fade even though the window is never
        // presented and therefore paints no frame at all.
        let window = gtk::Window::new();
        window.set_opacity(1.0);
        let fade = Fade::new(&window, 30);
        let done = Rc::new(Cell::new(false));
        let flag = done.clone();
        fade.to(0.0, Some(Box::new(move || flag.set(true))));
        assert!(spin_until(Duration::from_millis(900), || done.get()));
        assert_eq!(window.opacity(), 0.0);
        assert!(!fade.is_running());
    }
}

/// Surface model for the keymapper overlay.
///
/// Keeping both flags makes show(idempotent) distinguish "still visible, only
/// edit mode changed" from "hide to the 1x1 passthrough corner", so a fast
/// F2 enter/exit/re-enter always applies the right anchors, keyboard mode and
/// input region without relying on `set_visible` races.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct KeymapperSurfaceState {
    visible: bool,
    edit: bool,
}

/// A separate surface keeps gameplay input independent of the Start sheet.
///
/// It is mapped once in a collapsed `1x1` `Top | Left` passthrough state and
/// then expands to the full overlay stack above Waydroid. Only Edit mode makes
/// it interactive (`KeyboardMode::Exclusive`, full input region); the active
/// HUD/button overlay stays non-interactive with an empty input region.
pub struct KeymapperLayer {
    window: gtk::Window,
    interactive: Rc<Cell<bool>>,
    state: Rc<Cell<KeymapperSurfaceState>>,
}

impl KeymapperLayer {
    pub fn new(app: &gtk::Application, child: &gtk::Overlay) -> Self {
        let window = gtk::Window::builder()
            .application(app)
            .decorated(false)
            .child(child)
            .build();
        window.add_css_class("delima-layer");
        window.add_css_class("delima-km-surface");
        window.set_default_size(1, 1);
        window.set_size_request(1, 1);
        configure(
            &window,
            Layer::Overlay,
            &[Edge::Top, Edge::Left],
            -1,
            KeyboardMode::None,
            "delima-keymapper",
        );
        let interactive = Rc::new(Cell::new(false));
        install_input_region_invariant(&window, &interactive);
        // Present collapsed once so the compositor always has a mapped
        // `delima-keymapper` layer that can expand immediately on F2.
        window.present();
        Self {
            window,
            interactive,
            state: Rc::new(Cell::new(KeymapperSurfaceState {
                visible: false,
                edit: false,
            })),
        }
    }

    pub fn show(&self, visible: bool, edit: bool) {
        let next = KeymapperSurfaceState {
            visible,
            edit: visible && edit,
        };
        if self.state.get() == next {
            return;
        }
        self.state.set(next);
        if next.visible {
            self.expand(next.edit);
        } else {
            self.collapse();
        }
    }

    fn expand(&self, edit: bool) {
        self.window.set_layer(Layer::Overlay);
        self.window.set_exclusive_zone(-1);
        self.window.set_resizable(true);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            self.window.set_anchor(edge, true);
            self.window.set_margin(edge, 0);
        }
        self.window.set_default_size(-1, -1);
        self.window.set_size_request(1, 1);
        self.window.set_opacity(1.0);
        if !self.window.is_visible() {
            self.window.present();
        }
        self.apply_interactive(edit);
        self.window.queue_resize();
        self.window.queue_draw();
    }

    fn collapse(&self) {
        self.window.set_keyboard_mode(KeyboardMode::None);
        self.interactive.set(false);
        self.window.set_resizable(true);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            self.window.set_margin(edge, 0);
        }
        self.window.set_size_request(1, 1);
        self.window.set_default_size(1, 1);
        self.window.set_anchor(Edge::Bottom, false);
        self.window.set_anchor(Edge::Right, false);
        self.window.set_anchor(Edge::Top, true);
        self.window.set_anchor(Edge::Left, true);
        apply_input_region(&self.window, false);
        self.window.queue_resize();
        self.window.queue_draw();
    }

    fn apply_interactive(&self, interactive: bool) {
        self.interactive.set(interactive);
        self.window.set_keyboard_mode(if interactive {
            KeyboardMode::Exclusive
        } else {
            KeyboardMode::None
        });
        apply_input_region(&self.window, interactive);
    }
}

/// Keep secondary backdrops independent of the primary shell and its input.
pub fn follow_outputs(primary: &gtk::Window, theme: tupai::ThemeManager) {
    let weak = primary.downgrade();
    let mut additional: std::collections::HashMap<String, (gtk::Window, String)> =
        Default::default();
    gtk::glib::timeout_add_seconds_local(1, move || {
        let Some(primary) = weak.upgrade() else {
            for (_, (window, _)) in additional.drain() {
                window.close();
            }
            return gtk::glib::ControlFlow::Break;
        };
        let display = gtk::prelude::WidgetExt::display(&primary);
        let Some(main) = primary
            .surface()
            .and_then(|s| display.monitor_at_surface(&s))
        else {
            return gtk::glib::ControlFlow::Continue;
        };
        let mut live = Vec::new();
        for monitor in display.monitors().iter::<gtk::gdk::Monitor>().flatten() {
            if monitor == main {
                continue;
            }
            let Some(connector) = monitor.connector() else {
                continue;
            };
            let key = connector.to_string();
            let custom =
                std::path::PathBuf::from(delima_ipc::prefs::get(&format!("output.{key}"), ""));
            let image = if custom.is_file() {
                Some(custom)
            } else {
                theme.wallpaper()
            };
            let mode = delima_ipc::prefs::get("placement", "Fill");
            let size = (
                monitor.geometry().width() * monitor.scale_factor(),
                monitor.geometry().height() * monitor.scale_factor(),
            );
            let signature = format!("{image:?}{mode}{size:?}{monitor:?}");
            live.push(key.clone());
            let (window, last) = additional.entry(key).or_insert_with(|| {
                let window = gtk::Window::builder().decorated(false).build();
                window.set_default_size(1, 1);
                configure(
                    &window,
                    Layer::Background,
                    &[Edge::Top, Edge::Bottom, Edge::Left, Edge::Right],
                    -1,
                    KeyboardMode::None,
                    "delima-output-background",
                );
                window.set_monitor(Some(&monitor));
                (window, String::new())
            });
            if *last != signature {
                let canvas = if let Some(path) = image {
                    delima_greeter::wallpaper::backdrop(&path, &mode, size, false)
                } else {
                    let c = gtk::DrawingArea::new();
                    c.add_css_class("tupai-wallpaper-base");
                    c
                };
                window.set_child(Some(&canvas));
                window.present();
                *last = signature;
            }
        }
        additional.retain(|k, (w, _)| {
            if live.contains(k) {
                true
            } else {
                w.close();
                false
            }
        });
        gtk::glib::ControlFlow::Continue
    });
}
