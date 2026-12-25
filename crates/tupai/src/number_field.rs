//! Compact numeric field that doubles as a drag-adjustable slider.
//!
//! Typing a number and pressing Enter (or leaving the field) commits it.
//! Pressing and dragging on the field adjusts the value like a slider: the
//! whole range spans [`NumberFieldSpec::drag_span`] horizontal pixels. The
//! scroll wheel steps the value, and Up/Down nudge it. Every control path
//! clamps to the range and snaps to the step.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::gdk;
use gtk::glib::Propagation;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Entry, EventControllerFocus, EventControllerKey, EventControllerLegacy,
    EventControllerScroll, EventControllerScrollFlags, Label, Orientation, PropagationPhase,
};

/// Range, step, formatting and suffix of a [`TupaiNumberField`].
#[derive(Clone, Copy, Debug)]
pub struct NumberFieldSpec {
    /// Lowest accepted value.
    pub min: f64,
    /// Highest accepted value.
    pub max: f64,
    /// Snap increment; `0.0` disables snapping.
    pub step: f64,
    /// Digits shown after the decimal point.
    pub decimals: usize,
    /// Unit shown after the number (may be empty).
    pub suffix: &'static str,
    /// Drag distance in pixels that spans the whole `min..=max` range.
    pub drag_span: f64,
}

impl NumberFieldSpec {
    /// Builds a spec with the default 260 px drag span.
    pub const fn new(
        min: f64,
        max: f64,
        step: f64,
        decimals: usize,
        suffix: &'static str,
    ) -> Self {
        Self {
            min,
            max,
            step,
            decimals,
            suffix,
            drag_span: 260.0,
        }
    }

    /// Highest precision [`Self::clamp`] and [`Self::format`] round to.
    ///
    /// Beyond ~15 digits an `f64` has no meaningful decimal places, and very
    /// large counts overflow `10f64.powi` into `inf`/`NaN`.
    pub const MAX_DECIMALS: usize = 12;

    /// Clamps, snaps to `step` and rounds to `decimals`.
    #[must_use]
    pub fn clamp(&self, value: f64) -> f64 {
        if !value.is_finite() {
            return self.min;
        }
        let min = if self.min.is_finite() { self.min } else { 0.0 };
        let max = if self.max.is_finite() { self.max } else { min };
        let (low, high) = if min <= max { (min, max) } else { (max, min) };
        let step = if self.step.is_finite() && self.step > 0.0 {
            self.step
        } else {
            0.0
        };
        let snapped = if step > 0.0 {
            low + ((value - low) / step).round() * step
        } else {
            value
        };
        let clamped = snapped.clamp(low, high);
        let decimals = self.decimals.min(Self::MAX_DECIMALS);
        let factor = 10f64.powi(decimals as i32);
        (clamped * factor).round() / factor
    }

    /// Formats a value for display in the entry (no suffix).
    #[must_use]
    pub fn format(&self, value: f64) -> String {
        format!("{:.*}", self.decimals.min(Self::MAX_DECIMALS), value)
    }
}

struct Inner {
    spec: NumberFieldSpec,
    value: Cell<f64>,
    syncing: Cell<bool>,
    watchers: RefCell<Vec<Rc<dyn Fn(f64)>>>,
}

/// An entry that accepts typed numbers and can be dragged like a slider.
#[derive(Clone)]
pub struct TupaiNumberField {
    root: GtkBox,
    entry: Entry,
    inner: Rc<Inner>,
}

impl TupaiNumberField {
    /// Builds a field seeded with `initial` (clamped to `spec`).
    pub fn new(spec: NumberFieldSpec, initial: f64) -> Self {
        let value = spec.clamp(initial);
        let entry = Entry::new();
        entry.add_css_class("tupai-number-entry");
        let widest = spec.format(spec.max).len().max(spec.format(spec.min).len());
        // At least 4 characters so minus signs and values like "100" never clip.
        let chars = widest.max(4) as i32;
        entry.set_width_chars(chars);
        entry.set_max_width_chars(chars);
        EntryExt::set_alignment(&entry, 1.0);
        entry.set_text(&spec.format(value));
        entry.set_valign(Align::Center);
        entry.set_tooltip_text(Some(
            "Type a number, or press and drag to adjust; scroll or use Up/Down to step.",
        ));
        entry.update_property(&[gtk::accessible::Property::Label("Numeric value")]);

        let suffix = Label::new(Some(spec.suffix));
        suffix.add_css_class("tupai-number-suffix");
        suffix.set_valign(Align::Center);
        suffix.set_visible(!spec.suffix.is_empty());

        let root = GtkBox::new(Orientation::Horizontal, 3);
        root.add_css_class("tupai-number-field");
        root.set_valign(Align::Center);
        root.append(&entry);
        root.append(&suffix);

        let inner = Rc::new(Inner {
            spec,
            value: Cell::new(value),
            syncing: Cell::new(false),
            watchers: RefCell::new(Vec::new()),
        });

        let this = Self {
            root,
            entry,
            inner,
        };
        this.wire();
        this
    }

