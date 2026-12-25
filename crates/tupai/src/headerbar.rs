//! Custom header bar: title/subtitle, start/end slots and top-right controls.

use std::cell::Cell;
use std::rc::Rc;

use gtk::gio::prelude::ListModelExt;
use gtk::glib::clone::Downgrade;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CenterBox, EventControllerLegacy, EventControllerMotion,
    Gesture, Label, Orientation, PickFlags, PolicyType, PropagationPhase, ScrolledWindow, Widget,
    Window, WindowHandle, gdk,
};

use crate::icons::{Glyph, GlyphIcon};

/// CSS class for translucent chrome surfaces.
pub const GLASS_CLASS: &str = "tupai-glass";

/// Adwaita-like header bar wrapped in a [`WindowHandle`] for native dragging
/// (move, double-click maximize, right-click window menu).
///
/// The window controls resolve the toplevel lazily, so the bar can be created
/// before it is attached to a window.
#[derive(Clone)]
pub struct TupaiHeaderBar {
    root: WindowHandle,
    start: GtkBox,
    start_scroller: ScrolledWindow,
    end_slot: GtkBox,
    controls: GtkBox,
    title: Label,
    subtitle: Label,
    title_box: GtkBox,
    maximize: Button,
    maximize_icon: GlyphIcon,
    glass: std::cell::Cell<bool>,
}

/// Keeps `GtkWindowHandle` from turning a click or slight pointer jitter on
/// an interactive header widget into `xdg_toplevel::move`.
///
/// The handle's internal drag/click gestures are bubble-phase and only lose to
/// a child `GtkButton` gesture on release, so a tiny movement before release
/// lets the drag gesture claim first. While the pointer is over a button or
/// other interactive header target, switch the handle's own gestures to
/// `PropagationPhase::None`; restore their original phases elsewhere.
struct HeaderGestureGuard {
    root: gtk::glib::WeakRef<WindowHandle>,
    gestures: Vec<(Gesture, PropagationPhase)>,
    last: Cell<Option<(f64, f64)>>,
}

impl HeaderGestureGuard {
    fn new(root: &WindowHandle) -> Self {
        let controllers = root.observe_controllers();
        let mut gestures = Vec::new();
        for index in 0..controllers.n_items() {
            if let Some(controller) = controllers.item(index)
                && let Ok(gesture) = controller.downcast::<Gesture>()
            {
                let phase = gesture.propagation_phase();
                gestures.push((gesture, phase));
            }
        }
        Self {
            root: Downgrade::downgrade(root),
            gestures,
            last: Cell::new(None),
        }
    }

    fn set_phases(&self, interactive: bool) {
        for (gesture, original) in &self.gestures {
            let wanted = if interactive {
                PropagationPhase::None
            } else {
                *original
            };
            if gesture.propagation_phase() != wanted {
                gesture.set_propagation_phase(wanted);
            }
        }
    }

    fn update(&self, x: f64, y: f64) {
        self.last.set(Some((x, y)));
        let interactive = self
            .root
            .upgrade()
            .is_some_and(|root| header_target_claims_press(&root, x, y));
        self.set_phases(interactive);
    }

    fn refresh(&self) {
        if let Some((x, y)) = self.last.get() {
            self.update(x, y);
        }
    }

    fn reset(&self) {
        self.last.set(None);
        self.set_phases(false);
    }
}

fn header_target_claims_press(root: &WindowHandle, x: f64, y: f64) -> bool {
    let root_widget: Widget = root.clone().upcast();
    let Some(mut widget) = root.pick(x, y, PickFlags::DEFAULT) else {
        return false;
    };
    loop {
        if widget == root_widget {
            return false;
        }
        if widget.is::<Button>()
            || widget.is::<gtk::ToggleButton>()
            || widget.is::<gtk::MenuButton>()
            || widget.is::<gtk::CheckButton>()
            || widget.is::<gtk::LinkButton>()
            || widget.is::<gtk::Entry>()
            || widget.is::<gtk::Text>()
            || widget.is::<gtk::DropDown>()
            || widget.is::<gtk::Switch>()
            || widget.is::<gtk::SpinButton>()
            || widget.is::<gtk::Scale>()
        {
            return true;
        }
        let Some(parent) = widget.parent() else {
            return false;
        };
        widget = parent;
    }
}

