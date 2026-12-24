//! Waydroid controls use normalized game coordinates. Only completed gestures
//! commit to disk, so a drag never streams intermediate profiles over IPC.
use crate::{layer_mount::KeymapperLayer, shell_ipc::Bridge};
use delima_ipc::Command;
use delima_system::waydroid::{
    KeymapControl as Control, KeymapOverlayMode as Mode, KeymapProfile as Profile,
    KeymapperConfig as Config, NormPoint as Point, binding_badge, canonical_binding,
    keymapper_config_path,
};
use gtk::{Align, Orientation, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const EDIT_HINT: &str = "Keymapper Edit Mode\nRight-click anywhere to add buttons, load/save profiles, or toggle Mouse/Pen to Touch\nPress F2 or click Done when finished";
const BIND_PROMPT: &str =
    "Press any key, mouse click (Right/Middle/Side), or pen button... (Esc cancels)";

#[derive(Clone, Default)]
struct Editor {
    config: Config,
    profile: Profile,
}

impl Editor {
    fn load(config: Config) -> Self {
        let profile = config
            .active_profile_definition()
            .cloned()
            .unwrap_or_default();
        Self { config, profile }
    }

    fn save_as(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if self.config.profile(name).is_some() {
            return Err("Choose an unused profile name".into());
        }
        let mut profile = self.profile.clone();
        profile.name = name.into();
        profile.package.clear();
        profile.validate()?;
        self.profile = profile;
        self.save()
    }

    fn save(&mut self) -> Result<(), String> {
        self.config.save_profile(self.profile.clone())?;
        self.config.set_active_profile(Some(&self.profile.name))
    }

    fn select(&mut self, name: &str) -> Result<(), String> {
        self.config.set_active_profile(Some(name))?;
        self.profile = self
            .config
            .profile(name)
            .cloned()
            .ok_or("Unknown profile")?;
        Ok(())
    }

    fn delete(&mut self, name: &str) {
        self.config.delete_profile(name);
        self.profile = self
            .config
            .active_profile_definition()
            .cloned()
            .unwrap_or_default();
    }

    fn add(&mut self, kind: Kind, p: Point) -> usize {
        let mut n = 1;
        while self.profile.control(&format!("button{n}")).is_some() {
            n += 1;
        }
        let id = format!("button{n}");
        let c = match kind {
            Kind::Walk => Control::joystick(id, p, 0.11, "WASD"),
            Kind::Tap => Control::tap_hold(id, "T", p, false, None, "T"),
            Kind::Aim => Control::mouse_look(id, p, 1.0, "V"),
            Kind::Auto => Control::auto_click_if(
                id,
                p,
                (
                    (p.0 + if p.0 > 0.8 { -0.1 } else { 0.1 }).clamp(0., 0.99),
                    p.1.min(0.99),
                    0.01,
                    0.01,
                ),
                [255; 3],
                15,
                1,
                250,
                100,
                true,
                "Auto",
            ),
        };
        self.profile.controls.push(c);
        self.profile.controls.len() - 1
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Walk,
    Tap,
    Aim,
    Auto,
}

fn mode(active: bool, editing: bool, configured: Mode) -> Mode {
    if editing {
        Mode::FullButtons
    } else if active {
        configured
    } else {
        Mode::Hidden
    }
}

#[derive(Clone, Copy)]
struct Frame {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}
impl Frame {
    fn new(width: i32, height: i32, game: (i32, i32)) -> Self {
        let w = if game.0 > 0 { game.0.min(width) } else { width }.max(1);
        let h = if game.1 > 0 {
            game.1.min(height)
        } else {
            height
        }
        .max(1);
        Self {
            x: f64::from(width - w) / 2.,
            y: f64::from(height - h) / 2.,
            w: w.into(),
            h: h.into(),
        }
    }
    fn point(self, p: Point) -> Point {
        (self.x + p.0 * self.w, self.y + p.1 * self.h)
    }
    fn norm(self, p: Point) -> Point {
        (
            ((p.0 - self.x) / self.w).clamp(0., 1.),
            ((p.1 - self.y) / self.h).clamp(0., 1.),
        )
    }
    fn scale(self) -> f64 {
        self.w.min(self.h)
    }
}

fn position(c: &Control) -> Point {
    match c {
        Control::Joystick { center, .. } | Control::MouseLook { center, .. } => *center,
        Control::TapHold { target, .. } | Control::AutoClickIf { target, .. } => *target,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Part {
    Body,
    Sample,
    Radius,
}

fn hit(c: &Control, f: Frame, p: Point) -> Option<Part> {
    let (x, y) = f.point(position(c));
    let near = |(a, b): Point, r: f64| (a - p.0).hypot(b - p.1) <= r;
    if let Some(s) = c.sample_center()
        && near(f.point(s), 16.)
    {
        return Some(Part::Sample);
    }
    if let Control::Joystick { radius, .. } = c {
        let r = radius * f.scale();
        if near(handle(f, x, y, r), 16.) {
            return Some(Part::Radius);
        }
        return near((x, y), r).then_some(Part::Body);
    }
    near((x, y), 30.).then_some(Part::Body)
}

fn handle(f: Frame, x: f64, y: f64, r: f64) -> Point {
    let sign = if x > f.x + f.w / 2. { -1. } else { 1. };
    (x + sign * r, y)
}

fn moved(mut c: Control, part: Part, f: Frame, delta: Point) -> Control {
    let shift = |p: Point| {
        let (x, y) = f.point(p);
        f.norm((x + delta.0, y + delta.1))
    };
    match &mut c {
        Control::Joystick { center, radius, .. } if part == Part::Radius => {
            let (x, y) = f.point(*center);
            let (hx, _) = handle(f, x, y, *radius * f.scale());
            *radius = ((hx - x + delta.0).hypot(delta.1) / f.scale()).clamp(0.035, 0.45);
        }
        Control::AutoClickIf {
            sample_x: x,
            sample_y: y,
            sample_w: w,
            sample_h: h,
            ..
        } if part == Part::Sample => {
            let p = shift((*x, *y));
            *x = p.0.min(1. - *w);
            *y = p.1.min(1. - *h);
        }
        Control::Joystick { center, .. } | Control::MouseLook { center, .. } => {
            *center = shift(*center)
        }
        Control::TapHold { target, .. } | Control::AutoClickIf { target, .. } => {
            *target = shift(*target)
        }
    }
    c
}

fn rebind(c: &mut Control, key: &str) {
    let key = canonical_binding(key);
    match c {
        Control::TapHold { binding, label, .. } => {
            *binding = key.clone();
            *label = key;
        }
        Control::MouseLook { toggle_key, .. } => *toggle_key = key,
        _ => {}
    }
}

struct Drag {
    index: usize,
    part: Part,
    original: Control,
    preview: Option<Control>,
}
#[derive(Default)]
struct State {
    editor: Editor,
    focused: bool,
    active: bool,
    editing: bool,
    notice: bool,
    game: (i32, i32),
    selected: Option<usize>,
    listening: Option<usize>,
    suppress_menu: bool,
    edge_locked: bool,
    drag: Option<Drag>,
    pending: Option<(u64, usize)>,
    load_error: Option<String>,
}

pub struct Overlay {
    state: RefCell<State>,
    bridge: Bridge,
    layer: KeymapperLayer,
    root: gtk::Overlay,
    canvas: gtk::Fixed,
    bar: gtk::Box,
    title: gtk::Label,
    edge: gtk::Button,
    done: gtk::Button,
    hint: gtk::Label,
    panel: gtk::Box,
    menu: gtk::Popover,
    timer: Cell<u64>,
    request: Cell<u64>,
}

fn row(text: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.);
    l
}

impl Overlay {
    pub fn new(app: &gtk::Application, bridge: Bridge) -> Rc<Self> {
        let root = gtk::Overlay::new();
        root.add_css_class("delima-km-root");
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.set_can_target(false);
        let base = gtk::DrawingArea::new();
        base.set_hexpand(true);
        base.set_vexpand(true);
        base.set_draw_func(|_, cr, _, _| {
            // Emit a tiny render node so GTK swaps a real 1x1 buffer while the
            // layer is collapsed instead of eliding the commit.
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.004);
            let _ = cr.paint();
        });
        root.set_child(Some(&base));
        let canvas = gtk::Fixed::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.set_focusable(true);
        root.add_overlay(&canvas);
        let hint = gtk::Label::new(Some(EDIT_HINT));
        hint.add_css_class("delima-km-hint");
        hint.set_justify(gtk::Justification::Center);
        hint.set_halign(Align::Center);
        hint.set_valign(Align::Center);
        hint.set_wrap(true);
        hint.set_max_width_chars(78);
        hint.set_can_target(false);
        hint.set_visible(false);
        root.add_overlay(&hint);
        let bar = gtk::Box::new(Orientation::Horizontal, 12);
        bar.add_css_class("delima-km-bar");
        bar.set_halign(Align::Center);
        bar.set_valign(Align::Start);
        bar.set_margin_top(14);
        bar.set_visible(false);
        let title = row("");
        title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        title.set_max_width_chars(92);
        let done = gtk::Button::with_label("Done (F2)");
        done.add_css_class("delima-km-primary");
        done.set_visible(false);
        let edge = gtk::Button::with_label("Edge: Auto (F3)");
        edge.add_css_class("delima-km-edge");
        edge.set_tooltip_text(Some("Toggle fullscreen bottom-edge lock (F3)"));
        {
            let bridge = bridge.clone();
            edge.connect_clicked(move |_| bridge.send(Command::ToggleFullscreenEdgeLock));
        }
        bar.append(&title);
        bar.append(&edge);
        bar.append(&done);
        root.add_overlay(&bar);
        let panel = gtk::Box::new(Orientation::Vertical, 8);
        panel.set_valign(Align::Center);
        panel.set_margin_end(18);
        panel.set_margin_start(18);
        panel.add_css_class("delima-km-panel");
        panel.set_visible(false);
        root.add_overlay(&panel);
        let menu = gtk::Popover::new();
        menu.set_parent(&root);
        menu.add_css_class("delima-km-menu");
        menu.set_has_arrow(false);
        let ui = Rc::new(Self {
            state: RefCell::default(),
            bridge,
            layer: KeymapperLayer::new(app, &root),
            root: root.clone(),
            canvas,
            bar,
            title,
            edge,
            done,
            hint,
            panel,
            menu,
            timer: Cell::new(0),
            request: Cell::new(0),
        });
        let weak = Rc::downgrade(&ui);
        base.connect_resize(move |_, w, h| {
            if let Some(ui) = weak.upgrade() {
                ui.draw(w, h)
            }
        });
        ui.wire(&root);
        ui
    }

    fn frame(&self) -> Frame {
        Frame::new(
            self.canvas.width(),
            self.canvas.height(),
            self.state.borrow().game,
        )
    }

    fn notice(self: &Rc<Self>) {
        let id = self.timer.get() + 1;
        self.timer.set(id);
        self.state.borrow_mut().notice = true;
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_secs(3), move || {
            if let Some(ui) = weak.upgrade()
                && ui.timer.get() == id
            {
                ui.state.borrow_mut().notice = false;
                ui.render();
            }
        });
    }

    /// Tracks the compositor's fullscreen bottom-edge lock state for the HUD.
    pub fn edge_lock_changed(&self, locked: bool) {
        self.state.borrow_mut().edge_locked = locked;
        self.render();
    }

    pub fn event(self: &Rc<Self>, event: Command) {
        if let Command::FullscreenEdgeLockChanged { locked } = event {
            self.edge_lock_changed(locked);
            return;
        }
        if let Command::WaydroidPixelSampled {
            request_id,
            r,
            g,
            b,
        } = event
        {
            let pending = self.state.borrow().pending;
            if let Some((id, i)) = pending
                && id == request_id
            {
                self.state.borrow_mut().pending = None;
                self.modify(i, move |c| {
                    if let Control::AutoClickIf { color, .. } = c {
                        *color = [r, g, b]
                    }
                });
                self.inspect(i);
            }
            return;
        }
        let mut s = self.state.borrow_mut();
        let show_notice;
        let mut focus_canvas = false;
        match event {
            Command::WaydroidFocusChanged {
                focused,
                width,
                height,
            } => {
                show_notice = focused && !s.focused;
                s.focused = focused;
                s.game = (width, height);
                if focused && !show_notice {
                    drop(s);
                    self.render();
                    return;
                }
                if !focused {
                    s.editing = false;
                    s.notice = false;
                }
                if show_notice {
                    s.reload();
                }
            }
            Command::WaydroidKeymapperState {
                active,
                editing,
                profile,
                overlay_mode,
                mouse_to_touch,
                pen_to_touch,
            } => {
                // A state echo following a save must not steal key capture,
                // dismiss an inspector or cancel a pending pixel sample.
                let was_editing = s.editing;
                let previous = s.editor.profile.clone();
                show_notice = s.focused && !editing && (active != s.active || s.editing);
                s.active = active;
                s.editing = editing;
                s.reload();
                if !profile.is_empty() && s.editor.select(&profile).is_err() {
                    s.editor.profile = Profile::global(profile);
                }
                let cfg = &mut s.editor.config;
                cfg.overlay_mode = Mode::parse(&overlay_mode).unwrap_or_default();
                cfg.mouse_to_touch = mouse_to_touch;
                cfg.pen_to_touch = pen_to_touch;
                if editing && was_editing && previous == s.editor.profile {
                    drop(s);
                    self.render();
                    return;
                }
                focus_canvas = editing && !was_editing && s.focused;
            }
            _ => return,
        }
        s.drag = None;
        s.pending = None;
        s.selected = None;
        s.listening = None;
        drop(s);
        self.dismiss();
        if show_notice {
            self.notice()
        }
        self.render();
        if focus_canvas {
            self.canvas.grab_focus();
        }
    }

    fn render(&self) {
        let s = self.state.borrow();
        let edit = s.editing && s.focused;
        let visible = s.focused
            && (edit
                || s.notice
                || mode(s.active, edit, s.editor.config.overlay_mode) != Mode::Hidden);
        let status = if s.active { "Active" } else { "Off" };
        let edge = if s.edge_locked { "Locked" } else { "Auto" };
        let empty_controls = s.editor.profile.controls.is_empty();
        let listening = s.listening.is_some();
        let hint = if edit {
            format!(
                "Waydroid Keymapper   ·   {}   ·   Editing    |    Right-click to add or manage controls · F2 Done",
                s.editor.profile.name
            )
        } else {
            format!(
                "Waydroid Keymapper   ·   {}   ·   F1 {status}   ·   F2 Edit   ·   F3 Edge: {edge}",
                s.editor.profile.name
            )
        };
        self.title.set_label(&hint);
        self.edge.set_label(&format!("Edge: {edge} (F3)"));
        self.done.set_visible(edit);
        self.bar.set_visible(edit || s.notice);
        drop(s);
        if edit {
            self.root.add_css_class("editing");
        } else {
            self.root.remove_css_class("editing");
        }
        self.root.set_can_target(edit);
        if listening && edit {
            self.hint.set_label(BIND_PROMPT);
            self.hint.add_css_class("delima-km-listen");
            self.hint.set_visible(true);
        } else {
            self.hint.set_label(EDIT_HINT);
            self.hint.remove_css_class("delima-km-listen");
            self.hint.set_visible(edit && empty_controls);
        }
        self.layer.show(visible, edit);
        self.draw(self.canvas.width(), self.canvas.height());
    }

    fn draw(&self, w: i32, h: i32) {
        while let Some(child) = self.canvas.first_child() {
            self.canvas.remove(&child)
        }
        let s = self.state.borrow();
        let display = mode(s.active, s.editing, s.editor.config.overlay_mode);
        if !s.focused || display == Mode::Hidden {
            return;
        }
        let f = Frame::new(w, h, s.game);
        let badge = |text: &str, class: &str, x: f64, y: f64, size: i32| {
            let label = gtk::Label::new(Some(text));
            label.add_css_class(class);
            label.set_can_target(false);
            label.set_size_request(size, size);
            let width = label.measure(Orientation::Horizontal, -1).1;
            let height = label.measure(Orientation::Vertical, width).1;
            self.canvas.put(
                &label,
                x - f64::from(width) / 2.,
                y - f64::from(height) / 2.,
            );
            label
        };
        for (i, c) in s.editor.profile.controls.iter().enumerate() {
            let c = s
                .drag
                .as_ref()
                .filter(|d| d.index == i)
                .and_then(|d| d.preview.as_ref())
                .unwrap_or(c);
            let (x, y) = f.point(position(c));
            let key = match c {
                Control::Joystick { .. } => "WASD".to_string(),
                Control::TapHold { binding, .. } => binding_badge(binding),
                Control::MouseLook { toggle_key, .. } => binding_badge(toggle_key),
                Control::AutoClickIf { label, .. } => binding_badge(label),
            };
            if display == Mode::LabelsOnly {
                badge(&key, "delima-km-letter", x, y, 0);
                continue;
            }
            let body = match c {
                Control::Joystick { radius, .. } => {
                    let r = radius * f.scale();
                    let ring = badge("", "delima-km-ring", x, y, (2. * r) as i32);
                    for (k, a, b) in [
                        ("W", 0., -0.68),
                        ("A", -0.68, 0.),
                        ("S", 0., 0.68),
                        ("D", 0.68, 0.),
                    ] {
                        badge(k, "delima-km-letter", x + r * a, y + r * b, 0);
                    }
                    if s.editing {
                        let (hx, hy) = handle(f, x, y, r);
                        badge("↔", "delima-km-chip", hx, hy, 22);
                    }
                    ring
                }
                Control::TapHold { .. } => badge(&key, "delima-km-button", x, y, 48),
                Control::MouseLook { .. } => {
                    badge(&format!("⌖ {key}"), "delima-km-button", x, y, 52)
                }
                Control::AutoClickIf {
                    priority, color, ..
                } => {
                    let body = badge(&key, "delima-km-button", x, y, 52);
                    badge(
                        &format!("#{priority}"),
                        "delima-km-chip",
                        x + 22.,
                        y - 22.,
                        22,
                    );
                    if let Some(p) = c.sample_center() {
                        let (sx, sy) = f.point(p);
                        let dot = badge("", "delima-km-dot", sx, sy, 18);
                        swatch(&dot, *color, "●");
                    }
                    body
                }
            };
            if s.editing && s.selected == Some(i) {
                body.add_css_class("delima-km-selected")
            }
        }
    }

    fn commit(&self, change: impl FnOnce(&mut Editor) -> Result<(), String>) -> bool {
        let mut s = self.state.borrow_mut();
        let mut next = s.editor.clone();
        let result = (|| {
            if let Some(err) = &s.load_error {
                return Err(err.clone());
            }
            change(&mut next)?;
            // First edit action on an empty config seeds the active
            // `"default"` profile so the file always reloads with a named
            // profile in the compositor.
            if next.config.profiles.is_empty() && s.editor.config.profiles.is_empty() {
                let mut profile = next.profile.clone();
                if profile.name.trim().is_empty() {
                    profile.name = "default".into();
                }
                next.profile = profile.clone();
                next.config.save_profile(profile)?;
                next.config.set_active_profile(Some(&next.profile.name))?;
            }
            let path = keymapper_config_path().ok_or("Missing configuration directory")?;
            next.config.save_to_path(&path)
        })();
        if let Err(error) = result {
            self.title.set_label(&format!("Could not save • {error}"));
            return false;
        }
        let cfg = &next.config;
        self.bridge.send(Command::WaydroidKeymapperState {
            active: s.active,
            editing: s.editing,
            profile: cfg
                .active_profile_definition()
                .map(|p| p.name.clone())
                .unwrap_or_default(),
            overlay_mode: cfg.overlay_mode.to_string(),
            mouse_to_touch: cfg.mouse_to_touch,
            pen_to_touch: cfg.pen_to_touch,
        });
        s.editor = next;
        drop(s);
        self.render();
        true
    }

    fn modify(&self, i: usize, change: impl FnOnce(&mut Control)) {
        self.commit(|e| {
            change(e.profile.controls.get_mut(i).ok_or("Control removed")?);
            e.save()
        });
    }

    fn dismiss(&self) {
        self.menu.popdown();
        self.panel.set_visible(false);
        let mut s = self.state.borrow_mut();
        s.selected = None;
        s.listening = None;
        s.suppress_menu = false;
        s.drag = None;
        s.pending = None;
    }

    fn finish_bind(self: &Rc<Self>, i: usize, binding: &str) {
        self.state.borrow_mut().listening = None;
        self.modify(i, |c| rebind(c, binding));
        self.inspect(i);
        self.done.grab_focus();
    }

    fn finish_pointer_bind(self: &Rc<Self>, i: usize, binding: &str) {
        {
            let mut state = self.state.borrow_mut();
            state.listening = None;
            state.suppress_menu = true;
        }
        // Clear after the current input dispatch so the same right-click cannot
        // fall through to the context menu, while the next click behaves as usual.
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(ui) = weak.upgrade() {
                ui.state.borrow_mut().suppress_menu = false;
            }
        });
        self.modify(i, |c| rebind(c, binding));
        self.inspect(i);
        self.done.grab_focus();
    }

    fn toggle_listen(self: &Rc<Self>, i: usize) {
        {
            let mut s = self.state.borrow_mut();
            s.listening = if s.listening == Some(i) {
                None
            } else {
                Some(i)
            };
            s.selected = Some(i);
        }
        self.canvas.grab_focus();
        self.inspect(i);
        self.render();
    }

    /// Whether a text entry (the Save Profile name field) currently owns
    /// typing focus; only key rebinding is bypassed then.
    fn text_entry_focused(&self) -> bool {
        self.root
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|widget| widget.is::<gtk::Entry>() || widget.is::<gtk::Text>())
    }

    fn wire(self: &Rc<Self>, root: &gtk::Overlay) {
        let bridge = self.bridge.clone();
        self.done
            .connect_clicked(move |_| bridge.send(Command::ToggleKeymapperEdit));
        let weak = Rc::downgrade(self);
        let right = gtk::GestureClick::new();
        right.set_button(3);
        right.connect_pressed(move |_, _, x, y| {
            let Some(ui) = weak.upgrade() else { return };
            let listening = ui.state.borrow().listening;
            if let Some(i) = listening {
                ui.finish_pointer_bind(i, "MouseRight");
                return;
            }
            {
                let mut state = ui.state.borrow_mut();
                if state.suppress_menu {
                    state.suppress_menu = false;
                    return;
                }
                if !state.editing {
                    return;
                }
            }
            ui.dismiss();
            ui.menu
                .set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            ui.page(Page::Main, ui.frame().norm((x, y)));
            ui.menu.popup();
        });
        right.set_propagation_phase(gtk::PropagationPhase::Capture);
        root.add_controller(right);
        let drag = gtk::GestureDrag::new();
        drag.set_button(1);
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin(move |_, x, y| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.state.borrow().listening.is_some() {
                return;
            }
            ui.dismiss();
            ui.canvas.grab_focus();
            let f = ui.frame();
            let mut s = ui.state.borrow_mut();
            s.drag = s
                .editor
                .profile
                .controls
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, c)| {
                    Some(Drag {
                        index,
                        part: hit(c, f, (x, y))?,
                        original: c.clone(),
                        preview: None,
                    })
                });
            s.selected = s.drag.as_ref().map(|d| d.index);
            drop(s);
            ui.draw(ui.canvas.width(), ui.canvas.height());
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |_, dx, dy| {
            let Some(ui) = weak.upgrade() else { return };
            let f = ui.frame();
            let mut s = ui.state.borrow_mut();
            let Some(d) = &mut s.drag else { return };
            let next = moved(d.original.clone(), d.part, f, (dx, dy));
            d.preview = Some(next);
            drop(s);
            ui.draw(ui.canvas.width(), ui.canvas.height());
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |_, dx, dy| {
            let Some(ui) = weak.upgrade() else { return };
            let drag = ui.state.borrow_mut().drag.take();
            if let Some(d) = drag {
                let i = d.index;

                if dx.hypot(dy) > 2. {
                    let next = moved(d.original, d.part, ui.frame(), (dx, dy));
                    ui.modify(i, |c| *c = next);
                }
                ui.inspect(i);
            }
        });
        self.canvas.add_controller(drag);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            use gtk::gdk::Key;
            let Some(ui) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let (selected, listening) = {
                let state = ui.state.borrow();
                (
                    state.selected.filter(|&i| {
                        matches!(
                            state.editor.profile.controls.get(i),
                            Some(Control::TapHold { .. } | Control::MouseLook { .. })
                        )
                    }),
                    state.listening,
                )
            };
            let typing = ui.text_entry_focused();
            if let Some(i) = listening {
                if key == Key::Escape {
                    ui.state.borrow_mut().listening = None;
                    ui.inspect(i);
                    ui.render();
                    return glib::Propagation::Stop;
                }
                if let Some(name) = key.name() {
                    ui.finish_bind(i, &name);
                }
                return glib::Propagation::Stop;
            }
            match key {
                Key::F1 => ui.bridge.send(Command::ToggleKeymapperActive),
                Key::F2 => ui.bridge.send(Command::ToggleKeymapperEdit),
                Key::F3 => ui.bridge.send(Command::ToggleFullscreenEdgeLock),
                Key::Escape => {
                    let dismissible = ui.menu.is_visible()
                        || ui.panel.is_visible()
                        || ui.state.borrow().selected.is_some();
                    if dismissible {
                        ui.dismiss();
                        ui.render();
                    } else if ui.state.borrow().editing {
                        ui.bridge.send(Command::ToggleKeymapperEdit);
                    }
                }
                _ if selected.is_some() && !typing && ui.canvas.has_focus() => {
                    if let (Some(i), Some(name)) = (selected, key.name()) {
                        ui.finish_bind(i, &name);
                    }
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        root.add_controller(keys);
        let pointer = gtk::EventControllerLegacy::new();
        pointer.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        pointer.connect_event(move |_, event| {
            if event.event_type() != gtk::gdk::EventType::ButtonPress {
                return glib::Propagation::Proceed;
            }
            let Some(ui) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let listening = ui.state.borrow().listening;
            let Some(i) = listening else {
                return glib::Propagation::Proceed;
            };
            let Some(button) = event
                .downcast_ref::<gtk::gdk::ButtonEvent>()
                .map(gtk::gdk::ButtonEvent::button)
            else {
                return glib::Propagation::Proceed;
            };
            let tool = event.device_tool().map(|tool| tool.tool_type());
            let source = event.device().map(|device| device.source());
            let Some(binding) = pointer_pen_binding(button, tool, source) else {
                return glib::Propagation::Proceed;
            };
            ui.finish_pointer_bind(i, binding);
            glib::Propagation::Stop
        });
        root.add_controller(pointer);
    }

    fn action(self: &Rc<Self>, parent: &gtk::Box, text: &str, run: impl Fn(&Rc<Self>) + 'static) {
        let b = gtk::Button::with_label(text);
        b.add_css_class("delima-km-action");
        let weak = Rc::downgrade(self);
        b.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                run(&ui)
            }
        });
        parent.append(&b);
    }

    fn page(self: &Rc<Self>, page: Page, p: Point) {
        let list = gtk::Box::new(Orientation::Vertical, 4);
        let s = self.state.borrow();
        let cfg = &s.editor.config;
        let link = |text: &str, to| self.action(&list, text, move |ui| ui.page(to, p));
        if !matches!(page, Page::Main) {
            link("‹   Main menu", Page::Main)
        }
        match page {
            Page::Main => {
                link("Add Button    ›", Page::Add);
                link("Profiles    ›", Page::Profiles);
                for (text, toggle, on) in [
                    (
                        "Convert Mouse to Touch",
                        ConfigToggle::MouseToTouch,
                        cfg.mouse_to_touch,
                    ),
                    (
                        "Convert Pen to Touch",
                        ConfigToggle::PenToTouch,
                        cfg.pen_to_touch,
                    ),
                    (
                        "Right-Click / Pen Btn -> Back",
                        ConfigToggle::RightClickBack,
                        cfg.right_click_back,
                    ),
                    (
                        "Mouse Wheel -> Touch Swipe",
                        ConfigToggle::WheelToSwipe,
                        cfg.wheel_to_swipe,
                    ),
                ] {
                    self.action(&list, &marked(text, on), move |ui| {
                        ui.dismiss();
                        ui.commit(|e| {
                            toggle_config(&mut e.config, toggle);
                            Ok(())
                        });
                    });
                }
                link("Overlay Visibility    ›", Page::Visibility);
                self.action(&list, "Exit Edit Mode (F2)", |ui| {
                    ui.dismiss();
                    ui.bridge.send(Command::ToggleKeymapperEdit)
                });
            }
            Page::Add => {
                for (name, kind) in [
                    ("Joystick (MOBA Walk / WASD)", Kind::Walk),
                    ("Tap / Hold Key Button", Kind::Tap),
                    ("Aim / Mouse Look", Kind::Aim),
                    ("Auto-Click If (Screen Match)", Kind::Auto),
                ] {
                    self.action(&list, name, move |ui| {
                        ui.dismiss();
                        let mut i = 0;
                        if ui.commit(|e| {
                            i = e.add(kind, p);
                            e.save()
                        }) {
                            ui.inspect(i)
                        }
                    });
                }
            }
            Page::Profiles => {
                link("Load Profile…", Page::Load);
                link("Save Profile As…", Page::Name);
                self.action(&list, "Save Current Profile", |ui| {
                    ui.dismiss();
                    ui.commit(Editor::save);
                });
                link("Delete Profile…", Page::Delete);
            }
            Page::Name => {
                let entry = gtk::Entry::builder()
                    .placeholder_text("New global profile name")
                    .build();
                list.append(&entry);
                let input = entry.clone();
                self.action(&list, "Save Profile", move |ui| {
                    if ui.commit(|e| e.save_as(&input.text())) {
                        ui.dismiss()
                    }
                });
                self.menu.set_child(Some(&list));
                entry.grab_focus();
                return;
            }
            Page::Delete | Page::Load => {
                if cfg.profiles.is_empty() {
                    list.append(&row("No saved profiles"))
                }
                for name in cfg.profiles.keys() {
                    let profile = name.clone();
                    self.action(&list, name, move |ui| {
                        if matches!(page, Page::Delete) {
                            let confirm = gtk::Box::new(Orientation::Vertical, 6);
                            let name = profile.clone();
                            ui.action(
                                &confirm,
                                &format!("Delete “{profile}” permanently"),
                                move |ui| {
                                    ui.dismiss();
                                    ui.commit(|e| {
                                        e.delete(&name);
                                        Ok(())
                                    });
                                },
                            );
                            ui.action(&confirm, "Cancel", |ui| ui.dismiss());
                            ui.menu.set_child(Some(&confirm));
                        } else {
                            ui.dismiss();
                            ui.commit(|e| e.select(&profile));
                        }
                    });
                }
            }
            Page::Visibility => {
                for (name, m) in [
                    ("Show Semi-Transparent Buttons", Mode::FullButtons),
                    ("Show Key Letters Only (No Shapes)", Mode::LabelsOnly),
                    ("Hide Completely When Active", Mode::Hidden),
                ] {
                    self.action(&list, &marked(name, m == cfg.overlay_mode), move |ui| {
                        ui.dismiss();
                        ui.commit(|e| {
                            e.config.overlay_mode = m;
                            Ok(())
                        });
                    });
                }
            }
        }
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(420)
            .child(&list)
            .build();
        self.menu.set_child(Some(&scroll));
    }

    fn spin(
        self: &Rc<Self>,
        i: usize,
        text: &str,
        value: i32,
        min: i32,
        max: i32,
        set: impl Fn(&mut Control, i32) + 'static,
    ) {
        let line = gtk::Box::new(Orientation::Horizontal, 10);
        let l = row(text);
        l.set_hexpand(true);
        line.append(&l);
        let spin = gtk::SpinButton::with_range(min.into(), max.into(), 1.);
        spin.set_value(value.into());
        let weak = Rc::downgrade(self);
        spin.connect_value_changed(move |spin| {
            if let Some(ui) = weak.upgrade() {
                ui.modify(i, |c| set(c, spin.value_as_int()));
            }
        });
        line.append(&spin);
        self.panel.append(&line);
    }

    fn bind_button(self: &Rc<Self>, panel: &gtk::Box, i: usize, listening: bool) {
        let text = marked("Bind Key / Mouse / Pen...", listening);
        self.action(panel, &text, move |ui| ui.toggle_listen(i));
    }

    fn inspect(self: &Rc<Self>, i: usize) {
        let mut s = self.state.borrow_mut();
        let Some(c) = s.editor.profile.controls.get(i).cloned() else {
            return;
        };
        if s.listening.is_some_and(|target| target != i) {
            s.listening = None;
        }
        let listening = s.listening == Some(i);
        s.selected = Some(i);
        drop(s);
        self.canvas.grab_focus();
        self.draw(self.canvas.width(), self.canvas.height());
        let panel = &self.panel;
        while let Some(child) = panel.first_child() {
            panel.remove(&child)
        }
        panel.set_halign(if position(&c).0 > 0.5 {
            Align::Start
        } else {
            Align::End
        });
        match c {
            Control::TapHold {
                binding,
                hold,
                repeat_ms,
                ..
            } => {
                panel.append(&row(&format!(
                    "Tap / Hold   ·   {}",
                    binding_badge(&binding)
                )));
                panel.append(&row("Press a key to rebind"));
                self.bind_button(panel, i, listening);
                for (name, on, tap) in [
                    ("Hold while pressed", hold, true),
                    ("Rapid tap", repeat_ms.is_some(), false),
                ] {
                    self.action(panel, &marked(name, on), move |ui| {
                        ui.modify(i, |c| {
                            if let Control::TapHold {
                                hold, repeat_ms, ..
                            } = c
                            {
                                if tap {
                                    *hold = !on
                                } else {
                                    *repeat_ms = (!on).then_some(100)
                                }
                            }
                        });
                        ui.inspect(i);
                    });
                }
                if let Some(ms) = repeat_ms {
                    self.spin(i, "Repeat (ms)", ms as i32, 1, 60000, |c, v| {
                        if let Control::TapHold { repeat_ms, .. } = c {
                            *repeat_ms = Some(v as u32)
                        }
                    });
                }
            }
            Control::Joystick { .. } => panel.append(&row("WASD   ·   Drag ↔ to resize")),
            Control::MouseLook { toggle_key, .. } => {
                panel.append(&row(&format!(
                    "Aim   ·   {}\nPress a key to rebind",
                    binding_badge(&toggle_key)
                )));
                self.bind_button(panel, i, listening);
            }
            Control::AutoClickIf {
                priority,
                tolerance,
                cooldown_ms,
                color,
                ..
            } => {
                panel.append(&row("Screen Match   ·   Drag ● to sample"));
                let preview = row("");
                swatch(
                    &preview,
                    color,
                    &format!("████   #{:02X}{:02X}{:02X}", color[0], color[1], color[2]),
                );
                panel.append(&preview);
                self.action(panel, "Pick Color at Sample", move |ui| {
                    let mut s = ui.state.borrow_mut();
                    if let Some((x, y)) = s.editor.profile.controls[i].sample_center() {
                        let request_id = ui.request.get() + 1;
                        ui.request.set(request_id);
                        s.pending = Some((request_id, i));
                        ui.bridge
                            .send(Command::SampleWaydroidPixel { x, y, request_id });
                    }
                });
                self.spin(i, "Priority", priority, -99999, 99999, |c, v| {
                    if let Control::AutoClickIf { priority, .. } = c {
                        *priority = v
                    }
                });
                self.spin(i, "Tolerance", tolerance.into(), 0, 255, |c, v| {
                    if let Control::AutoClickIf { tolerance, .. } = c {
                        *tolerance = v as u8
                    }
                });
                self.spin(
                    i,
                    "Cooldown (ms)",
                    cooldown_ms as i32,
                    0,
                    3600000,
                    |c, v| {
                        if let Control::AutoClickIf { cooldown_ms, .. } = c {
                            *cooldown_ms = v as u32
                        }
                    },
                );
            }
        }
        self.action(panel, "Remove control", move |ui| {
            ui.dismiss();
            ui.commit(|e| {
                e.profile.controls.remove(i);
                e.save()
            });
        });
        panel.set_visible(true);
    }
}