    fn wire(&self) {
        // Typed value commits on Enter.
        {
            let field = self.clone();
            self.entry.connect_activate(move |_| {
                field.commit_from_text();
            });
        }
        // Leaving the field commits a valid typed value.
        {
            let field = self.clone();
            let focus = EventControllerFocus::new();
            focus.connect_leave(move |_| {
                if !field.inner.syncing.get() {
                    field.commit_from_text();
                }
            });
            self.entry.add_controller(focus);
        }
        // Press-and-drag adjusts the value like a slider. A capture-phase
        // legacy controller owns the pointer for the entry: the entry's own
        // text-selection gesture never sees the press, so a drag cannot turn
        // into a selection. A click without movement focuses the entry and
        // selects its text so typing replaces the number.
        {
            let field = self.clone();
            let pressed = Rc::new(Cell::new(false));
            let dragging = Rc::new(Cell::new(false));
            let start_x = Rc::new(Cell::new(0.0));
            let base = Rc::new(Cell::new(self.inner.value.get()));
            let legacy = EventControllerLegacy::new();
            legacy.set_propagation_phase(PropagationPhase::Capture);
            legacy.connect_event(move |_, event| match event.event_type() {
                gdk::EventType::ButtonPress => {
                    if event
                        .downcast_ref::<gdk::ButtonEvent>()
                        .is_some_and(|button| button.button() == gdk::BUTTON_PRIMARY)
                    {
                        if let Some((x, _)) = event.position() {
                            pressed.set(true);
                            dragging.set(false);
                            start_x.set(x);
                            base.set(field.parse_text().unwrap_or(field.inner.value.get()));
                            return gtk::glib::Propagation::Stop;
                        }
                    }
                    gtk::glib::Propagation::Proceed
                }
                gdk::EventType::MotionNotify if pressed.get() => {
                    let Some((x, _)) = event.position() else {
                        return gtk::glib::Propagation::Stop;
                    };
                    let dx = x - start_x.get();
                    if !dragging.get() && dx.abs() < 4.0 {
                        return gtk::glib::Propagation::Stop;
                    }
                    dragging.set(true);
                    let spec = field.inner.spec;
                    let span = spec.drag_span.max(1.0);
                    let delta = dx / span * (spec.max - spec.min);
                    field.commit(base.get() + delta, true);
                    gtk::glib::Propagation::Stop
                }
                gdk::EventType::ButtonRelease if pressed.get() => {
                    let was_dragging = dragging.replace(false);
                    pressed.set(false);
                    if was_dragging {
                        field.commit(field.inner.value.get(), false);
                    } else {
                        field.entry.grab_focus();
                        let len = field.entry.text().len() as i32;
                        field.entry.select_region(0, len);
                    }
                    gtk::glib::Propagation::Stop
                }
                _ => gtk::glib::Propagation::Proceed,
            });
            self.entry.add_controller(legacy);
        }
        // Scroll wheel steps by one increment, but only while the field is
        // focused; otherwise the wheel keeps scrolling the surrounding panel.
        {
            let field = self.clone();
            let scroll = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
            scroll.connect_scroll(move |_, _dx, dy| {
                if !field.entry.has_focus() || !dy.is_finite() || dy == 0.0 {
                    return Propagation::Proceed;
                }
                let spec = field.inner.spec;
                let current = field.parse_text().unwrap_or(field.inner.value.get());
                let direction = if dy < 0.0 { 1.0 } else { -1.0 };
                field.commit(current + direction * spec.step, true);
                Propagation::Stop
            });
            self.entry.add_controller(scroll);
        }
        // Up/Down nudge the value while the entry keeps focus.
        {
            let field = self.clone();
            let key = EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            key.connect_key_pressed(move |_, keyval, _, _| match keyval {
                gdk::Key::Up | gdk::Key::KP_Up => {
                    let spec = field.inner.spec;
                    let current = field.parse_text().unwrap_or(field.inner.value.get());
                    field.commit(current + spec.step, true);
                    Propagation::Stop
                }
                gdk::Key::Down | gdk::Key::KP_Down => {
                    let spec = field.inner.spec;
                    let current = field.parse_text().unwrap_or(field.inner.value.get());
                    field.commit(current - spec.step, true);
                    Propagation::Stop
                }
                _ => Propagation::Proceed,
            });
            self.entry.add_controller(key);
        }
    }

    fn parse_text(&self) -> Option<f64> {
        self.entry.text().trim().parse::<f64>().ok()
    }

    fn commit_from_text(&self) {
        match self.parse_text() {
            Some(raw) => self.commit(raw, true),
            None => self.write_text(self.inner.value.get()),
        }
    }

