//! Collapsible side inspector and collapsible inspector sections.
//!
//! The inspector is a right-hand column with a header, a scrollable section
//! stack and a persistent collapse toggle: when collapsed it shrinks to a slim
//! strip that still carries the expand button, so the way back never
//! disappears off-screen.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, PolicyType, Revealer,
    RevealerTransitionType, ScrolledWindow, ToggleButton,
};

const COLLAPSED_WIDTH: i32 = 46;

struct Inner {
    root: GtkBox,
    title: Label,
    toggle: Button,
    toggle_icon: Image,
    scroller: ScrolledWindow,
    body: GtkBox,
    expanded_width: i32,
    collapsed: Cell<bool>,
    watchers: RefCell<Vec<Rc<dyn Fn(bool)>>>,
}

/// A collapsible right-side inspector column.
#[derive(Clone)]
pub struct TupaiInspector {
    inner: Rc<Inner>,
}

impl TupaiInspector {
    /// Builds an empty inspector `title` wide at `width` logical pixels.
    pub fn new(title: &str, width: i32) -> Self {
        let width = width.max(COLLAPSED_WIDTH + 80);
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("tupai-inspector");
        root.set_halign(Align::End);
        root.set_hexpand(false);
        root.set_vexpand(true);
        root.set_size_request(width, -1);

        let header = GtkBox::new(Orientation::Horizontal, 6);
        header.add_css_class("tupai-inspector-header");
        header.set_valign(Align::Center);

        let title_label = Label::new(Some(title));
        title_label.add_css_class("tupai-inspector-title");
        title_label.set_halign(Align::Start);
        title_label.set_hexpand(true);
        title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        header.append(&title_label);

        let toggle_icon = Image::from_icon_name("go-next-symbolic");
        let toggle = Button::new();
        toggle.add_css_class("tupai-inspector-toggle");
        toggle.set_child(Some(&toggle_icon));
        toggle.set_valign(Align::Center);
        toggle.set_tooltip_text(Some("Collapse inspector"));
        toggle.update_property(&[gtk::accessible::Property::Label(
            "Collapse inspector",
        )]);
        header.append(&toggle);

        let body = GtkBox::new(Orientation::Vertical, 0);
        body.add_css_class("tupai-inspector-sections");
        body.set_hexpand(true);

        let scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .propagate_natural_width(false)
            .propagate_natural_height(false)
            .min_content_width(0)
            .hexpand(true)
            .vexpand(true)
            .child(&body)
            .build();
        scroller.add_css_class("tupai-inspector-scroll");

        root.append(&header);
        root.append(&scroller);

        let inner = Rc::new(Inner {
            root,
            title: title_label,
            toggle,
            toggle_icon,
            scroller,
            body,
            expanded_width: width,
            collapsed: Cell::new(false),
            watchers: RefCell::new(Vec::new()),
        });

        {
            let weak = Rc::downgrade(&inner);
            inner.toggle.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.set_collapsed(!inner.collapsed.get());
                }
            });
        }

        Self { inner }
    }

    /// The inspector column widget.
    pub fn widget(&self) -> &GtkBox {
        &self.inner.root
    }

    /// The vertical section container.
    pub fn content(&self) -> &GtkBox {
        &self.inner.body
    }

    /// Adds a collapsible section and returns its handle.
    pub fn add_section(&self, title: &str) -> TupaiInspectorSection {
        self.add_section_with_state(title, true)
    }

    /// Adds a collapsible section with an explicit initial state.
    pub fn add_section_with_state(&self, title: &str, expanded: bool) -> TupaiInspectorSection {
        let section = TupaiInspectorSection::new(title, expanded);
        self.inner.body.append(section.widget());
        section
    }

    /// Collapses or expands the whole inspector.
    pub fn set_collapsed(&self, collapsed: bool) {
        self.inner.set_collapsed(collapsed);
    }

    /// Whether the inspector is collapsed to its slim strip.
    pub fn is_collapsed(&self) -> bool {
        self.inner.collapsed.get()
    }

    /// Registers a callback fired when collapse state changes.
    pub fn connect_collapsed_changed(&self, watcher: impl Fn(bool) + 'static) {
        self.inner.watchers.borrow_mut().push(Rc::new(watcher));
    }
}

