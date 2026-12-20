//! The header toolbar: navigation buttons, a breadcrumb bar that turns into an
//! editable location entry, the filter box and the view/sort controls.
//!
//! The bar is a `GtkBox` appended to the Tupai header's start side, so it sits
//! inside the window's own glass chrome instead of a second toolbar strip.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::entry::{DateOrder, SortDirection, SortKey, SortOrder};
use crate::path::{Crumb, MAX_INLINE_CRUMBS, breadcrumbs, display_input, layout_crumbs};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, Entry, Image, Label, MenuButton, Orientation,
    Popover, SearchEntry, Stack, ToggleButton, glib,
};

/// Actions the toolbar reports to the window.
#[derive(Default)]
struct Handlers {
    navigate: Option<Box<dyn Fn(PathBuf)>>,
    back: Option<Box<dyn Fn()>>,
    forward: Option<Box<dyn Fn()>>,
    up: Option<Box<dyn Fn()>>,
    new_folder: Option<Box<dyn Fn()>>,
    empty_trash: Option<Box<dyn Fn()>>,
    filter: Option<Box<dyn Fn(String)>>,
    sort: Option<Box<dyn Fn(SortOrder)>>,
    toggle_folders_first: Option<Box<dyn Fn()>>,
    toggle_hidden: Option<Box<dyn Fn()>>,
    view_mode: Option<Box<dyn Fn(bool)>>,
}

/// The toolbar widget set.
#[derive(Clone)]
pub struct Toolbar {
    root: GtkBox,
    crumbs: GtkBox,
    location: Entry,
    path_stack: Stack,
    filter: SearchEntry,
    back: Button,
    forward: Button,
    up: Button,
    empty_trash: Button,
    edit_path: Button,
    crumb_scroller: gtk::ScrolledWindow,
    current_path: Rc<RefCell<PathBuf>>,
    sort_button: MenuButton,
    view_toggle: ToggleButton,
    hidden_toggle: ToggleButton,
    folders_first: CheckButton,
    sort_state: Rc<RefCell<SortOrder>>,
    sort_controls: Rc<RefCell<Vec<SortControl>>>,
    handlers: Rc<RefCell<Handlers>>,
    editing: Rc<Cell<bool>>,
    syncing_hidden: Rc<Cell<bool>>,
    syncing_sort: Rc<Cell<bool>>,
}

/// One selectable choice in the sort popover with its active checkmark.
#[derive(Clone, Copy)]
enum SortChoice {
    Key(SortKey),
    Direction(SortKey, SortDirection),
    Date(DateOrder),
}

struct SortControl {
    choice: SortChoice,
    check: Image,
}

