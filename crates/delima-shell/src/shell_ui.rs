//! Small shared UI helpers for the shell surfaces.

use std::cell::Cell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{
    Align, Button, EventControllerScroll, EventControllerScrollFlags, Image, Label,
};

/// Builds a flat icon button with an accessible name.
pub(crate) fn icon_button(icon: &str, tooltip: &str) -> Button {
    let button = Button::new();
    button.set_child(Some(&Image::from_icon_name(icon)));
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

/// Builds a label with a start alignment and optional CSS class.
pub(crate) fn label(text: &str, class: Option<&str>) -> Label {
    let label = Label::new(Some(text));
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    if let Some(class) = class {
        label.add_css_class(class);
    }
    label
}

/// Wraps content in a `.tupai-glass` shell chrome container.
pub(crate) fn glass_box(orientation: gtk::Orientation, spacing: i32, class: &str) -> gtk::Box {
    let container = gtk::Box::new(orientation, spacing);
    container.add_css_class(class);
    container.add_css_class("tupai-glass");
    container
}

/// Creates a popover whose single card surface lives on `> contents`.
///
/// The arrow is disabled so the card never has to match a separate arrow
/// layer; the CSS surface class is what shell.css styles.
pub(crate) fn surface_popover(class: &str) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.add_css_class("tupai-glass");
    popover.add_css_class(class);
    popover.set_has_arrow(false);
    popover
}

/// Installs the shared Tupai context-menu behaviour: non-focusable rows,
/// body-owned keyboard navigation, pointer-idle start, and focus restoration.
pub(crate) fn install_menu_keyboard(popover: &gtk::Popover, body: &impl IsA<gtk::Widget>) {
    tupai::context_menu::install(popover, body);
}

/// Attaches a vertical scroll controller to a single widget, converting wheel
/// ticks (`step > 0` for scroll-up) and smooth touchpad deltas into discrete
/// steps.
pub(crate) fn attach_step_scroll(
    widget: &impl IsA<gtk::Widget>,
    on_step: impl Fn(isize) + 'static,
) {
    let scroll = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
    let smooth_acc = Rc::new(Cell::new(0.0_f64));
    let on_step = Rc::new(on_step);
    scroll.connect_scroll(move |controller, _dx, dy| {
        if dy == 0.0 {
            return gtk::glib::Propagation::Proceed;
        }
        let is_wheel = controller.unit() == gtk::gdk::ScrollUnit::Wheel;
        if is_wheel {
            smooth_acc.set(0.0);
            if let Some(step) = wheel_step(dy) {
                on_step(step);
            }
            return gtk::glib::Propagation::Stop;
        }
        let acc = smooth_acc.get() + dy;
        const THRESHOLD: f64 = 12.0;
        if acc.abs() >= THRESHOLD {
            if let Some(step) = wheel_step(acc) {
                smooth_acc.set(0.0);
                on_step(step);
            }
        } else {
            smooth_acc.set(acc);
        }
        gtk::glib::Propagation::Stop
    });
    widget.add_controller(scroll);
}

/// Converts a vertical scroll delta into a discrete step (`+1` for scroll-up).
pub(crate) fn wheel_step(dy: f64) -> Option<isize> {
    if dy < 0.0 {
        Some(1)
    } else if dy > 0.0 {
        Some(-1)
    } else {
        None
    }
}