impl TupaiHeaderBar {
    /// Builds a header bar with the given title and optional subtitle.
    pub fn new(title: &str, subtitle: Option<&str>) -> Self {
        let root = WindowHandle::new();
        root.add_css_class("tupai-headerbar");
        root.add_css_class(GLASS_CLASS);
        let gesture_guard = Rc::new(HeaderGestureGuard::new(&root));

        let start = GtkBox::new(Orientation::Horizontal, 6);
        start.set_halign(Align::Fill);
        start.set_valign(Align::Center);
        // The scroller reports a zero natural width, so its viewport would
        // allocate the slot nothing at all. Expanding here hands the viewport's
        // width down to the slot, and only a child that expands (the terminal's
        // own tab scroller) grows into it; everything else keeps its natural
        // width and stays left-aligned.
        start.set_hexpand(true);

        // The start slot can hold a file toolbar or a terminal tab strip whose
        // natural width has no relation to the window's. A scroller with no
        // minimum and no propagated natural width reports a zero minimum, so a
        // wide start can never force the toplevel wider than its allocation.
        // `hexpand` then lets it take whatever the centre leaves over, and an
        // overflow scrolls inside the bar instead of pushing the window
        // controls off the right edge.
        let start_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::External)
            .vscrollbar_policy(PolicyType::Never)
            .propagate_natural_width(false)
            .propagate_natural_height(true)
            .min_content_width(0)
            .hexpand(true)
            .halign(Align::Fill)
            .valign(Align::Center)
            // No kinetic pan gesture: a drag over the empty part of the slot
            // must fall through to the `WindowHandle` so the window still
            // moves, double-click maximises and right-click opens the menu.
            .kinetic_scrolling(false)
            .child(&start)
            .build();
        start_scroller.add_css_class("tupai-headerbar-start");

        let end_slot = GtkBox::new(Orientation::Horizontal, 6);
        end_slot.set_valign(Align::Center);
        end_slot.set_hexpand(false);

        // One segmented group: three flush segments sharing a single 1px
        // outline, so the cluster reads as one compact control.
        let controls = GtkBox::new(Orientation::Horizontal, 0);
        controls.add_css_class("tupai-window-controls");
        controls.set_valign(Align::Center);
        // The three window controls are the one thing in the bar that may
        // never be squeezed: they keep their natural width at any window size.
        controls.set_hexpand(false);

        let (minimize, _minimize_icon) = glyph_button(Glyph::Minimize, "Minimize");
        let (maximize, maximize_icon) = glyph_button(Glyph::Maximize, "Maximize");
        let (close, _close_icon) = glyph_button(Glyph::Close, "Close");
        close.add_css_class("tupai-close");
        // Explicit divider class: positional selectors and single-side borders
        // proved unreliable across segments in GTK's CSS engine, so the
        // divider is painted as a 1px background gradient instead.
        maximize.add_css_class("tupai-control-divider");
        close.add_css_class("tupai-control-divider");

        controls.append(&minimize);
        controls.append(&maximize);
        controls.append(&close);

        let end = GtkBox::new(Orientation::Horizontal, 10);
        end.set_halign(Align::End);
        end.set_valign(Align::Center);
        end.set_hexpand(false);
        end.append(&end_slot);
        end.append(&controls);

        let title_label = Label::new(Some(title));
        title_label.add_css_class("tupai-title");
        title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let subtitle_label = Label::new(subtitle);
        subtitle_label.add_css_class("tupai-subtitle");
        subtitle_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        subtitle_label.set_visible(subtitle.is_some());

        let title_box = GtkBox::new(Orientation::Vertical, 0);
        title_box.set_halign(Align::Center);
        title_box.set_valign(Align::Center);
        title_box.append(&title_label);
        title_box.append(&subtitle_label);

        let bar = CenterBox::new();
        // `start` keeps its natural width only as far as the centre allows:
        // `GtkCenterBox` gives the centre the space left over the end cluster,
        // so a wide title ellipsizes while the controls stay pinned.
        bar.set_start_widget(Some(&start_scroller));
        bar.set_center_widget(Some(&title_box));
        bar.set_end_widget(Some(&end));
        root.set_child(Some(&bar));