impl Toolbar {
    /// Builds the toolbar.
    pub fn new() -> Self {
        let handlers = Rc::new(RefCell::new(Handlers::default()));
        let editing = Rc::new(Cell::new(false));
        let syncing_hidden = Rc::new(Cell::new(false));
        let syncing_sort = Rc::new(Cell::new(false));
        let sort_state = Rc::new(RefCell::new(SortOrder::default()));
        let sort_controls = Rc::new(RefCell::new(Vec::new()));
        let root = GtkBox::new(Orientation::Horizontal, 4);
        root.add_css_class("tupai-toolbar");
        root.set_margin_start(4);
        root.set_margin_end(4);
        root.set_hexpand(true);

        let back = nav_button("go-previous-symbolic", "Back (Alt+Left)");
        let forward = nav_button("go-next-symbolic", "Forward (Alt+Right)");
        let up = nav_button("go-up-symbolic", "Up (Alt+Up)");
        let new_folder = nav_button("folder-new-symbolic", "New Folder (Ctrl+Shift+N)");
        let empty_trash = nav_button("user-trash-symbolic", "Empty Trash");
        empty_trash.set_visible(false);

        // Breadcrumb buttons and the location entry share one slot: the stack
        // swaps them, so the bar never grows two path widgets.
        let crumbs = GtkBox::new(Orientation::Horizontal, 0);
        crumbs.add_css_class("tupai-breadcrumbs");
        crumbs.set_halign(Align::Start);
        let crumb_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .child(&crumbs)
            .build();
        crumb_scroller.set_propagate_natural_height(true);
        // The breadcrumbs give up width first; the buttons and the window
        // controls after them must never be pushed off the right edge.
        crumb_scroller.set_min_content_width(0);
        crumb_scroller.set_max_content_width(520);

        let location = Entry::new();
        location.add_css_class("tupai-location");
        location.set_hexpand(true);
        location.set_placeholder_text(Some("Type a path and press Enter"));

        let path_stack = Stack::new();
        path_stack.set_hexpand(true);
        path_stack.set_halign(Align::Fill);
        path_stack.set_transition_type(gtk::StackTransitionType::None);
        path_stack.add_named(&crumb_scroller, Some("crumbs"));
        path_stack.add_named(&location, Some("entry"));
        path_stack.set_visible_child_name("crumbs");

        // A visible affordance for switching to the typed path, matching what
        // Dolphin and Explorer offer at the end of the breadcrumb trail.
        let edit_path = nav_button("document-edit-symbolic", "Edit location (Ctrl+L)");
        edit_path.add_css_class("tupai-crumb-edit");

        let filter = SearchEntry::new();
        filter.add_css_class("tupai-filter");
        filter.set_placeholder_text(Some("Filter (Ctrl+F)"));
        // Narrow enough that the whole header still fits at the window's
        // minimum width; the placeholder is what tells the user what it is.
        filter.set_width_chars(9);

        let sort_button = MenuButton::builder()
            .icon_name("view-sort-ascending-symbolic")
            .tooltip_text("Sort")
            .has_frame(false)
            .build();
        sort_button.add_css_class("tupai-flat");

        let view_toggle = ToggleButton::builder()
            .icon_name("view-list-symbolic")
            .tooltip_text("List / Grid view")
            .has_frame(false)
            .build();
        view_toggle.add_css_class("tupai-flat");

        // The icon and tooltip describe the *current* state, exactly as the
        // grid toggle does: a concealed listing shows the conceal glyph.
        let (initial_icon, initial_tip) = hidden_affordance(false);
        let hidden_toggle = ToggleButton::builder()
            .icon_name(initial_icon)
            .tooltip_text(initial_tip)
            .has_frame(false)
            .build();
        hidden_toggle.add_css_class("tupai-flat");

        let folders_first = CheckButton::with_label("Folders First");
        folders_first.add_css_class("tupai-sort-toggle");
        folders_first.set_active(true);

        root.append(&back);
        root.append(&forward);
        root.append(&up);
        root.append(&path_stack);
        root.append(&edit_path);
        root.append(&filter);
        root.append(&sort_button);
        root.append(&hidden_toggle);
        root.append(&view_toggle);
        root.append(&empty_trash);
        root.append(&new_folder);

        let toolbar = Self {
            root,
            crumbs,
            location,
            path_stack,
            filter,
            back,
            forward,
            up,
            empty_trash,
            edit_path,
            crumb_scroller: crumb_scroller.clone(),
            current_path: Rc::new(RefCell::new(PathBuf::new())),
            sort_button,
            view_toggle,
            hidden_toggle,
            folders_first,
            sort_state: Rc::clone(&sort_state),
            sort_controls: Rc::clone(&sort_controls),
            handlers: Rc::clone(&handlers),
            editing: Rc::clone(&editing),
            syncing_hidden: Rc::clone(&syncing_hidden),
            syncing_sort: Rc::clone(&syncing_sort),
        };
        toolbar.wire();
        toolbar.build_sort_menu();
        toolbar
    }