impl Inner {
    fn set_collapsed(&self, collapsed: bool) {
        if self.collapsed.replace(collapsed) == collapsed {
            return;
        }
        if collapsed {
            self.root.add_css_class("tupai-inspector-collapsed");
            self.title.set_visible(false);
            self.scroller.set_visible(false);
            self.root.set_size_request(COLLAPSED_WIDTH, -1);
            self.toggle_icon.set_icon_name(Some("go-previous-symbolic"));
            self.toggle.set_tooltip_text(Some("Expand inspector"));
            self.toggle
                .update_property(&[gtk::accessible::Property::Label("Expand inspector")]);
        } else {
            self.root.remove_css_class("tupai-inspector-collapsed");
            self.title.set_visible(true);
            self.scroller.set_visible(true);
            self.root.set_size_request(self.expanded_width, -1);
            self.toggle_icon.set_icon_name(Some("go-next-symbolic"));
            self.toggle.set_tooltip_text(Some("Collapse inspector"));
            self.toggle
                .update_property(&[gtk::accessible::Property::Label("Collapse inspector")]);
        }
        let watchers = self.watchers.borrow().clone();
        for watcher in watchers {
            watcher(collapsed);
        }
    }
}

struct SectionInner {
    root: GtkBox,
    toggle: ToggleButton,
    arrow: Image,
    revealer: Revealer,
    body: GtkBox,
    watchers: RefCell<Vec<Rc<dyn Fn(bool)>>>,
}

/// One collapsible section inside a [`TupaiInspector`].
#[derive(Clone)]
pub struct TupaiInspectorSection {
    inner: Rc<SectionInner>,
}

impl TupaiInspectorSection {
    /// Builds a section with a header toggle and a revealable body.
    pub fn new(title: &str, expanded: bool) -> Self {
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("tupai-inspector-section");

        let header_content = GtkBox::new(Orientation::Horizontal, 6);
        header_content.set_can_target(false);
        let label = Label::new(Some(title));
        label.add_css_class("tupai-inspector-section-title");
        label.set_halign(Align::Start);
        label.set_hexpand(true);
        label.set_focusable(false);
        label.set_can_target(false);
        let arrow = Image::from_icon_name(section_icon(expanded));
        arrow.set_focusable(false);
        arrow.set_can_target(false);
        header_content.append(&label);
        header_content.append(&arrow);

        let toggle = ToggleButton::new();
        toggle.add_css_class("tupai-inspector-section-header");
        toggle.set_child(Some(&header_content));
        toggle.set_active(expanded);
        toggle.set_focus_on_click(true);
        toggle.set_tooltip_text(Some(&format!("Toggle {title} section")));
        toggle.update_property(&[gtk::accessible::Property::Label(title)]);

        let body = GtkBox::new(Orientation::Vertical, 8);
        body.add_css_class("tupai-inspector-section-body");
        let revealer = Revealer::new();
        revealer.add_css_class("tupai-inspector-section-revealer");
        revealer.set_transition_type(RevealerTransitionType::SlideDown);
        revealer.set_transition_duration(120);
        revealer.set_reveal_child(expanded);
        revealer.set_child(Some(&body));

        root.append(&toggle);
        root.append(&revealer);

        let inner = Rc::new(SectionInner {
            root,
            toggle,
            arrow,
            revealer,
            body,
            watchers: RefCell::new(Vec::new()),
        });

        {
            let weak: Weak<SectionInner> = Rc::downgrade(&inner);
            inner.toggle.connect_toggled(move |toggle| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let expanded = toggle.is_active();
                inner.revealer.set_reveal_child(expanded);
                inner.arrow.set_icon_name(Some(section_icon(expanded)));
                let watchers = inner.watchers.borrow().clone();
                for watcher in watchers {
                    watcher(expanded);
                }
            });
        }