        // Capture-phase motion/press tracking disables the handle's own drag
        // and titlebar-click gestures over interactive header widgets before
        // those gestures see the event. They never claim the sequence, so the
        // button underneath still receives press and release normally.
        let motion = EventControllerMotion::new();
        motion.set_propagation_phase(PropagationPhase::Capture);
        {
            let guard = gesture_guard.clone();
            motion.connect_motion(move |_, x, y| guard.update(x, y));
        }
        {
            let guard = gesture_guard.clone();
            motion.connect_leave(move |_| guard.reset());
        }
        root.add_controller(motion);
        let press = EventControllerLegacy::new();
        press.set_propagation_phase(PropagationPhase::Capture);
        {
            let guard = gesture_guard.clone();
            press.connect_event(move |_, event| {
                if event.event_type() == gdk::EventType::ButtonPress {
                    guard.refresh();
                }
                gtk::glib::Propagation::Proceed
            });
        }
        root.add_controller(press);

        let this = Self {
            root,
            start,
            start_scroller,
            end_slot,
            controls,
            title: title_label,
            subtitle: subtitle_label,
            title_box: title_box.clone(),
            maximize,
            maximize_icon,
            glass: std::cell::Cell::new(true),
        };
        this.wire_controls(&minimize, &close);
        this
    }

    fn wire_controls(&self, minimize: &Button, close: &Button) {
        {
            let root = self.root.clone();
            minimize.connect_clicked(move |_| {
                if let Some(window) = window_of(&root) {
                    window.minimize();
                }
            });
        }
        {
            let root = self.root.clone();
            let maximize = self.maximize.clone();
            let button = maximize.clone();
            let icon = self.maximize_icon.clone();
            maximize.connect_clicked(move |_| {
                if let Some(window) = window_of(&root) {
                    let target = !window.is_maximized();
                    if target {
                        window.maximize();
                    } else {
                        window.unmaximize();
                    }
                    paint_maximize(&icon, &button, target);
                }
            });
        }
        {
            let root = self.root.clone();
            close.connect_clicked(move |_| {
                if let Some(window) = window_of(&root) {
                    window.close();
                }
            });
        }

        // Keep the maximize/restore glyph in sync with WM-driven changes.
        let icon = self.maximize_icon.clone();
        let maximize = self.maximize.clone();
        let bound = Rc::new(Cell::new(false));
        self.root.connect_map(move |handle| {
            if bound.replace(true) {
                return;
            }
            if let Some(window) = window_of(handle) {
                let notify_icon = icon.clone();
                let notify_button = maximize.clone();
                window.connect_notify_local(Some("maximized"), move |window, _| {
                    paint_maximize(&notify_icon, &notify_button, window.is_maximized());
                });
                paint_maximize(&icon, &maximize, window.is_maximized());
            }
        });
    }

    /// The header widget to embed in a window or overlay.
    pub fn widget(&self) -> &WindowHandle {
        &self.root
    }

    /// Replaces the window title text.
    pub fn set_title(&self, title: &str) {
        self.title.set_label(title);
    }

    /// Replaces the subtitle; `None` hides it without changing the layout.
    pub fn set_subtitle(&self, subtitle: Option<&str>) {
        self.subtitle.set_label(subtitle.unwrap_or(""));
        self.subtitle.set_visible(subtitle.is_some());
    }

    /// Shows or hides the centre title/subtitle block.
    ///
    /// An application that already prints its name in a full-height sidebar can
    /// drop the duplicate here and reclaim the width for real toolbar widgets.
    /// The window's own title is unaffected, so the compositor and taskbar keep
    /// naming the window.
    pub fn set_title_visible(&self, visible: bool) {
        self.title_box.set_visible(visible);
    }

    /// Whether the centre title block is showing.
    #[must_use]
    pub fn title_visible(&self) -> bool {
        self.title_box.get_visible()
    }

    /// Appends a widget to the start (left) slot.
    ///
    /// The slot is scrollable and never propagates its content's width, so a
    /// wide toolbar cannot widen the toplevel or displace the window controls.
    pub fn pack_start(&self, widget: &impl IsA<gtk::Widget>) {
        self.start.append(widget);
    }

    /// The scroller wrapping the start slot, for callers that need to scroll it.
    #[must_use]
    pub fn start_scroller(&self) -> &ScrolledWindow {
        &self.start_scroller
    }

    /// Appends a widget to the end slot, left of the window controls.
    pub fn pack_end(&self, widget: &impl IsA<gtk::Widget>) {
        self.end_slot.append(widget);
    }

    /// Toggles the [`GLASS_CLASS`] chrome treatment.
    pub fn set_glass(&self, enabled: bool) {
        self.glass.set(enabled);
        set_class(&self.root, GLASS_CLASS, enabled);
    }

    /// Whether the glass chrome treatment is on.
    #[must_use]
    pub fn glass(&self) -> bool {
        self.glass.get()
    }

    /// Shows or hides the minimize/maximize/close cluster.
    pub fn set_window_controls_visible(&self, visible: bool) {
        self.controls.set_visible(visible);
    }
}