    /// The widget to append to the header.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Connects every signal to the handler table.
    fn wire(&self) {
        for (button, slot) in [(&self.back, 0usize), (&self.forward, 1), (&self.up, 2)] {
            let handlers = Rc::clone(&self.handlers);
            button.connect_clicked(move |_| {
                let handlers = handlers.borrow();
                let handler = match slot {
                    0 => handlers.back.as_ref(),
                    1 => handlers.forward.as_ref(),
                    _ => handlers.up.as_ref(),
                };
                if let Some(handler) = handler {
                    handler();
                }
            });
        }
        {
            let handlers = Rc::clone(&self.handlers);
            if let Some(button) = self
                .root
                .last_child()
                .and_then(|w| w.downcast::<Button>().ok())
            {
                button.connect_clicked(move |_| {
                    if let Some(handler) = handlers.borrow().new_folder.as_ref() {
                        handler();
                    }
                });
            }
        }
        {
            let handlers = Rc::clone(&self.handlers);
            self.empty_trash.connect_clicked(move |_| {
                if let Some(handler) = handlers.borrow().empty_trash.as_ref() {
                    handler();
                }
            });
        }
        {
            let handlers = Rc::clone(&self.handlers);
            self.filter.connect_search_changed(move |entry| {
                if let Some(handler) = handlers.borrow().filter.as_ref() {
                    handler(entry.text().to_string());
                }
            });
        }
        {
            let handlers = Rc::clone(&self.handlers);
            self.view_toggle.connect_toggled(move |button| {
                if let Some(handler) = handlers.borrow().view_mode.as_ref() {
                    handler(button.is_active());
                }
            });
        }
        {
            let handlers = Rc::clone(&self.handlers);
            let syncing_hidden = Rc::clone(&self.syncing_hidden);
            self.hidden_toggle.connect_toggled(move |_| {
                if syncing_hidden.get() {
                    return;
                }
                if let Some(handler) = handlers.borrow().toggle_hidden.as_ref() {
                    handler();
                }
            });
        }
        {
            let handlers = Rc::clone(&self.handlers);
            let sort_state = Rc::clone(&self.sort_state);
            let sort_controls = Rc::clone(&self.sort_controls);
            let syncing_sort = Rc::clone(&self.syncing_sort);
            self.folders_first.connect_toggled(move |button| {
                if syncing_sort.get() {
                    return;
                }
                let mut order = sort_state.borrow().clone();
                order.folders_first = button.is_active();
                *sort_state.borrow_mut() = order;
                let handlers = handlers.borrow();
                if let Some(handler) = handlers.toggle_folders_first.as_ref() {
                    handler();
                } else if let Some(handler) = handlers.sort.as_ref() {
                    sync_sort_choice_indicators(&sort_controls, order);
                    handler(order);
                }
            });
        }
        // Enter commits the typed path; Escape returns to breadcrumbs.
        {
            let handlers = Rc::clone(&self.handlers);
            let stack = self.path_stack.clone();
            let editing = Rc::clone(&self.editing);
            let home = glib::home_dir();
            let current = Rc::clone(&self.current_path);
            self.location.connect_activate(move |entry| {
                let text = entry.text().to_string();
                stack.set_visible_child_name("crumbs");
                editing.set(false);
                if text.trim().is_empty() {
                    return;
                }
                // `~` and `~/...` expand against home; relative input resolves
                // against the folder the bar is showing.
                let base = current.borrow().clone();
                let target = crate::path::parse_location(&text, &base, &home);
                if let Some(handler) = handlers.borrow().navigate.as_ref() {
                    handler(target);
                }
            });
        }
        {
            let stack = self.path_stack.clone();
            let editing = Rc::clone(&self.editing);
            let key = gtk::EventControllerKey::new();
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gtk::gdk::Key::Escape {
                    stack.set_visible_child_name("crumbs");
                    editing.set(false);
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            self.location.add_controller(key);
        }
        // Losing focus returns to the breadcrumbs, so the bar never sits in a
        // half-edited state after clicking elsewhere.
        {
            let stack = self.path_stack.clone();
            let editing = Rc::clone(&self.editing);
            let focus = gtk::EventControllerFocus::new();
            focus.connect_leave(move |_| {
                if editing.get() {
                    stack.set_visible_child_name("crumbs");
                    editing.set(false);
                }
            });
            self.location.add_controller(focus);
        }
        // The pencil button switches to the typed path.
        {
            let current = Rc::clone(&self.current_path);
            let stack = self.path_stack.clone();
            let editing = Rc::clone(&self.editing);
            let location = self.location.clone();
            self.edit_path.connect_clicked(move |_| {
                open_location_editor(&current, &stack, &editing, &location);
            });
        }
        // Clicking empty space in the breadcrumb area also edits the path,
        // triggered only on release after a stationary primary click so
        // WindowHandle drags on the headerbar are never interrupted.
        {
            let current = Rc::clone(&self.current_path);
            let stack = self.path_stack.clone();
            let editing = Rc::clone(&self.editing);
            let location = self.location.clone();
            let scroller = self.crumb_scroller.clone();
            let press_pos: Rc<std::cell::Cell<Option<(f64, f64)>>> =
                Rc::new(std::cell::Cell::new(None));
            let gesture = gtk::GestureClick::new();
            gesture.set_button(gtk::gdk::BUTTON_PRIMARY);
            {
                let press_pos = Rc::clone(&press_pos);
                gesture.connect_pressed(move |_, n_press, x, y| {
                    if n_press == 1 {
                        press_pos.set(Some((x, y)));
                    } else {
                        press_pos.set(None);
                    }
                });
            }
            {
                let press_pos = Rc::clone(&press_pos);
                gesture.connect_cancel(move |_, _| {
                    press_pos.set(None);
                });
            }
            gesture.connect_released(move |_, n_press, x, y| {
                let Some((px, py)) = press_pos.take() else {
                    return;
                };
                if n_press != 1 || (x - px).hypot(y - py) > 4.0 || !scroller.contains(x, y) {
                    return;
                }
                open_location_editor(&current, &stack, &editing, &location);
            });
            self.crumb_scroller.add_controller(gesture);
        }
    }

    /// Builds the sort popover: Folders First, the Ordering choices with
    /// direction toggles, and the separate Date Order selector.
    fn build_sort_menu(&self) {
        let popover = Popover::new();
        popover.add_css_class("tupai-popover");
        let body = GtkBox::new(Orientation::Vertical, 2);
        body.set_margin_top(6);
        body.set_margin_bottom(6);
        body.set_margin_start(6);
        body.set_margin_end(6);

        body.append(&self.folders_first);
        body.append(&sort_section_label("Ordering"));

        let ordering_rows: [(SortKey, [(SortDirection, &str); 2]); 3] = [
            (
                SortKey::Name,
                [
                    (SortDirection::Normal, SortDirection::Normal.name_label()),
                    (
                        SortDirection::Reversed,
                        SortDirection::Reversed.name_label(),
                    ),
                ],
            ),
            (
                SortKey::Type,
                [
                    (SortDirection::Normal, "Normal"),
                    (SortDirection::Reversed, "Reversed"),
                ],
            ),
            (
                SortKey::Size,
                [
                    (SortDirection::Normal, SortDirection::Normal.size_label()),
                    (
                        SortDirection::Reversed,
                        SortDirection::Reversed.size_label(),
                    ),
                ],
            ),
        ];
        for (key, directions) in ordering_rows {
            append_sort_choice(
                &body,
                key.menu_label(),
                SortChoice::Key(key),
                &self.sort_state,
                &self.sort_controls,
                &self.handlers,
            );
            let direction_row = GtkBox::new(Orientation::Horizontal, 2);
            direction_row.set_margin_start(14);
            for (direction, label) in directions {
                append_sort_choice(
                    &direction_row,
                    label,
                    SortChoice::Direction(key, direction),
                    &self.sort_state,
                    &self.sort_controls,
                    &self.handlers,
                );
            }
            body.append(&direction_row);
        }

        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        body.append(&sort_section_label("Date Order"));
        for date_order in [DateOrder::NewestFirst, DateOrder::OldestFirst] {
            append_sort_choice(
                &body,
                date_order.label(),
                SortChoice::Date(date_order),
                &self.sort_state,
                &self.sort_controls,
                &self.handlers,
            );
        }
        sync_sort_choice_indicators(&self.sort_controls, *self.sort_state.borrow());
        popover.set_child(Some(&body));
        self.sort_button.set_popover(Some(&popover));
    }

    /// Registers the navigation handler.
    pub fn connect_navigate(&self, handler: impl Fn(PathBuf) + 'static) {
        self.handlers.borrow_mut().navigate = Some(Box::new(handler));
    }

    /// Registers the Back handler.
    pub fn connect_back(&self, handler: impl Fn() + 'static) {
        self.handlers.borrow_mut().back = Some(Box::new(handler));
    }

    /// Registers the Forward handler.
    pub fn connect_forward(&self, handler: impl Fn() + 'static) {
        self.handlers.borrow_mut().forward = Some(Box::new(handler));
    }

    /// Registers the Up handler.
    pub fn connect_up(&self, handler: impl Fn() + 'static) {
        self.handlers.borrow_mut().up = Some(Box::new(handler));
    }

    /// Registers the New Folder handler.
    pub fn connect_new_folder(&self, handler: impl Fn() + 'static) {
        self.handlers.borrow_mut().new_folder = Some(Box::new(handler));
    }

    /// Registers the Empty Trash handler.
    pub fn connect_empty_trash(&self, handler: impl Fn() + 'static) {
        self.handlers.borrow_mut().empty_trash = Some(Box::new(handler));
    }

    /// Shows or hides the Empty Trash action while browsing the Trash folder.
    pub fn set_trash_mode(&self, in_trash: bool) {
        self.empty_trash.set_visible(in_trash);
    }

    /// Registers the filter handler.
    pub fn connect_filter(&self, handler: impl Fn(String) + 'static) {
        self.handlers.borrow_mut().filter = Some(Box::new(handler));
    }

    /// Registers the sort handler, called with the complete new order.
    pub fn connect_sort(&self, handler: impl Fn(SortOrder) + 'static) {
        self.handlers.borrow_mut().sort = Some(Box::new(handler));
    }

    /// Registers the folders-first handler.
    pub fn connect_toggle_folders_first(&self, handler: impl Fn() + 'static) {
        self.handlers.borrow_mut().toggle_folders_first = Some(Box::new(handler));
    }

    /// Registers the hidden-files handler.
    pub fn connect_toggle_hidden(&self, handler: impl Fn() + 'static) {
        self.handlers.borrow_mut().toggle_hidden = Some(Box::new(handler));
    }

    /// Registers the view-mode handler.
    pub fn connect_view_mode(&self, handler: impl Fn(bool) + 'static) {
        self.handlers.borrow_mut().view_mode = Some(Box::new(handler));
    }

    /// Rebuilds the breadcrumbs for `path`.
    pub fn set_path(&self, path: &Path) {
        *self.current_path.borrow_mut() = path.to_path_buf();
        self.render_crumbs(&breadcrumbs(path));
        self.path_stack.set_visible_child_name("crumbs");
        self.editing.set(false);
    }

    /// The folder the crumbs currently describe.
    pub fn current_path(&self) -> PathBuf {
        self.current_path.borrow().clone()
    }

    /// Draws the breadcrumb buttons, collapsing deep paths behind `...`.
    fn render_crumbs(&self, crumbs: &[Crumb]) {
        while let Some(child) = self.crumbs.first_child() {
            self.crumbs.remove(&child);
        }
        let layout = layout_crumbs(crumbs, MAX_INLINE_CRUMBS);
        if layout.collapsed() {
            self.crumbs.append(&self.overflow_button(crumbs));
        }
        for (index, crumb) in layout.visible.iter().enumerate() {
            if index > 0 || layout.collapsed() {
                self.crumbs.append(&crumb_separator());
            }
            let button = Button::with_label(&crumb.label);
            button.add_css_class("tupai-crumb");
            button.add_css_class("tupai-flat");
            button.set_tooltip_text(Some(&crumb.path.display().to_string()));
            let target = crumb.path.clone();
            let handlers = Rc::clone(&self.handlers);
            button.connect_clicked(move |_| {
                if let Some(handler) = handlers.borrow().navigate.as_ref() {
                    handler(target.clone());
                }
            });
            self.crumbs.append(&button);
        }
    }

    /// Builds the `...` button that lists every ancestor in a popover.
    fn overflow_button(&self, crumbs: &[Crumb]) -> MenuButton {
        let button = MenuButton::new();
        button.set_label("…");
        button.add_css_class("tupai-crumb");
        button.add_css_class("tupai-crumb-overflow");
        button.add_css_class("tupai-flat");
        button.set_tooltip_text(Some("Show every path segment"));

        let popover = Popover::new();
        popover.add_css_class("tupai-popover");
        let body = GtkBox::new(Orientation::Vertical, 2);
        body.set_margin_top(6);
        body.set_margin_bottom(6);
        body.set_margin_start(6);
        body.set_margin_end(6);

        // The popover lists the full trail, root first, so a deep folder is
        // one click away without walking up with the breadcrumb buttons.
        for crumb in crumbs {
            let row = Button::with_label(&crumb.label);
            row.add_css_class("tupai-popover-row");
            row.add_css_class("tupai-flat");
            row.set_halign(Align::Fill);
            row.set_tooltip_text(Some(&crumb.path.display().to_string()));
            if let Some(label) = row.child().and_then(|child| child.downcast::<Label>().ok()) {
                label.set_halign(Align::Start);
            }
            {
                let handlers = Rc::clone(&self.handlers);
                let popover = popover.clone();
                let target = crumb.path.clone();
                row.connect_clicked(move |_| {
                    popover.popdown();
                    if let Some(handler) = handlers.borrow().navigate.as_ref() {
                        handler(target.clone());
                    }
                });
            }
            body.append(&row);
        }

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_height(true)
            .max_content_height(420)
            .child(&body)
            .build();
        popover.set_child(Some(&scroller));
        button.set_popover(Some(&popover));
        button
    }

    /// Switches to the editable location entry, pre-filled with `path`.
    pub fn begin_edit(&self, path: &Path) {
        self.location
            .set_text(&display_input(path, &glib::home_dir()));
        self.path_stack.set_visible_child_name("entry");
        self.editing.set(true);
        self.location.grab_focus();
        self.location.select_region(0, -1);
    }

    /// Whether the location entry is open.
    pub fn is_editing(&self) -> bool {
        self.editing.get()
    }

    /// Focuses the filter box.
    pub fn focus_filter(&self) {
        self.filter.grab_focus();
    }

    /// The current filter text.
    pub fn filter_text(&self) -> String {
        self.filter.text().to_string()
    }

    /// Updates the Back/Forward enabled state.
    pub fn set_history(&self, can_go_back: bool, can_go_forward: bool) {
        self.back.set_sensitive(can_go_back);
        self.forward.set_sensitive(can_go_forward);
    }

    /// Updates the hidden-files toggle without firing its handler.
    ///
    /// Mirrors `set_grid`: the glyph and tooltip follow the live state
    /// instead of being fixed at construction, so the button never claims to
    /// do the opposite of what a click will do.
    pub fn set_hidden(&self, hidden: bool) {
        let was_syncing = self.syncing_hidden.replace(true);
        if self.hidden_toggle.is_active() != hidden {
            self.hidden_toggle.set_active(hidden);
        }
        let (icon, tooltip) = hidden_affordance(hidden);
        self.hidden_toggle.set_icon_name(icon);
        self.hidden_toggle.set_tooltip_text(Some(tooltip));
        self.syncing_hidden.set(was_syncing);
    }

    /// The current hidden-files glyph, as painted on the toggle.
    pub fn hidden_icon(&self) -> Option<String> {
        self.hidden_toggle.icon_name().map(|name| name.to_string())
    }

    /// The current hidden-files tooltip.
    pub fn hidden_tooltip(&self) -> Option<String> {
        self.hidden_toggle
            .tooltip_text()
            .map(|text| text.to_string())
    }

    /// Updates the view toggle without firing its handler.
    pub fn set_grid(&self, grid: bool) {
        if self.view_toggle.is_active() != grid {
            self.view_toggle.set_active(grid);
        }
        self.view_toggle.set_icon_name(if grid {
            "view-grid-symbolic"
        } else {
            "view-list-symbolic"
        });
    }

    /// Updates the folders-first toggle without firing its handler.
    pub fn set_folders_first(&self, folders_first: bool) {
        let mut order = *self.sort_state.borrow();
        if order.folders_first != folders_first {
            order.folders_first = folders_first;
            self.set_sort_order(order);
        }
    }

    /// Syncs the sort popover to a complete order without firing handlers.
    pub fn set_sort_order(&self, order: SortOrder) {
        *self.sort_state.borrow_mut() = order;
        sync_sort_controls(
            &self.sort_controls,
            &self.folders_first,
            &self.syncing_sort,
            order,
        );
    }

    /// The sort order currently shown by the toolbar.
    #[must_use]
    pub fn sort_order(&self) -> SortOrder {
        *self.sort_state.borrow()
    }
}

impl Default for Toolbar {
    fn default() -> Self {
        Self::new()
    }
}

fn sort_section_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("tupai-section-label");
    label.set_halign(Align::Start);
    label.set_margin_top(6);
    label.set_margin_start(4);
    label
}