impl State {
    fn reload(&mut self) {
        let result = keymapper_config_path()
            .ok_or_else(|| "Missing configuration directory".to_string())
            .and_then(|p| Config::load_from_path(&p));
        match result {
            Ok(cfg) => {
                self.editor = Editor::load(cfg);
                self.load_error = None;
            }
            Err(error) => self.load_error = Some(error),
        }
    }
}

#[derive(Clone, Copy)]
enum Page {
    Main,
    Add,
    Profiles,
    Name,
    Load,
    Delete,
    Visibility,
}

#[derive(Clone, Copy)]
enum ConfigToggle {
    MouseToTouch,
    PenToTouch,
    RightClickBack,
    WheelToSwipe,
}

fn toggle_config(config: &mut Config, toggle: ConfigToggle) {
    match toggle {
        ConfigToggle::MouseToTouch => config.mouse_to_touch = !config.mouse_to_touch,
        ConfigToggle::PenToTouch => config.pen_to_touch = !config.pen_to_touch,
        ConfigToggle::RightClickBack => config.right_click_back = !config.right_click_back,
        ConfigToggle::WheelToSwipe => config.wheel_to_swipe = !config.wheel_to_swipe,
    }
}

fn pointer_pen_binding(
    button: u32,
    tool: Option<gtk::gdk::DeviceToolType>,
    source: Option<gtk::gdk::InputSource>,
) -> Option<&'static str> {
    use gtk::gdk::DeviceToolType;
    if tool == Some(DeviceToolType::Eraser) {
        return Some("PenEraser");
    }
    let pen = matches!(source, Some(gtk::gdk::InputSource::Pen))
        || matches!(
            tool,
            Some(
                DeviceToolType::Pen
                    | DeviceToolType::Pencil
                    | DeviceToolType::Brush
                    | DeviceToolType::Airbrush
            )
        );
    match button {
        gtk::gdk::BUTTON_MIDDLE if pen => Some("PenBtn1"),
        gtk::gdk::BUTTON_SECONDARY if pen => Some("PenBtn2"),
        gtk::gdk::BUTTON_MIDDLE => Some("MouseMiddle"),
        gtk::gdk::BUTTON_SECONDARY => Some("MouseRight"),
        8 => Some("MouseSide"),
        9 => Some("MouseExtra"),
        _ => None,
    }
}

