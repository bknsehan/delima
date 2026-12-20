//! Cairo image viewport: zoom, panning, checkerboard backdrop and rendering.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use delima_viewer::{
    apply_scroll_zoom, centered_rect, clamp_pan, clamp_scale, fit_scale, step_zoom_in,
    step_zoom_out,
};
use gtk::cairo;
use gtk::gdk;
use gtk::prelude::*;
use gtk::{
    DrawingArea, EventControllerScroll, EventControllerScrollFlags, GestureClick, GestureDrag, glib,
};

type ChangedHandler = Rc<dyn Fn()>;

struct Notify {
    changed: RefCell<Option<ChangedHandler>>,
    pending: Cell<bool>,
}

impl Notify {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            changed: RefCell::new(None),
            pending: Cell::new(false),
        })
    }

    fn set(&self, handler: impl Fn() + 'static) {
        *self.changed.borrow_mut() = Some(Rc::new(handler));
    }

    fn schedule(self: &Rc<Self>) {
        if self.pending.replace(true) {
            return;
        }
        let notify = Rc::clone(self);
        glib::idle_add_local_once(move || {
            notify.pending.set(false);
            let handler = notify.changed.borrow().clone();
            if let Some(handler) = handler {
                handler();
            }
        });
    }
}

struct CanvasState {
    surface: Option<cairo::ImageSurface>,
    has_alpha: bool,
    dark: bool,
    fit: bool,
    scale: f64,
    pan: (f64, f64),
    drag_origin: (f64, f64),
    viewport: (f64, f64),
    last_reported_scale: Option<f64>,
}

impl CanvasState {
    fn image_size(&self) -> Option<(f64, f64)> {
        self.surface
            .as_ref()
            .map(|surface| (f64::from(surface.width()), f64::from(surface.height())))
    }

    fn fit_scale_for(&self, image: (f64, f64)) -> f64 {
        fit_scale(self.viewport.0, self.viewport.1, image.0, image.1)
    }

    fn current_scale(&self) -> f64 {
        match self.image_size() {
            Some(image) if self.fit => self.fit_scale_for(image),
            _ => self.scale,
        }
    }

    fn recompute_fit(&mut self) -> bool {
        let Some(image) = self.image_size() else {
            return false;
        };
        let scale = self.fit_scale_for(image);
        let changed = (self.scale - scale).abs() > 1.0e-9;
        self.scale = scale;
        changed
    }

    fn clamp_pan_now(&mut self) -> bool {
        let target = match self.image_size() {
            Some(image) => {
                let scale = self.current_scale();
                clamp_pan(self.pan, (image.0 * scale, image.1 * scale), self.viewport)
            }
            None => (0.0, 0.0),
        };
        let changed = target != self.pan;
        self.pan = target;
        changed
    }
}

/// The image viewport widget and its logical zoom/pan state.
pub struct Canvas {
    area: DrawingArea,
    state: Rc<RefCell<CanvasState>>,
    notify: Rc<Notify>,
    double_click: Rc<RefCell<Option<ChangedHandler>>>,
}