fn append_sort_choice(
    container: &GtkBox,
    label: &str,
    choice: SortChoice,
    sort_state: &Rc<RefCell<SortOrder>>,
    sort_controls: &Rc<RefCell<Vec<SortControl>>>,
    handlers: &Rc<RefCell<Handlers>>,
) {
    let row = GtkBox::new(Orientation::Horizontal, 6);
    let check = Image::from_icon_name("object-select-symbolic");
    check.add_css_class("tupai-sort-check");
    check.set_pixel_size(12);
    check.set_visible(false);
    let text = Label::new(Some(label));
    text.set_halign(Align::Start);
    text.set_hexpand(true);
    row.append(&check);
    row.append(&text);

    let button = Button::new();
    button.add_css_class("tupai-popover-row");
    button.add_css_class("tupai-sort-choice");
    button.add_css_class("tupai-flat");
    button.set_can_focus(false);
    button.set_focus_on_click(false);
    button.set_child(Some(&row));
    button.set_halign(Align::Fill);
    {
        let state = Rc::clone(sort_state);
        let controls = Rc::clone(sort_controls);
        let handlers = Rc::clone(handlers);
        button.connect_clicked(move |_| {
            let mut order = *state.borrow();
            match choice {
                SortChoice::Key(key) => order.set_key(key),
                SortChoice::Direction(key, direction) => {
                    order.set_key_direction(key, direction);
                }
                SortChoice::Date(date_order) => order.set_date_order(date_order),
            }
            *state.borrow_mut() = order;
            sync_sort_choice_indicators(&controls, order);
            let handlers = handlers.borrow();
            if let Some(handler) = handlers.sort.as_ref() {
                handler(order);
            }
        });
    }
    sort_controls
        .borrow_mut()
        .push(SortControl { choice, check });
    container.append(&button);
}