        Self { inner }
    }

    /// The section widget.
    pub fn widget(&self) -> &GtkBox {
        &self.inner.root
    }

    /// The section's content column.
    pub fn content(&self) -> &GtkBox {
        &self.inner.body
    }

    /// Expands or collapses the section.
    pub fn set_expanded(&self, expanded: bool) {
        if self.inner.toggle.is_active() != expanded {
            self.inner.toggle.set_active(expanded);
        }
    }

    /// Whether the section body is expanded.
    pub fn is_expanded(&self) -> bool {
        self.inner.toggle.is_active()
    }

    /// The header toggle button, for focus tests or styling.
    pub fn header_button(&self) -> &ToggleButton {
        &self.inner.toggle
    }

    /// Registers a callback fired when the section is expanded/collapsed.
    pub fn connect_toggled(&self, watcher: impl Fn(bool) + 'static) {
        self.inner.watchers.borrow_mut().push(Rc::new(watcher));
    }
}

/// A non-collapsible section: a plain title label followed by its body.
///
/// Use when a group of controls should always be visible and the title is
/// only a visual divider.
#[derive(Clone)]
pub struct TupaiSection {
    root: GtkBox,
    body: GtkBox,
}

impl TupaiSection {
    /// Builds a section with the given title.
    pub fn new(title: &str) -> Self {
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("tupai-inspector-section");
        root.add_css_class("tupai-inspector-section-static");

        let header = GtkBox::new(Orientation::Horizontal, 6);
        header.add_css_class("tupai-inspector-section-header");
        header.set_can_target(false);
        let label = Label::new(Some(title));
        label.add_css_class("tupai-inspector-section-title");
        label.set_halign(Align::Start);
        label.set_hexpand(true);
        header.append(&label);

        let body = GtkBox::new(Orientation::Vertical, 8);
        body.add_css_class("tupai-inspector-section-body");

        root.append(&header);
        root.append(&body);
        Self { root, body }
    }

    /// The section widget.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// The section's content column.
    pub fn content(&self) -> &GtkBox {
        &self.body
    }
}

fn section_icon(expanded: bool) -> &'static str {
    if expanded {
        "pan-down-symbolic"
    } else {
        "pan-end-symbolic"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[gtk::test]
    fn inspector_collapses_to_a_still_expandable_strip() {
        let inspector = TupaiInspector::new("Inspector", 280);
        let section = inspector.add_section("Layers");
        assert!(!inspector.is_collapsed());
        let seen = Rc::new(Cell::new(None));
        {
            let seen = Rc::clone(&seen);
            inspector.connect_collapsed_changed(move |collapsed| seen.set(Some(collapsed)));
        }
        inspector.set_collapsed(true);
        assert!(inspector.is_collapsed());
        assert!(inspector.widget().has_css_class("tupai-inspector-collapsed"));
        assert_eq!(seen.get(), Some(true));
        assert!(inspector.widget().width_request() <= COLLAPSED_WIDTH);
        // The toggle stays inside the slim strip so the inspector is recoverable.
        assert!(inspector.inner.toggle.is_visible());
        inspector.set_collapsed(false);
        assert!(!inspector.is_collapsed());
        assert_eq!(inspector.widget().width_request(), 280);
        assert_eq!(seen.get(), Some(false));
        assert!(section.is_expanded());
    }

    #[gtk::test]
    fn section_toggles_body_and_reports_state() {
        let section = TupaiInspectorSection::new("Brush", true);
        let seen = Rc::new(RefCell::new(Vec::new()));
        {
            let seen = Rc::clone(&seen);
            section.connect_toggled(move |expanded| seen.borrow_mut().push(expanded));
        }
        assert!(section.is_expanded());
        section.set_expanded(false);
        assert!(!section.is_expanded());
        section.set_expanded(true);
        assert!(section.is_expanded());
        assert_eq!(*seen.borrow(), vec![false, true]);
        assert_eq!(section.header_button().tooltip_text().as_deref(), Some("Toggle Brush section"));
    }
}
