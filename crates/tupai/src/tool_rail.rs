//! Vertical tool rail with one selected tool and keyboard arrow navigation.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::gdk::Key;
use gtk::glib::Propagation;
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, EventControllerKey, Image, Orientation};

use crate::style;

struct ToolEntry {
    id: String,
    button: Button,
}

struct Inner {
    root: GtkBox,
    horizontal: bool,
    entries: RefCell<Vec<ToolEntry>>,
    selected: RefCell<Option<String>>,
    watchers: RefCell<Vec<Rc<dyn Fn(&str)>>>,
}

/// A vertical rail of icon tools (Brush, Fill, Transform, …).
///
/// Exactly one tool is selected at a time. Buttons are ordinary focusable
/// buttons with accessible labels; Up/Down/Home/End move focus and selection
/// between tools while Enter/Space activate the focused button.
#[derive(Clone)]
pub struct TupaiToolRail {
    inner: Rc<Inner>,
}

/// Handle for one tool added to a [`TupaiToolRail`].
#[derive(Clone)]
pub struct TupaiToolItem {
    id: String,
    button: Button,
    rail: TupaiToolRail,
}

impl TupaiToolRail {
    /// Builds an empty vertical tool rail.
    pub fn new() -> Self {
        Self::with_orientation(Orientation::Vertical)
    }

    /// Builds an empty horizontal tool rail, for placement in a top bar.
    pub fn new_horizontal() -> Self {
        Self::with_orientation(Orientation::Horizontal)
    }

    fn with_orientation(orientation: Orientation) -> Self {
        let horizontal = orientation == Orientation::Horizontal;
        let root = GtkBox::new(orientation, 4);
        root.add_css_class("tupai-tool-rail");
        if horizontal {
            root.add_css_class("tupai-tool-rail-horizontal");
            root.set_halign(Align::Start);
            root.set_valign(Align::Center);
            root.set_hexpand(false);
            root.set_vexpand(false);
        } else {
            root.set_halign(Align::Start);
            root.set_valign(Align::Fill);
            root.set_hexpand(false);
            root.set_vexpand(true);
        }
        root.update_property(&[gtk::accessible::Property::Label("Tools")]);

        let inner = Rc::new(Inner {
            root,
            horizontal,
            entries: RefCell::new(Vec::new()),
            selected: RefCell::new(None),
            watchers: RefCell::new(Vec::new()),
        });

        let weak = Rc::downgrade(&inner);
        let key = EventControllerKey::new();
        key.connect_key_pressed(move |_, keyval, _, _| {
            let Some(inner) = weak.upgrade() else {
                return Propagation::Proceed;
            };
            inner.on_key(keyval)
        });
        inner.root.add_controller(key);

        Self { inner }
    }

    /// The rail widget.
    pub fn widget(&self) -> &GtkBox {
        &self.inner.root
    }

    /// Adds a tool from a themed icon name.
    pub fn add_tool(&self, id: &str, icon_name: &str, label: &str) -> TupaiToolItem {
        let icon = Image::from_icon_name(icon_name);
        self.add_tool_widget(id, &icon, label)
    }

    /// Adds a tool with caller-supplied icon content (for example a Cairo
    /// glyph) and an accessible label/tooltip.
    pub fn add_tool_widget(
        &self,
        id: &str,
        content: &impl IsA<gtk::Widget>,
        label: &str,
    ) -> TupaiToolItem {
        let button = Button::new();
        button.add_css_class("tupai-tool-item");
        button.set_child(Some(content));
        button.set_tooltip_text(Some(label));
        button.update_property(&[gtk::accessible::Property::Label(label)]);
        button.set_halign(Align::Center);
        button.set_valign(Align::Start);
        button.set_hexpand(false);

        let weak = Rc::downgrade(&self.inner);
        let clicked_id = id.to_string();
        button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = inner.select(&clicked_id);
            }
        });

        self.inner.entries.borrow_mut().push(ToolEntry {
            id: id.to_string(),
            button: button.clone(),
        });
        self.inner.root.append(&button);

        TupaiToolItem {
            id: id.to_string(),
            button,
            rail: self.clone(),
        }
    }

    /// Selects `id`, updates the selected styling and notifies watchers when
    /// the selection changed. Returns false when no such tool exists.
    pub fn select(&self, id: &str) -> bool {
        self.inner.select(id)
    }

    /// The selected tool id, if any.
    pub fn selected(&self) -> Option<String> {
        self.inner.selected.borrow().clone()
    }

    /// Registers a callback fired with the tool id whenever selection changes.
    pub fn connect_changed(&self, watcher: impl Fn(&str) + 'static) {
        self.inner.watchers.borrow_mut().push(Rc::new(watcher));
    }
}