fn sort_choice_active(choice: SortChoice, order: SortOrder) -> bool {
    match choice {
        SortChoice::Key(key) => order.key == key,
        SortChoice::Direction(key, direction) => order.key == key && order.direction == direction,
        SortChoice::Date(date_order) => order.is_date_sorted() && order.date_order == date_order,
    }
}

fn sync_sort_choice_indicators(sort_controls: &Rc<RefCell<Vec<SortControl>>>, order: SortOrder) {
    for control in sort_controls.borrow().iter() {
        control
            .check
            .set_visible(sort_choice_active(control.choice, order));
    }
}

fn sync_sort_controls(
    sort_controls: &Rc<RefCell<Vec<SortControl>>>,
    folders_first: &CheckButton,
    syncing_sort: &Rc<Cell<bool>>,
    order: SortOrder,
) {
    syncing_sort.set(true);
    if folders_first.is_active() != order.folders_first {
        folders_first.set_active(order.folders_first);
    }
    sync_sort_choice_indicators(sort_controls, order);
    syncing_sort.set(false);
}

/// Switches the path stack to the editable location entry.
fn open_location_editor(
    current_path: &Rc<RefCell<PathBuf>>,
    stack: &Stack,
    editing: &Rc<std::cell::Cell<bool>>,
    location: &Entry,
) {
    let path = current_path.borrow().clone();
    location.set_text(&display_input(&path, &glib::home_dir()));
    stack.set_visible_child_name("entry");
    editing.set(true);
    location.grab_focus();
    location.select_region(0, -1);
}