/// Builds a window-control segment holding one vector glyph.
fn glyph_button(glyph: Glyph, tooltip: &str) -> (Button, GlyphIcon) {
    let icon = GlyphIcon::new(glyph);
    let button = Button::new();
    button.set_child(Some(icon.widget()));
    button.set_tooltip_text(Some(tooltip));
    // The glyph is a drawing, not text: name the control for AT explicitly.
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    (button, icon)
}

fn window_of(handle: &WindowHandle) -> Option<Window> {
    handle
        .root()
        .and_then(|root| root.downcast::<Window>().ok())
}

fn paint_maximize(icon: &GlyphIcon, button: &Button, maximized: bool) {
    let (glyph, tooltip) = if maximized {
        (Glyph::Restore, "Restore")
    } else {
        (Glyph::Maximize, "Maximize")
    };
    icon.set_glyph(glyph);
    button.set_tooltip_text(Some(tooltip));
    // The glyph is a drawing: keep the AT name in sync with the visible state.
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
}

pub(crate) fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, enabled: bool) {
    if enabled {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A start slot wide enough to dwarf any window it is packed into.
    fn wide_start() -> GtkBox {
        let wide = GtkBox::new(Orientation::Horizontal, 0);
        wide.set_size_request(4000, -1);
        wide
    }

    #[gtk::test]
    fn wide_start_does_not_raise_the_minimum_width() {
        let bar = TupaiHeaderBar::new("Title", None);
        let floor = bar.widget().measure(Orientation::Horizontal, -1).0;
        bar.pack_start(&wide_start());
        let widened = bar.widget().measure(Orientation::Horizontal, -1).0;
        assert_eq!(
            widened, floor,
            "a 4000px start slot must not change the header's minimum width"
        );
        assert!(
            widened <= 320,
            "header floor {widened}px is too wide to fit a narrow window"
        );
    }

    #[gtk::test]
    fn wide_start_keeps_the_window_controls_at_the_right_edge() {
        let bar = TupaiHeaderBar::new("Title", None);
        let root = bar.widget();
        let natural = bar.controls.measure(Orientation::Horizontal, -1).1;
        bar.pack_start(&wide_start());

        for width in [600, 900] {
            root.allocate(width, 44, -1, None);
            let bounds = bar
                .controls
                .compute_bounds(root)
                .expect("controls are allocated");
            assert!(bounds.x() >= 0.0, "controls start off the left edge");
            // The cluster keeps its full natural width at any window size.
            assert_eq!(
                bounds.width().round() as i32,
                natural,
                "controls were squeezed at {width}px"
            );
            // And it stays inside the bar, near the right edge, instead of
            // being pushed out by the wide start slot.
            let right = f64::from(bounds.x()) + f64::from(bounds.width());
            assert!(
                right <= f64::from(width),
                "controls end at {right}px, past the {width}px bar"
            );
            assert!(
                right >= f64::from(width) - 32.0,
                "controls end at {right}px, far from the {width}px right edge"
            );
        }
    }

    #[gtk::test]
    fn the_start_slot_is_a_non_expanding_scroller() {
        let bar = TupaiHeaderBar::new("Title", None);
        let scroller = bar.start_scroller();
        assert!(!scroller.propagates_natural_width());
        assert_eq!(scroller.min_content_width(), 0);
        assert_eq!(scroller.vscrollbar_policy(), PolicyType::Never);
        assert_eq!(scroller.hscrollbar_policy(), PolicyType::External);
        assert!(scroller.hexpands());
    }

    #[gtk::test]
    fn maximize_toggle_updates_accessible_name() {
        let bar = TupaiHeaderBar::new("Title", None);
        assert_eq!(bar.maximize.tooltip_text().as_deref(), Some("Maximize"));
        paint_maximize(&bar.maximize_icon, &bar.maximize, true);
        assert_eq!(bar.maximize.tooltip_text().as_deref(), Some("Restore"));
        let accessible = bar.maximize.upcast_ref::<gtk::Accessible>();
        assert!(gtk::test_accessible_has_property(
            accessible,
            gtk::AccessibleProperty::Label
        ));
        paint_maximize(&bar.maximize_icon, &bar.maximize, false);
        assert_eq!(bar.maximize.tooltip_text().as_deref(), Some("Maximize"));
    }

}