impl Canvas {
    /// Builds an empty viewport that paints the Tupai dark or light canvas.
    pub fn new(dark: bool) -> Self {
        let state = Rc::new(RefCell::new(CanvasState {
            surface: None,
            has_alpha: false,
            dark,
            fit: true,
            scale: 1.0,
            pan: (0.0, 0.0),
            drag_origin: (0.0, 0.0),
            viewport: (0.0, 0.0),
            last_reported_scale: None,
        }));
        let notify = Notify::new();
        let double_click: Rc<RefCell<Option<ChangedHandler>>> = Rc::new(RefCell::new(None));

        let area = DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_focusable(true);
        area.add_css_class("viewer-canvas");

        {
            let state = Rc::clone(&state);
            let notify = Rc::clone(&notify);
            area.set_draw_func(move |_area, cr, width, height| {
                let report = {
                    let mut state = state.borrow_mut();
                    let viewport = (f64::from(width), f64::from(height));
                    if state.viewport != viewport {
                        state.viewport = viewport;
                    }
                    if state.fit {
                        let _ = state.recompute_fit();
                    }
                    let _ = state.clamp_pan_now();
                    let scale = state.current_scale();
                    let pan = state.pan;
                    draw_canvas(cr, viewport, &state, scale, pan);
                    let changed = state
                        .last_reported_scale
                        .is_none_or(|last| (last - scale).abs() > 1.0e-9);
                    if changed {
                        state.last_reported_scale = Some(scale);
                    }
                    changed
                };
                if report {
                    notify.schedule();
                }
            });
        }

        {
            let drag = GestureDrag::new();
            drag.set_button(gdk::BUTTON_PRIMARY);
            let drag_state = Rc::clone(&state);
            drag.connect_drag_begin(move |_, _x, _y| {
                let mut state = drag_state.borrow_mut();
                state.drag_origin = state.pan;
            });
            let state = Rc::clone(&state);
            let weak_area = area.downgrade();
            drag.connect_drag_update(move |_, offset_x, offset_y| {
                let changed = {
                    let mut state = state.borrow_mut();
                    let Some(image) = state.image_size() else {
                        return;
                    };
                    let scale = state.current_scale();
                    let target = clamp_pan(
                        (
                            state.drag_origin.0 + offset_x,
                            state.drag_origin.1 + offset_y,
                        ),
                        (image.0 * scale, image.1 * scale),
                        state.viewport,
                    );
                    let changed = target != state.pan;
                    state.pan = target;
                    changed
                };
                if changed && let Some(area) = weak_area.upgrade() {
                    area.queue_draw();
                }
            });
            area.add_controller(drag);
        }

        {
            let double_click = Rc::clone(&double_click);
            let click = GestureClick::new();
            click.set_button(gdk::BUTTON_PRIMARY);
            click.connect_pressed(move |_, n_press, _, _| {
                if n_press == 2 {
                    let handler = double_click.borrow().clone();
                    if let Some(handler) = handler {
                        handler();
                    }
                }
            });
            area.add_controller(click);
        }

        {
            let state = Rc::clone(&state);
            let notify = Rc::clone(&notify);
            let weak_area = area.downgrade();
            let scroll = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
            scroll.connect_scroll(move |controller, _dx, dy| {
                if !controller
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK)
                {
                    return glib::Propagation::Proceed;
                }
                let changed = {
                    let mut state = state.borrow_mut();
                    if state.surface.is_none() {
                        return glib::Propagation::Proceed;
                    }
                    let base = state.current_scale();
                    let target = apply_scroll_zoom(base, dy);
                    let changed = state.fit || (target - state.scale).abs() > 1.0e-9;
                    state.scale = target;
                    state.fit = false;
                    let _ = state.clamp_pan_now();
                    changed
                };
                if changed {
                    if let Some(area) = weak_area.upgrade() {
                        area.queue_draw();
                    }
                    notify.schedule();
                }
                glib::Propagation::Stop
            });
            area.add_controller(scroll);
        }

        Self {
            area,
            state,
            notify,
            double_click,
        }
    }

    /// The widget to place in the window.
    pub fn widget(&self) -> &DrawingArea {
        &self.area
    }

    /// Registers a callback invoked when zoom or fit changes.
    pub fn connect_changed(&self, handler: impl Fn() + 'static) {
        self.notify.set(handler);
    }

    /// Registers a callback invoked when the canvas is double-clicked.
    pub fn connect_double_click(&self, handler: impl Fn() + 'static) {
        *self.double_click.borrow_mut() = Some(Rc::new(handler));
    }

    /// Switches the canvas backdrop between Tupai dark and light.
    pub fn set_dark(&self, dark: bool) {
        let changed = {
            let mut state = self.state.borrow_mut();
            let changed = state.dark != dark;
            state.dark = dark;
            changed
        };
        if changed {
            self.area.queue_draw();
        }
    }

    /// Installs a new image, resetting the viewport to fit the window.
    pub fn set_surface(&self, surface: cairo::ImageSurface, has_alpha: bool) {
        {
            let mut state = self.state.borrow_mut();
            state.surface = Some(surface);
            state.has_alpha = has_alpha;
            state.fit = true;
            state.pan = (0.0, 0.0);
            state.last_reported_scale = None;
            let _ = state.recompute_fit();
        }
        self.area.queue_draw();
        self.notify.schedule();
    }

    /// Replaces the image surface while preserving the current zoom/pan mode.
    pub fn replace_surface(&self, surface: cairo::ImageSurface, has_alpha: bool) {
        {
            let mut state = self.state.borrow_mut();
            state.surface = Some(surface);
            state.has_alpha = has_alpha;
            state.last_reported_scale = None;
            if state.fit {
                let _ = state.recompute_fit();
            }
            let _ = state.clamp_pan_now();
        }
        self.area.queue_draw();
        self.notify.schedule();
    }

    /// Clears the image and resets the zoom state.
    pub fn clear(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.surface = None;
            state.has_alpha = false;
            state.fit = true;
            state.scale = 1.0;
            state.pan = (0.0, 0.0);
            state.last_reported_scale = None;
        }
        self.area.queue_draw();
        self.notify.schedule();
    }

    /// The current effective zoom factor (including fit mode).
    pub fn scale(&self) -> f64 {
        let state = self.state.borrow();
        if state.surface.is_none() {
            1.0
        } else {
            state.current_scale()
        }
    }

    #[cfg(test)]
    pub(crate) fn pan_offset(&self) -> (f64, f64) {
        self.state.borrow().pan
    }

    #[cfg(test)]
    pub(crate) fn viewport_size(&self) -> (f64, f64) {
        self.state.borrow().viewport
    }

    fn adjust_zoom(&self, step: fn(f64) -> f64) {
        let changed = {
            let mut state = self.state.borrow_mut();
            if state.surface.is_none() {
                return;
            }
            let base = state.current_scale();
            let target = step(base);
            state.fit = false;
            state.scale = target;
            let _ = state.clamp_pan_now();
            true
        };
        if changed {
            self.area.queue_draw();
            self.notify.schedule();
        }
    }

    /// Zooms one step in.
    pub fn zoom_in(&self) {
        self.adjust_zoom(step_zoom_in);
    }

    /// Zooms one step out.
    pub fn zoom_out(&self) {
        self.adjust_zoom(step_zoom_out);
    }

    /// Fits the image to the viewport.
    pub fn set_fit(&self) {
        let changed = {
            let mut state = self.state.borrow_mut();
            if state.surface.is_none() {
                return;
            }
            state.fit = true;
            state.pan = (0.0, 0.0);
            let _ = state.recompute_fit();
            true
        };
        if changed {
            self.area.queue_draw();
            self.notify.schedule();
        }
    }

    /// Shows the image at 1:1 pixel scale.
    pub fn set_actual(&self) {
        let changed = {
            let mut state = self.state.borrow_mut();
            if state.surface.is_none() {
                return;
            }
            state.fit = false;
            state.scale = 1.0;
            state.pan = (0.0, 0.0);
            true
        };
        if changed {
            self.area.queue_draw();
            self.notify.schedule();
        }
    }

    /// Sets a manual zoom factor from the slider or keyboard.
    pub fn set_zoom(&self, scale: f64) {
        let changed = {
            let mut state = self.state.borrow_mut();
            if state.surface.is_none() {
                return;
            }
            state.fit = false;
            state.scale = clamp_scale(scale);
            let _ = state.clamp_pan_now();
            true
        };
        if changed {
            self.area.queue_draw();
            self.notify.schedule();
        }
    }

    /// Toggles between Fit to Window and 1:1 Actual Size.
    pub fn toggle_fit_actual(&self) {
        let fit = self.state.borrow().fit;
        if fit {
            self.set_actual();
        } else {
            self.set_fit();
        }
    }
}