impl Default for TupaiToolRail {
    fn default() -> Self {
        Self::new()
    }
}

impl TupaiToolItem {
    /// The tool id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The tool button, for tooltips or extra controllers.
    pub fn widget(&self) -> &Button {
        &self.button
    }

    /// Selects this tool programmatically.
    pub fn select(&self) -> bool {
        self.rail.select(&self.id)
    }
}

impl Inner {
    fn select(&self, id: &str) -> bool {
        let exists = self.entries.borrow().iter().any(|entry| entry.id == id);
        if !exists {
            return false;
        }
        let changed = self.selected.borrow().as_deref() != Some(id);
        if changed {
            *self.selected.borrow_mut() = Some(id.to_string());
            for entry in self.entries.borrow().iter() {
                set_selected(&entry.button, entry.id == id);
            }
            let watchers = self.watchers.borrow().clone();
            for watcher in watchers {
                watcher(id);
            }
        }
        true
    }

    fn on_key(&self, keyval: Key) -> Propagation {
        let entries = self.entries.borrow();
        if entries.is_empty() {
            return Propagation::Proceed;
        }
        let count = entries.len();
        let current = entries
            .iter()
            .position(|entry| entry.button.has_focus())
            .or_else(|| {
                let selected = self.selected.borrow();
                selected
                    .as_deref()
                    .and_then(|id| entries.iter().position(|entry| entry.id == id))
            });
        let previous = if self.horizontal {
            matches!(keyval, Key::Left | Key::KP_Left)
        } else {
            matches!(keyval, Key::Up | Key::KP_Up)
        };
        let next = if self.horizontal {
            matches!(keyval, Key::Right | Key::KP_Right)
        } else {
            matches!(keyval, Key::Down | Key::KP_Down)
        };
        let target = if previous {
            match current {
                Some(index) => Some((index + count - 1) % count),
                None => Some(count - 1),
            }
        } else if next {
            match current {
                Some(index) => Some((index + 1) % count),
                None => Some(0),
            }
        } else {
            match keyval {
                Key::Home | Key::KP_Home => Some(0),
                Key::End | Key::KP_End => Some(count - 1),
                _ => None,
            }
        };
        let Some(target) = target else {
            return Propagation::Proceed;
        };
        let entry = &entries[target];
        entry.button.grab_focus();
        let id = entry.id.clone();
        drop(entries);
        let _ = self.select(&id);
        Propagation::Stop
    }
}

fn set_selected(button: &Button, selected: bool) {
    if selected {
        button.add_css_class(style::SELECTED);
    } else {
        button.remove_css_class(style::SELECTED);
    }
    button.update_property(&[gtk::accessible::Property::Description(if selected {
        "Selected tool"
    } else {
        ""
    })]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    fn selecting_a_tool_updates_style_and_notifies_once() {
        let rail = TupaiToolRail::new();
        let brush = rail.add_tool("brush", "document-edit-symbolic", "Brush");
        let fill = rail.add_tool("fill", "color-select-symbolic", "Fill");
        assert_eq!(rail.selected(), None);

        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        {
            let seen = Rc::clone(&seen);
            rail.connect_changed(move |id| seen.borrow_mut().push(id.to_string()));
        }
        assert!(brush.select());
        assert_eq!(rail.selected().as_deref(), Some("brush"));
        assert!(brush.widget().has_css_class(style::SELECTED));
        assert!(!fill.widget().has_css_class(style::SELECTED));
        // Selecting the already-selected tool is a no-op for watchers.
        assert!(rail.select("brush"));
        assert!(rail.select("fill"));
        assert!(!rail.select("missing"));
        assert_eq!(*seen.borrow(), vec!["brush".to_string(), "fill".to_string()]);
        assert!(fill.widget().has_css_class(style::SELECTED));
        assert!(!brush.widget().has_css_class(style::SELECTED));
    }

    #[gtk::test]
    fn tool_button_is_focusable_and_labelled() {
        let rail = TupaiToolRail::new();
        let brush = rail.add_tool("brush", "document-edit-symbolic", "Brush");
        assert!(brush.widget().is_focusable());
        assert_eq!(brush.widget().tooltip_text().as_deref(), Some("Brush"));
    }
}