fn marked(text: &str, on: bool) -> String {
    format!("{}   {text}", if on { "✓" } else { "○" })
}

fn swatch(label: &gtk::Label, [r, g, b]: [u8; 3], text: &str) {
    label.set_markup(&format!(
        "<span foreground=\"#{r:02X}{g:02X}{b:02X}\">{text}</span>"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_respects_visibility_and_edit_always_shows_controls() {
        for m in [Mode::FullButtons, Mode::LabelsOnly, Mode::Hidden] {
            assert_eq!(mode(true, false, m), m);
            assert_eq!(mode(false, false, m), Mode::Hidden);
            for active in [false, true] {
                assert_eq!(mode(active, true, m), Mode::FullButtons);
            }
        }
    }

    #[test]
    fn keymapper_css_is_independent_of_glass_and_letters_have_no_shape() {
        let css = include_str!("shell.css")
            .split_once("/* Waydroid keymapper.")
            .unwrap()
            .1;
        let css = css.split_once("\n/* ").map_or(css, |(block, _)| block);
        for token in ["@cr_glass", "tupai-glass"] {
            assert!(!css.contains(token));
        }
        for token in [
            "@cr_accent;",
            "@cr_accent_hover",
            "@cr_accent_soft",
            "@cr_on_accent",
            "rgba(17, 19, 23,",
        ] {
            assert!(css.contains(token));
        }
        let letters = css
            .split_once(".delima-km-letter {")
            .unwrap()
            .1
            .split('}')
            .next()
            .unwrap();
        for rule in [
            "border: none",
            "background: transparent",
            "box-shadow: none",
            "text-shadow:",
        ] {
            assert!(letters.contains(rule));
        }
    }

    #[gtk::test]
    fn gtk_accepts_keymapper_styles() {
        let _guard = crate::gtk_test_lock::lock();
        let css = include_str!("shell.css");
        let rules = &css[css.find("/* Waydroid keymapper.").unwrap()..];
        let provider = gtk::CssProvider::new();
        let errors = Rc::new(RefCell::new(Vec::new()));
        let sink = errors.clone();
        provider.connect_parsing_error(move |_, _, e| sink.borrow_mut().push(e.to_string()));
        provider.load_from_string(rules);
        assert!(errors.borrow().is_empty(), "{:?}", errors.borrow());
    }

    #[test]
    fn global_copy_rebind_load_and_delete_roundtrip() {
        let mut e = Editor::default();
        let i = e.add(Kind::Tap, (0.4, 0.3));
        e.save().unwrap();
        e.save_as("Arena").unwrap();
        assert!(e.save_as(" Arena ").is_err());
        assert!(e.save_as(" ").is_err());
        rebind(&mut e.profile.controls[i], "Y");
        e.save().unwrap();
        let mut e = Editor::load(Config::parse(&e.config.serialize()).unwrap());
        assert_eq!(e.profile.name, "Arena");
        assert!(matches!(&e.profile.controls[i],Control::TapHold{binding,..} if binding=="Y"));
        e.select("default").unwrap();
        assert!(matches!(&e.profile.controls[i],Control::TapHold{binding,..} if binding=="T"));
        e.delete("default");
        assert_eq!(e.profile.name, "Arena");
        assert!(e.select("default").is_err());
        e.delete("Arena");
        assert!(e.profile.controls.is_empty());
        assert!(e.config.profiles.is_empty());
    }

    #[test]
    fn drags_use_window_coordinates_and_keep_sample_in_bounds() {
        let f = Frame::new(1200, 800, (1000, 500));
        assert_eq!(f.point((0., 0.)), (100., 150.));
        let mut e = Editor::default();
        let i = e.add(Kind::Auto, (0.5, 0.5));
        let c = e.profile.controls[i].clone();
        let sample = c.sample_center().unwrap();
        assert_eq!(hit(&c, f, f.point(sample)), Some(Part::Sample));
        let shifted = moved(c, Part::Sample, f, (1100., -600.));
        shifted.validate().unwrap();
        assert_eq!(position(&shifted), (0.5, 0.5));
        let p = shifted.sample_center();
        let body = moved(shifted, Part::Body, f, (250., -125.));
        assert_eq!(position(&body), (0.75, 0.25));
        assert_eq!(body.sample_center(), p);
    }

    #[test]
    fn pointer_pen_buttons_map_to_canonical_bindings() {
        use gtk::gdk::{DeviceToolType, InputSource};
        assert_eq!(
            pointer_pen_binding(3, Some(DeviceToolType::Mouse), Some(InputSource::Mouse)),
            Some("MouseRight")
        );
        assert_eq!(
            pointer_pen_binding(2, Some(DeviceToolType::Mouse), Some(InputSource::Mouse)),
            Some("MouseMiddle")
        );
        assert_eq!(
            pointer_pen_binding(8, Some(DeviceToolType::Mouse), Some(InputSource::Mouse)),
            Some("MouseSide")
        );
        assert_eq!(
            pointer_pen_binding(9, Some(DeviceToolType::Mouse), Some(InputSource::Mouse)),
            Some("MouseExtra")
        );
        assert_eq!(
            pointer_pen_binding(2, Some(DeviceToolType::Pen), Some(InputSource::Pen)),
            Some("PenBtn1")
        );
        assert_eq!(
            pointer_pen_binding(3, Some(DeviceToolType::Pen), Some(InputSource::Pen)),
            Some("PenBtn2")
        );
        assert_eq!(
            pointer_pen_binding(1, Some(DeviceToolType::Eraser), Some(InputSource::Pen)),
            Some("PenEraser")
        );
        assert_eq!(pointer_pen_binding(1, None, None), None);
    }

    #[test]
    fn config_toggles_flip_persisted_options() {
        let mut config = Config::default();
        let before = (
            config.mouse_to_touch,
            config.pen_to_touch,
            config.right_click_back,
            config.wheel_to_swipe,
        );
        for toggle in [
            ConfigToggle::MouseToTouch,
            ConfigToggle::PenToTouch,
            ConfigToggle::RightClickBack,
            ConfigToggle::WheelToSwipe,
        ] {
            toggle_config(&mut config, toggle);
        }
        assert_eq!(
            (
                config.mouse_to_touch,
                config.pen_to_touch,
                config.right_click_back,
                config.wheel_to_swipe,
            ),
            (!before.0, !before.1, !before.2, !before.3)
        );
    }

    #[test]
    fn ring_handle_resizes_without_moving_and_aim_rebinds() {
        let f = Frame::new(1000, 500, (0, 0));
        let mut e = Editor::default();
        let j = e.add(Kind::Walk, (0.2, 0.5));
        let a = e.add(Kind::Aim, (0.7, 0.4));
        let stick = e.profile.controls[j].clone();
        assert_eq!(hit(&stick, f, (255., 250.)), Some(Part::Radius));
        let resized = moved(stick, Part::Radius, f, (45., 0.));
        assert_eq!(position(&resized), (0.2, 0.5));
        assert!(matches!(resized,Control::Joystick{radius,..} if (radius-0.2).abs()<1e-6));
        rebind(&mut e.profile.controls[a], "F10");
        assert!(
            matches!(&e.profile.controls[a],Control::MouseLook{toggle_key,..} if toggle_key=="F10")
        );
        e.save().unwrap();
    }
}