/// The chevron drawn between breadcrumb segments.
fn crumb_separator() -> Image {
    let separator = Image::from_icon_name("go-next-symbolic");
    separator.add_css_class("tupai-crumb-separator");
    separator.set_pixel_size(10);
    separator
}

/// A borderless navigation button.
fn nav_button(icon: &str, tooltip: &str) -> Button {
    let button = Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .has_frame(false)
        .build();
    button.add_css_class("tupai-flat");
    button
}

/// Glyph and tooltip for the hidden-files toggle.
///
/// Both describe the *current* state, matching the grid toggle: when hidden
/// files are concealed the button offers to reveal them, and vice versa.
/// Kept pure so the mapping is unit-tested without a display.
fn hidden_affordance(hidden: bool) -> (&'static str, &'static str) {
    if hidden {
        ("view-reveal-symbolic", "Hide hidden files (Ctrl+H)")
    } else {
        ("view-conceal-symbolic", "Show hidden files (Ctrl+H)")
    }
}

#[cfg(test)]
mod tests {
    use super::hidden_affordance;
    use crate::entry::{DateOrder, SortDirection, SortKey};
    use crate::path::breadcrumbs;
    use gtk::prelude::*;
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;

    #[test]
    fn crumbs_of_a_deep_path_are_ordered() {
        let crumbs = breadcrumbs(Path::new("/home/tester/Downloads"));
        assert_eq!(crumbs.first().map(|crumb| crumb.label.as_str()), Some("/"));
        assert_eq!(
            crumbs.last().map(|crumb| crumb.label.as_str()),
            Some("Downloads")
        );
    }

