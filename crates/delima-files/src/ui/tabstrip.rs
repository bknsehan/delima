//! The compact tab strip above the file view.
//!
//! One row of buttons; the active tab carries the accent pill. Closing uses the
//! middle button or the small close affordance, matching Dolphin.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::ui::sidebar::{
    PopoverSlot, close_context_menu, context_item, context_menu_body, finish_context_menu,
    popover_coordinates, popover_slot, present_context_menu,
};
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Label, Orientation, Popover, Separator};

/// A tab's context-menu action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabAction {
    /// Close every tab except this one.
    CloseOthers,
    /// Close every tab to the right of this one.
    CloseToRight,
    /// Open this tab's folder again in a new tab.
    Duplicate,
    /// Open this tab's folder in a new focused tab.
    OpenInNewTab,
    /// Open this tab's folder in a background tab.
    OpenInBackgroundTab,
}

/// Callbacks the strip reports to its owner.
#[derive(Default)]
struct Handlers {
    activate: Option<Box<dyn Fn(usize)>>,
    close: Option<Box<dyn Fn(usize)>>,
    action: Option<Box<dyn Fn(TabAction, usize)>>,
    new_folder: Option<Box<dyn Fn()>>,
}

/// The tab strip widget.
#[derive(Clone)]
pub struct TabStrip {
    root: GtkBox,
    tabs: GtkBox,
    handlers: Rc<RefCell<Handlers>>,
    active_menu: PopoverSlot,
}

impl TabStrip {
    /// Builds an empty strip with a trailing "+" New Folder button.
    pub fn new() -> Self {
        let root = GtkBox::new(Orientation::Horizontal, 4);
        root.add_css_class("tupai-tabstrip");
        root.set_margin_start(8);
        root.set_margin_end(8);
        root.set_margin_top(2);
        root.set_margin_bottom(2);

        let tabs = GtkBox::new(Orientation::Horizontal, 4);
        tabs.set_hexpand(true);
        let handlers = Rc::new(RefCell::new(Handlers::default()));

        let add = Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("New Folder (Ctrl+Shift+N)")
            .has_frame(false)
            .build();
        add.add_css_class("tupai-flat");
        {
            let handlers = Rc::clone(&handlers);
            add.connect_clicked(move |_| {
                if let Some(handler) = handlers.borrow().new_folder.as_ref() {
                    handler();
                }
            });
        }

        root.append(&tabs);
        root.append(&add);
        Self {
            root,
            tabs,
            handlers,
            active_menu: popover_slot(),
        }
    }

    /// The widget to place in the window.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Registers the activation callback.
    pub fn connect_activate(&self, handler: impl Fn(usize) + 'static) {
        self.handlers.borrow_mut().activate = Some(Box::new(handler));
    }

    /// Registers the close callback.
    pub fn connect_close(&self, handler: impl Fn(usize) + 'static) {
        self.handlers.borrow_mut().close = Some(Box::new(handler));
    }

    /// Registers the tab context-menu action callback.
    pub fn connect_action(&self, handler: impl Fn(TabAction, usize) + 'static) {
        self.handlers.borrow_mut().action = Some(Box::new(handler));
    }

    /// Registers the New Folder callback.
    pub fn connect_new_folder(&self, handler: impl Fn() + 'static) {
        self.handlers.borrow_mut().new_folder = Some(Box::new(handler));
    }

    /// Rebuilds the tabs for `folders`, marking `active`.
    pub fn render(&self, folders: &[PathBuf], active: usize) {
        // Rebuilding is cheap at tab counts (tens), and avoids tracking
        // per-tab state through every navigation.
        while let Some(child) = self.tabs.first_child() {
            self.tabs.remove(&child);
        }
        for (index, folder) in folders.iter().enumerate() {
            // A box, not a button: a `Button` nested inside another `Button`
            // breaks GTK4 click routing, so the close button could never
            // receive its own clicks. Gestures on the box handle activate and
            // middle-click close; the close button is a sibling of the label.
            let tab = GtkBox::new(Orientation::Horizontal, 6);
            tab.add_css_class("tupai-tab");
            if index == active {
                tab.add_css_class("tupai-selected");
            }
            tab.set_tooltip_text(Some(&folder.display().to_string()));

            let label = Label::new(Some(&tab_label(folder)));
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_max_width_chars(18);
            label.set_halign(Align::Start);
            tab.append(&label);

            let close = Button::builder()
                .icon_name("window-close-symbolic")
                .has_frame(false)
                .tooltip_text("Close Tab (Ctrl+W)")
                .build();
            close.add_css_class("tupai-tab-close");
            {
                let handlers = Rc::clone(&self.handlers);
                close.connect_clicked(move |_| {
                    if let Some(handler) = handlers.borrow().close.as_ref() {
                        handler(index);
                    }
                });
            }
            tab.append(&close);

            // Left-click activates. The close button claims its own clicks, so
            // bubbling never reaches this gesture when `×` is pressed.
            let activate = gtk::GestureClick::new();
            activate.set_button(gtk::gdk::BUTTON_PRIMARY);
            {
                let handlers = Rc::clone(&self.handlers);
                activate.connect_released(move |gesture, _, _, _| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    if let Some(handler) = handlers.borrow().activate.as_ref() {
                        handler(index);
                    }
                });
            }
            tab.add_controller(activate);

            // Middle-click closes, the convention every browser and Dolphin use.
            let middle = gtk::GestureClick::new();
            middle.set_button(gtk::gdk::BUTTON_MIDDLE);
            {
                let handlers = Rc::clone(&self.handlers);
                middle.connect_released(move |gesture, _, _, _| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    if let Some(handler) = handlers.borrow().close.as_ref() {
                        handler(index);
                    }
                });
            }
            tab.add_controller(middle);