fn draw_canvas(
    cr: &cairo::Context,
    viewport: (f64, f64),
    state: &CanvasState,
    scale: f64,
    pan: (f64, f64),
) {
    let (background, checker_light, checker_dark) = if state.dark {
        (
            (0.070, 0.075, 0.090),
            (0.118, 0.126, 0.149),
            (0.161, 0.173, 0.204),
        )
    } else {
        (
            (0.933, 0.941, 0.953),
            (0.843, 0.859, 0.882),
            (0.929, 0.937, 0.949),
        )
    };
    cr.set_source_rgb(background.0, background.1, background.2);
    cr.paint().ok();

    let Some(surface) = &state.surface else {
        return;
    };
    let image_w = f64::from(surface.width());
    let image_h = f64::from(surface.height());
    let rect = centered_rect(viewport, (image_w * scale, image_h * scale), pan);
    if state.has_alpha {
        draw_checkerboard(cr, rect, viewport, checker_light, checker_dark);
    }

    let _ = cr.save();
    cr.translate(rect.0, rect.1);
    cr.scale(scale, scale);
    let pattern = cairo::SurfacePattern::create(surface);
    pattern.set_filter(cairo::Filter::Best);
    pattern.set_extend(cairo::Extend::Pad);
    cr.set_source(&pattern).ok();
    cr.rectangle(0.0, 0.0, image_w, image_h);
    cr.fill().ok();
    let _ = cr.restore();
}

fn draw_checkerboard(
    cr: &cairo::Context,
    rect: (f64, f64, f64, f64),
    viewport: (f64, f64),
    light: (f64, f64, f64),
    dark: (f64, f64, f64),
) {
    let (x, y, width, height) = rect;
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let left = x.max(0.0);
    let top = y.max(0.0);
    let right = (x + width).min(viewport.0);
    let bottom = (y + height).min(viewport.1);
    if right <= left || bottom <= top {
        return;
    }
    let _ = cr.save();
    cr.rectangle(x, y, width, height);
    cr.clip();
    cr.set_source_rgb(light.0, light.1, light.2);
    cr.rectangle(left, top, right - left, bottom - top);
    cr.fill().ok();

    const TILE: f64 = 12.0;
    let first_col = ((left - x) / TILE).floor() as i64;
    let last_col = ((right - x) / TILE).ceil() as i64;
    let first_row = ((top - y) / TILE).floor() as i64;
    let last_row = ((bottom - y) / TILE).ceil() as i64;
    cr.set_source_rgb(dark.0, dark.1, dark.2);
    for row in first_row..=last_row {
        for col in first_col..=last_col {
            if (row + col).rem_euclid(2) == 0 {
                continue;
            }
            let tile_x = x + col as f64 * TILE;
            let tile_y = y + row as f64 * TILE;
            cr.rectangle(tile_x, tile_y, TILE, TILE);
        }
    }
    cr.fill().ok();
    let _ = cr.restore();
}