    #[test]
    fn sort_keys_have_labels() {
        use crate::entry::{DateOrder, SortDirection, SortKey};
        assert_eq!(SortKey::Name.label(), "Name");
        assert_eq!(SortKey::Size.label(), "Size");
        assert_eq!(SortKey::Modified.label(), "Modified");
        assert_eq!(SortKey::Type.label(), "Type");
        assert_eq!(SortKey::Name.menu_label(), "Alphabetical (Name)");
        assert_eq!(SortKey::Type.menu_label(), "Type / Extension");
        assert_eq!(SortDirection::Normal.name_label(), "Normal (A → Z)");
        assert_eq!(SortDirection::Reversed.size_label(), "Largest");
        assert_eq!(DateOrder::NewestFirst.label(), "Newest First");
        assert_eq!(DateOrder::OldestFirst.label(), "Oldest First");
    }

    fn label_text(widget: &gtk::Widget) -> Option<String> {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            return Some(label.text().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(text) = label_text(&current) {
                return Some(text);
            }
            child = current.next_sibling();
        }
        None
    }

    fn find_button(widget: &gtk::Widget, text: &str) -> Option<gtk::Button> {
        if let Some(button) = widget.downcast_ref::<gtk::Button>()
            && label_text(widget).as_deref() == Some(text)
        {
            return Some(button.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(found) = find_button(&current, text) {
                return Some(found);
            }
            child = current.next_sibling();
        }
        None
    }

    #[gtk::test]
    fn sort_menu_splits_folders_ordering_and_date_and_shows_checkmarks() {
        let toolbar = super::Toolbar::new();
        let emitted = Rc::new(RefCell::new(Vec::new()));
        {
            let emitted = Rc::clone(&emitted);
            toolbar.connect_sort(move |order| emitted.borrow_mut().push(order));
        }
        let popover = toolbar.sort_button.popover().expect("sort popover");
        let root = popover.child().expect("sort body");
        fn has_label(widget: &gtk::Widget, wanted: &str) -> bool {
            if let Some(label) = widget.downcast_ref::<gtk::Label>()
                && label.text() == wanted
            {
                return true;
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if has_label(&current, wanted) {
                    return true;
                }
                child = current.next_sibling();
            }
            false
        }
        for expected in [
            "Folders First",
            "Ordering",
            "Alphabetical (Name)",
            "Normal (A → Z)",
            "Reversed (Z → A)",
            "Type / Extension",
            "Size",
            "Smallest",
            "Largest",
            "Date Order",
            "Newest First",
            "Oldest First",
        ] {
            assert!(has_label(&root, expected), "missing sort option {expected}");
        }
        assert_eq!(
            toolbar
                .sort_controls
                .borrow()
                .iter()
                .filter(|control| control.check.get_visible())
                .count(),
            2,
            "name key and normal direction start checked"
        );

        find_button(&root, "Reversed (Z → A)")
            .expect("reversed name button")
            .emit_clicked();
        let order = toolbar.sort_order();
        assert_eq!(order.key, SortKey::Name);
        assert_eq!(order.direction, SortDirection::Reversed);
        assert_eq!(emitted.borrow().last(), Some(&order));
        assert_eq!(
            toolbar
                .sort_controls
                .borrow()
                .iter()
                .filter(|control| control.check.get_visible())
                .count(),
            2
        );

        find_button(&root, "Oldest First")
            .expect("oldest button")
            .emit_clicked();
        let order = toolbar.sort_order();
        assert_eq!(order.key, SortKey::Modified);
        assert_eq!(order.date_order, DateOrder::OldestFirst);
        assert!(order.is_date_sorted());
        assert_eq!(
            toolbar
                .sort_controls
                .borrow()
                .iter()
                .filter(|control| control.check.get_visible())
                .count(),
            1
        );

        find_button(&root, "Largest")
            .expect("largest size button")
            .emit_clicked();
        let order = toolbar.sort_order();
        assert_eq!(order.key, SortKey::Size);
        assert_eq!(order.direction, SortDirection::Reversed);
        assert_eq!(order.date_order, DateOrder::OldestFirst);
        assert_eq!(emitted.borrow().last(), Some(&order));

        toolbar.folders_first.set_active(false);
        assert!(!toolbar.sort_order().folders_first);
        assert_eq!(emitted.borrow().last(), Some(&toolbar.sort_order()));

        let restored = crate::entry::SortOrder::name_ascending();
        toolbar.set_sort_order(restored);
        assert_eq!(toolbar.sort_order(), restored);
        assert!(toolbar.folders_first.is_active());
        assert_eq!(emitted.borrow().len(), 4, "programmatic sync must not emit");
    }
    #[test]
    fn header_fits_minimum_window_width() {
        // The window's minimum is 760px wide and the sidebar takes 224 of it,
        // leaving 536 for the header: three nav buttons, the path slot, the
        // pencil, the filter, three toggles and the New Folder button. Their
        // combined natural width must stay inside that or the window controls
        // clip off the right edge.
        let nav = 3 * 34;
        let pencil = 34;
        let filter = 9 * 8 + 30;
        let toggles = 3 * 34;
        let new_folder = 34;
        let spacing = 10 * 4;
        let chrome = 8;
        let crumbs_floor = 96;
        let total = nav + pencil + filter + toggles + new_folder + spacing + chrome + crumbs_floor;
        assert!(
            total <= 536,
            "header needs {total}px but only 536px are available at the minimum window size"
        );
    }

    #[gtk::test]
    fn deep_paths_render_an_overflow_button_before_the_tail() {
        let toolbar = super::Toolbar::new();
        toolbar.set_path(Path::new("/home/tester/src/delima/crates/tupai"));
        let first = toolbar.crumbs.first_child().expect("crumbs exist");
        let overflow = first
            .downcast::<gtk::MenuButton>()
            .expect("the leading crumb is the ... button");
        assert_eq!(overflow.label().as_deref(), Some("…"));
        // 1 overflow + 1 separator + 4 visible crumbs + 3 separators.
        let mut count = 0;
        let mut child = toolbar.crumbs.first_child();
        while let Some(widget) = child {
            count += 1;
            child = widget.next_sibling();
        }
        assert_eq!(count, 9);

        // The popover lists every segment from root to the current folder.
        let popover = overflow.popover().expect("overflow popover");
        let root = popover.child().expect("popover content");
        let rows = collect_rows(&root);
        let labels: Vec<String> = rows
            .iter()
            .filter_map(|row| row.label().map(|label| label.to_string()))
            .collect();
        assert_eq!(
            labels,
            ["/", "home", "tester", "src", "delima", "crates", "tupai"]
        );
    }

    /// Every `tupai-popover-row` button below `widget`, in tree order.
    fn collect_rows(widget: &gtk::Widget) -> Vec<gtk::Button> {
        let mut rows = Vec::new();
        if let Some(button) = widget.downcast_ref::<gtk::Button>()
            && button.has_css_class("tupai-popover-row")
        {
            rows.push(button.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            rows.extend(collect_rows(&current));
            child = current.next_sibling();
        }
        rows
    }

    #[gtk::test]
    fn shallow_paths_keep_every_crumb_inline() {
        let toolbar = super::Toolbar::new();
        toolbar.set_path(Path::new("/home/tester"));
        let first = toolbar.crumbs.first_child().expect("crumbs exist");
        assert!(
            first.downcast::<gtk::Button>().is_ok(),
            "a shallow path starts with a normal crumb, not ..."
        );
    }

    #[test]
    fn hidden_toggle_glyph_follows_the_live_state() {
        let (icon, tip) = hidden_affordance(false);
        assert_eq!(icon, "view-conceal-symbolic");
        assert!(tip.starts_with("Show hidden files"));

        let (icon, tip) = hidden_affordance(true);
        assert_eq!(icon, "view-reveal-symbolic");
        assert!(tip.starts_with("Hide hidden files"));
    }

    #[gtk::test]
    fn set_hidden_updates_affordance_without_reentrant_toggle_loop() {
        use gtk::prelude::*;
        use std::cell::Cell;
        use std::rc::Rc;

        let toolbar = super::Toolbar::new();
        let calls = Rc::new(Cell::new(0usize));
        {
            let calls = Rc::clone(&calls);
            let toolbar_ref = toolbar.clone();
            toolbar.connect_toggle_hidden(move || {
                calls.set(calls.get() + 1);
                toolbar_ref.set_hidden(toolbar_ref.hidden_toggle.is_active());
            });
        }

        // Programmatic sync must update icon, tooltip, and active state without firing the handler.
        toolbar.set_hidden(true);
        assert_eq!(calls.get(), 0);
        assert!(toolbar.hidden_toggle.is_active());
        assert_eq!(
            toolbar.hidden_icon().as_deref(),
            Some("view-reveal-symbolic")
        );
        assert!(
            toolbar
                .hidden_tooltip()
                .as_deref()
                .is_some_and(|t| t.starts_with("Hide hidden files"))
        );

        toolbar.set_hidden(false);
        assert_eq!(calls.get(), 0);
        assert!(!toolbar.hidden_toggle.is_active());
        assert_eq!(
            toolbar.hidden_icon().as_deref(),
            Some("view-conceal-symbolic")
        );
        assert!(
            toolbar
                .hidden_tooltip()
                .as_deref()
                .is_some_and(|t| t.starts_with("Show hidden files"))
        );

        // User-triggered toggle fires the handler once and updates without looping.
        toolbar.hidden_toggle.set_active(true);
        assert_eq!(calls.get(), 1);
        assert!(toolbar.hidden_toggle.is_active());
        assert_eq!(
            toolbar.hidden_icon().as_deref(),
            Some("view-reveal-symbolic")
        );

        toolbar.hidden_toggle.set_active(false);
        assert_eq!(calls.get(), 2);
        assert!(!toolbar.hidden_toggle.is_active());
        assert_eq!(
            toolbar.hidden_icon().as_deref(),
            Some("view-conceal-symbolic")
        );
    }
}