            // Right-click opens the tab actions menu.
            let secondary = gtk::GestureClick::new();
            secondary.set_button(gtk::gdk::BUTTON_SECONDARY);
            {
                let handlers = Rc::clone(&self.handlers);
                let anchor = self.root.clone();
                let menu_slot = Rc::clone(&self.active_menu);
                let tab_widget = tab.clone();
                secondary.connect_pressed(move |gesture, _, x, y| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    show_tab_menu(&handlers, &anchor, &menu_slot, &tab_widget, index, x, y);
                });
            }
            tab.add_controller(secondary);

            self.tabs.append(&tab);
        }
    }

    /// Shows or hides the strip (hidden with a single tab, like Dolphin).
    pub fn set_visible(&self, visible: bool) {
        self.root.set_visible(visible);
    }
}

/// Presents the right-click menu for tab `index`.
fn show_tab_menu(
    handlers: &Rc<RefCell<Handlers>>,
    anchor: &GtkBox,
    menu_slot: &PopoverSlot,
    tab_widget: &GtkBox,
    index: usize,
    x: f64,
    y: f64,
) {
    let popover = Popover::new();
    popover.set_has_arrow(false);
    let body = context_menu_body();
    let add = |label: &str, action: TabAction| {
        let row = context_item(label, None);
        let popover_clone = popover.clone();
        let handlers = Rc::clone(handlers);
        let menu_slot = Rc::clone(menu_slot);
        row.connect_clicked(move |_| {
            close_context_menu(&menu_slot);
            popover_clone.popdown();
            if let Some(callback) = handlers.borrow().action.as_ref() {
                callback(action, index);
            }
        });
        body.append(&row);
    };
    add("Close Others", TabAction::CloseOthers);
    add("Close to the Right", TabAction::CloseToRight);
    body.append(&Separator::new(Orientation::Horizontal));
    add("Duplicate Tab", TabAction::Duplicate);
    add("Open in New Tab", TabAction::OpenInNewTab);
    add("Open in Background Tab", TabAction::OpenInBackgroundTab);
    finish_context_menu(&popover, &body, menu_slot);
    popover.set_child(Some(&body));
    popover.set_parent(anchor);
    let (px, py) = popover_coordinates(tab_widget, anchor, x, y);
    popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(px, py, 1, 1)));
    present_context_menu(&popover, &body);
}

/// The short label shown on a tab button.
pub fn tab_label(folder: &Path) -> String {
    if let Some(name) = folder.file_name() {
        let name = name.to_string_lossy();
        if !name.is_empty() {
            return name.into_owned();
        }
    }
    // The root has no file name.
    folder.display().to_string()
}

impl Default for TabStrip {
    fn default() -> Self {
        Self::new()
    }
}

/// Keeps the strip in sync with a tab list without a live widget.
pub fn labels(folders: &[PathBuf]) -> Vec<String> {
    folders.iter().map(|folder| tab_label(folder)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_labels_use_the_folder_name() {
        assert_eq!(tab_label(Path::new("/home/tester/Documents")), "Documents");
        assert_eq!(tab_label(Path::new("/")), "/");
    }

    #[test]
    fn labels_are_in_strip_order() {
        let folders = vec![PathBuf::from("/a"), PathBuf::from("/b/c")];
        assert_eq!(labels(&folders), ["a", "c"]);
    }

    #[test]
    fn tab_label_of_root_is_root() {
        // `Path::new("/").file_name()` is None, so the display string is used.
        assert_eq!(tab_label(Path::new("/")), "/");
        assert!(tab_label(Path::new("/")).len() == 1);
    }

    /// Every tab is a `Box` (never a `Button` wrapping another `Button`), and
    /// clicking its `.tupai-tab-close` child reports the tab index to the close
    /// handler.
    #[gtk::test]
    fn close_button_inside_a_tab_invokes_the_close_callback() {
        let strip = TabStrip::new();
        let closed = Rc::new(RefCell::new(Vec::new()));
        {
            let closed = Rc::clone(&closed);
            strip.connect_close(move |index| closed.borrow_mut().push(index));
        }
        let folders = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        strip.render(&folders, 0);

        let mut tabs = Vec::new();
        let mut child = strip.tabs.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            tabs.push(widget);
        }
        assert_eq!(tabs.len(), 2);
        assert!(
            tabs[0].clone().downcast::<GtkBox>().is_ok(),
            "a tab must be a box, not a button"
        );
        assert!(tabs[0].has_css_class("tupai-tab"));
        assert!(tabs[0].has_css_class("tupai-selected"));
        assert!(!tabs[1].has_css_class("tupai-selected"));

        let mut close_buttons = Vec::new();
        let mut child = tabs[1].first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Ok(button) = widget.clone().downcast::<Button>()
                && button.has_css_class("tupai-tab-close")
            {
                close_buttons.push(button);
            }
        }
        assert_eq!(close_buttons.len(), 1, "each tab has one close button");
        assert!(
            close_buttons[0]
                .parent()
                .is_some_and(|parent| parent == tabs[1]),
            "the close button is a sibling of the label, not nested in another button"
        );
        close_buttons[0].emit_clicked();
        assert_eq!(*closed.borrow(), vec![1]);
    }
}