    fn commit(&self, raw: f64, emit: bool) {
        let next = self.inner.spec.clamp(raw);
        let changed = (next - self.inner.value.get()).abs() > 1.0e-9;
        self.inner.value.set(next);
        self.write_text(next);
        if changed && emit {
            let watchers = self.inner.watchers.borrow().clone();
            for watcher in watchers {
                watcher(next);
            }
        }
    }

    fn write_text(&self, value: f64) {
        self.inner.syncing.set(true);
        let text = self.inner.spec.format(value);
        if self.entry.text() != text {
            self.entry.set_text(&text);
        }
        self.inner.syncing.set(false);
    }

    /// The `[entry][suffix]` widget, for packing into a row.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// The text entry, for focus or accessibility wiring.
    pub fn entry(&self) -> &Entry {
        &self.entry
    }

    /// The current committed value.
    #[must_use]
    pub fn value(&self) -> f64 {
        self.inner.value.get()
    }

    /// Moves the field to `value` (clamped) without notifying watchers.
    pub fn set_value(&self, value: f64) {
        let next = self.inner.spec.clamp(value);
        self.inner.value.set(next);
        self.write_text(next);
    }

    /// Enables or disables interaction with the field.
    pub fn set_sensitive(&self, sensitive: bool) {
        self.root.set_sensitive(sensitive);
    }

    /// Registers a callback fired on every user-driven value change.
    pub fn connect_changed(&self, watcher: impl Fn(f64) + 'static) {
        self.inner.watchers.borrow_mut().push(Rc::new(watcher));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_snaps_clamps_and_formats() {
        let spec = NumberFieldSpec::new(0.0, 1.0, 0.05, 2, "");
        assert_eq!(spec.clamp(0.52), 0.5);
        assert_eq!(spec.clamp(-3.0), 0.0);
        assert_eq!(spec.clamp(9.0), 1.0);
        assert_eq!(spec.clamp(f64::NAN), 0.0);
        assert_eq!(spec.clamp(f64::INFINITY), 0.0);
        assert_eq!(spec.format(0.5), "0.50");
    }

    #[test]
    fn degenerate_specs_never_panic_or_return_nan() {
        // Inverted range: clamped to the smaller bound rather than panicking.
        let inverted = NumberFieldSpec::new(10.0, 0.0, 1.0, 0, "");
        assert_eq!(inverted.clamp(20.0), 10.0);
        assert_eq!(inverted.clamp(-5.0), 0.0);
        // NaN range and huge precision must stay finite.
        let broken = NumberFieldSpec::new(f64::NAN, f64::NAN, f64::NAN, usize::MAX, "");
        assert!(broken.clamp(1.0).is_finite());
        assert!(broken.format(1.0).contains('1'));
        // Precision is capped to something an f64 can actually carry.
        let deep = NumberFieldSpec::new(0.0, 1.0, 0.0, usize::MAX, "");
        let clamped = deep.clamp(0.25);
        assert!(clamped.is_finite(), "clamp returned {clamped}");
        assert_eq!(deep.format(0.25).split('.').nth(1).unwrap().len(), NumberFieldSpec::MAX_DECIMALS);
    }

    #[test]
    fn parsed_infinities_and_nan_commit_as_finite_values() {
        let spec = NumberFieldSpec::new(1.0, 10.0, 1.0, 0, "");
        for raw in ["inf", "-inf", "NaN", "1e999"] {
            let parsed = raw.parse::<f64>().expect("parses as float");
            let value = spec.clamp(parsed);
            assert!(value.is_finite(), "{raw} -> {value}");
            assert!((1.0..=10.0).contains(&value));
        }
    }

    #[gtk::test]
    fn typed_value_commits_and_notifies_once() {
        let field = TupaiNumberField::new(NumberFieldSpec::new(1.0, 96.0, 1.0, 0, "px"), 16.0);
        let seen = Rc::new(RefCell::new(Vec::new()));
        {
            let seen = Rc::clone(&seen);
            field.connect_changed(move |value| seen.borrow_mut().push(value));
        }
        field.entry().set_text("42");
        field.entry().emit_by_name::<()>("activate", &[]);
        assert_eq!(field.value(), 42.0);
        assert_eq!(*seen.borrow(), vec![42.0]);
        // Invalid text reverts to the committed value without notifying.
        field.entry().set_text("oops");
        field.entry().emit_by_name::<()>("activate", &[]);
        assert_eq!(field.entry().text(), "42");
        assert_eq!(*seen.borrow(), vec![42.0]);
        // Programmatic updates never notify.
        field.set_value(200.0);
        assert_eq!(field.value(), 96.0);
        assert_eq!(field.entry().text(), "96");
        assert_eq!(*seen.borrow(), vec![42.0]);
    }
}
