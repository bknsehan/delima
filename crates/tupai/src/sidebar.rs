//! Sidebar navigation list with optional glass chrome.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::glib::{self, clone::Downgrade};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, PolicyType, ScrolledWindow,
    WindowHandle,
};

use crate::headerbar::{GLASS_CLASS, set_class};

const SELECTED_CLASS: &str = "tupai-selected";

struct ItemState {
    activated: RefCell<Option<Rc<dyn Fn()>>>,
}

/// Vertical navigation column: brand, nav items and a footer slot.
#[derive(Clone)]
pub struct TupaiSidebar {
    root: GtkBox,
    nav: GtkBox,
    nav_scroller: ScrolledWindow,
    footer: GtkBox,
    body: GtkBox,
    spacer: GtkBox,
    /// Drag surface around the empty spacer, so the blank upper part of the
    /// sidebar moves the window like a titlebar.
    empty_handle: WindowHandle,
    items: Rc<RefCell<Vec<glib::WeakRef<Button>>>>,
    glass: Rc<std::cell::Cell<bool>>,
}

/// A single sidebar row.
#[derive(Clone)]
pub struct SidebarItem {
    button: Button,
    state: Rc<ItemState>,
    items: Rc<RefCell<Vec<glib::WeakRef<Button>>>>,
}

impl TupaiSidebar {
    /// Builds an empty sidebar at its default 224px width.
    pub fn new() -> Self {
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("tupai-sidebar");
        root.add_css_class(GLASS_CLASS);
        // Fixed column: the rows inside expand horizontally, and without this
        // their `hexpand` would propagate up and stretch the sidebar across the
        // window as soon as it is maximized or tiled.
        root.set_hexpand(false);
        root.set_size_request(224, -1);

        let nav = GtkBox::new(Orientation::Vertical, 2);
        // An empty nav still reserves its 2px box spacing, which reads as dead
        // space between the brand and a full-height body. It is revealed the
        // moment a heading or row is appended.
        nav.set_visible(false);
        // Sidebars with many rows must scroll inside the available column
        // height instead of inflating the toplevel's minimum height past the
        // work area (which pushed a maximized Settings window under the panel).
        let nav_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            // Propagate the rows' natural height but keep the minimum at 0:
            // a 720p work area must be able to shrink the sidebar and let the
            // list scroll instead of raising the toplevel minimum height.
            .propagate_natural_height(true)
            .min_content_height(0)
            .build();
        nav_scroller.set_child(Some(&nav));
        nav_scroller.set_visible(false);
        let footer = GtkBox::new(Orientation::Vertical, 4);
        footer.set_margin_top(8);

        // The spacer only pushes the footer down while the body is empty. Once
        // an application installs its own full-height content the body takes
        // the expansion instead, so there is no dead gap between a heading and
        // the rows beneath it.
        let spacer = GtkBox::new(Orientation::Vertical, 0);
        spacer.set_vexpand(true);
        let empty_handle = WindowHandle::new();
        empty_handle.set_vexpand(true);
        empty_handle.set_child(Some(&spacer));
        let body = GtkBox::new(Orientation::Vertical, 0);
        body.set_vexpand(false);

        root.append(&nav_scroller);
        root.append(&empty_handle);
        root.append(&body);
        root.append(&footer);

        Self {
            root,
            nav,
            nav_scroller,
            footer,
            body,
            spacer,
            empty_handle,
            items: Rc::new(RefCell::new(Vec::new())),
            glass: Rc::new(std::cell::Cell::new(true)),
        }
    }

    /// Adds a brand block at the top of the sidebar.
    ///
    /// The band is wrapped in a [`WindowHandle`] so pressing and dragging its
    /// non-interactive surface moves the toplevel, like a titlebar. Buttons,
    /// search entries, rows and scrollers stay outside the handle.
    pub fn add_brand(&self, title: &str, subtitle: &str) {
        let brand = GtkBox::new(Orientation::Vertical, 1);
        brand.add_css_class("tupai-sidebar-brand");
        brand.set_margin_start(10);
        brand.set_margin_end(10);
        brand.set_margin_bottom(2);
        brand.set_valign(Align::Center);

        let title_label = Label::new(Some(title));
        title_label.add_css_class("tupai-brand-title");
        title_label.set_halign(Align::Start);
        let subtitle_label = Label::new(Some(subtitle));
        subtitle_label.add_css_class("tupai-brand-subtitle");
        subtitle_label.set_halign(Align::Start);

        brand.append(&title_label);
        brand.append(&subtitle_label);
        let handle = WindowHandle::new();
        handle.set_hexpand(true);
        handle.set_child(Some(&brand));
        self.root.prepend(&handle);
    }

    /// Adds a small section heading.
    pub fn add_heading(&self, text: &str) {
        let label = Label::new(Some(text));
        label.add_css_class("tupai-sidebar-heading");
        label.set_halign(Align::Start);
        self.nav.append(&label);
        self.nav.set_visible(true);
        self.nav_scroller.set_visible(true);
        self.sync_layout();
    }

    /// Adds a navigation row and returns a handle for its callback/selection.
    pub fn add_item(&self, icon_name: &str, label: &str) -> SidebarItem {
        let content = GtkBox::new(Orientation::Horizontal, 8);
        content.append(&Image::from_icon_name(icon_name));
        let text = Label::new(Some(label));
        text.set_halign(Align::Start);
        content.append(&text);

        let button = Button::new();
        button.add_css_class("tupai-sidebar-item");
        button.set_child(Some(&content));
        button.set_hexpand(true);
        self.nav.append(&button);
        self.nav.set_visible(true);
        self.nav_scroller.set_visible(true);
        self.sync_layout();
        self.items.borrow_mut().push(Downgrade::downgrade(&button));

        let state = Rc::new(ItemState {
            activated: RefCell::new(None),
        });
        {
            let items = self.items.clone();
            let state = state.clone();
            button.connect_clicked(move |button| {
                let siblings: Vec<Button> = items
                    .borrow()
                    .iter()
                    .filter_map(|button| button.upgrade())
                    .collect();
                for sibling in siblings {
                    sibling.remove_css_class(SELECTED_CLASS);
                }
                button.add_css_class(SELECTED_CLASS);
                // Clone the callback out of the cell before calling it: a
                // handler that re-registers `connect_activated` must not hit a
                // live `RefCell` borrow.
                let callback = state.activated.borrow().clone();
                if let Some(callback) = callback {
                    callback();
                }
            });
        }

        SidebarItem {
            button,
            state,
            items: self.items.clone(),
        }
    }

    pub(crate) fn remove_item(&self, item: &SidebarItem) {
        self.nav.remove(item.widget());
        self.items.borrow_mut().retain(|button| {
            button
                .upgrade()
                .is_some_and(|button| &button != item.widget())
        });
        // Removing the last row must also withdraw the scroller, otherwise an
        // empty nav keeps reserving 2px of spacing above the body/footer.
        if self.nav.first_child().is_none() {
            self.nav.set_visible(false);
            self.nav_scroller.set_visible(false);
        }
        self.sync_layout();
    }

    /// Appends a widget to the footer area pinned to the bottom.
    pub fn add_footer(&self, widget: &impl IsA<gtk::Widget>) {
        self.footer.append(widget);
    }

    /// Installs a full-height content widget between the nav items and footer.
    ///
    /// The widget expands to fill the remaining column height, and the spacer
    /// that otherwise pins the footer to the bottom is withdrawn so the content
    /// sits directly under the brand and nav rows instead of leaving a gap.
    pub fn set_body(&self, widget: &impl IsA<gtk::Widget>) {
        while let Some(child) = self.body.first_child() {
            self.body.remove(&child);
        }
        widget.as_ref().set_vexpand(true);
        self.body.append(widget);
        self.body.set_vexpand(true);
        // The spacer exists only to pin the footer down while no body is
        // installed. It is held as a field rather than looked up by scanning
        // `first_child()`, which matched the brand block and left the real
        // spacer expanding — the source of the dead gap above "Places".
        self.spacer.set_vexpand(false);
        self.spacer.set_visible(false);
        self.empty_handle.set_vexpand(false);
        self.empty_handle.set_visible(false);
        self.nav_scroller.set_vexpand(false);
    }

    /// Keeps the nav scroller and the empty drag spacer from fighting for the
    /// column's spare vertical space.
    ///
    /// Without a body, the navigation list itself takes the available height
    /// above the footer (so it only scrolls when its rows really exceed the
    /// window); with a body installed the body expands instead.
    fn sync_layout(&self) {
        let has_body = self.body.first_child().is_some();
        let has_nav = self.nav.is_visible();
        if has_body {
            self.nav_scroller.set_vexpand(false);
            self.empty_handle.set_vexpand(false);
            self.empty_handle.set_visible(false);
        } else if has_nav {
            self.nav_scroller.set_vexpand(true);
            self.empty_handle.set_vexpand(false);
            self.empty_handle.set_visible(false);
        } else {
            self.nav_scroller.set_vexpand(false);
            self.empty_handle.set_vexpand(true);
            self.empty_handle.set_visible(true);
        }
    }

    /// The spacer that pins the footer down while no body is installed.
    pub fn spacer(&self) -> &GtkBox {
        &self.spacer
    }

    /// The sidebar container.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Toggles the [`GLASS_CLASS`] chrome treatment.
    pub fn set_glass(&self, enabled: bool) {
        if self.glass.replace(enabled) == enabled {
            return;
        }
        set_class(&self.root, GLASS_CLASS, enabled);
    }

    /// Whether the glass chrome treatment is on.
    #[must_use]
    pub fn glass(&self) -> bool {
        self.glass.get()
    }
}

impl Default for TupaiSidebar {
    fn default() -> Self {
        Self::new()
    }
}

impl SidebarItem {
    /// The row widget.
    pub fn widget(&self) -> &Button {
        &self.button
    }

    /// Registers the action run when the row is clicked.
    pub fn connect_activated(&self, callback: impl Fn() + 'static) {
        *self.state.activated.borrow_mut() = Some(Rc::new(callback));
    }

    /// Selects this row, deselecting its siblings.
    pub fn set_selected(&self, selected: bool) {
        let siblings: Vec<Button> = self
            .items
            .borrow()
            .iter()
            .filter_map(|button| button.upgrade())
            .collect();
        if selected {
            for sibling in siblings {
                sibling.remove_css_class(SELECTED_CLASS);
            }
        }
        set_class(&self.button, SELECTED_CLASS, selected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A short sidebar with a flexible body keeps the body directly under the
    /// nav rows; the scroller must not steal expansion from the body (Notes).
    #[gtk::test]
    fn short_sidebar_keeps_body_under_nav() {
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("Notes", "DELIMA");
        sidebar.add_heading("New");
        sidebar.add_item("document-new-symbolic", "New Note");
        sidebar.add_item("text-x-generic-symbolic", "New Markdown");
        let body = GtkBox::new(Orientation::Vertical, 0);
        sidebar.set_body(&body);
        let footer = Label::new(Some("footer"));
        sidebar.add_footer(&footer);

        let root = sidebar.widget().clone();
        root.allocate(224, 500, -1, None);
        let nav_bounds = sidebar
            .nav_scroller
            .compute_bounds(&root)
            .expect("nav allocated");
        let body_bounds = body.compute_bounds(&root).expect("body allocated");
        let nav_bottom = f64::from(nav_bounds.y()) + f64::from(nav_bounds.height());
        assert!(
            (f64::from(body_bounds.y()) - nav_bottom).abs() <= 0.5,
            "body starts at {} but nav ends at {nav_bottom}; scroller stole the gap",
            body_bounds.y()
        );
        let footer_bounds = footer.compute_bounds(&root).expect("footer allocated");
        assert!(
            f64::from(footer_bounds.y()) + f64::from(footer_bounds.height()) <= 500.5,
            "footer must stay inside the sidebar"
        );
    }

    /// A short sidebar without a body lets the nav list take the available
    /// column height while the footer stays pinned to the bottom (Settings
    /// with few rows, showcase). No body means no wasted blank space under
    /// the rows.
    #[gtk::test]
    fn short_sidebar_nav_fills_available_height_and_pins_footer() {
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("Showcase", "DELIMA");
        sidebar.add_heading("Navigate");
        sidebar.add_item("view-grid-symbolic", "Overview");
        sidebar.add_item("applications-system-symbolic", "Controls");
        let footer = Label::new(Some("footer"));
        sidebar.add_footer(&footer);

        let root = sidebar.widget().clone();
        root.allocate(224, 500, -1, None);
        let natural = sidebar.nav_scroller.measure(Orientation::Vertical, 224).1;
        let nav_bounds = sidebar
            .nav_scroller
            .compute_bounds(&root)
            .expect("nav allocated");
        assert!(
            f64::from(nav_bounds.height()) > f64::from(natural) + 100.0,
            "nav scroller height {} should absorb the free column height (natural {natural})",
            nav_bounds.height()
        );
        let footer_bounds = footer.compute_bounds(&root).expect("footer allocated");
        let footer_bottom = f64::from(footer_bounds.y()) + f64::from(footer_bounds.height());
        assert!(
            footer_bottom <= 500.5 && footer_bottom >= 470.0,
            "footer sits at {footer_bottom}, not near the bottom"
        );
    }

    /// Many rows must stay scrollable instead of raising the window minimum
    /// height; a 720p work area minus the 46px Large panel leaves 674px.
    #[gtk::test]
    fn many_items_fit_a_720p_work_area() {
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("Settings", "Preferences");
        for group in 0..4 {
            sidebar.add_heading("Group");
            for item in 0..3 {
                sidebar.add_item("emblem-system-symbolic", &format!("{group}-{item}"));
            }
        }
        let (min_height, _, _, _) = sidebar.widget().measure(Orientation::Vertical, -1);
        assert!(
            min_height <= 720 - 46,
            "sidebar minimum height {min_height} must fit a 720p work area with the largest panel"
        );
    }

    /// A sidebar taller than the work area scrolls while keeping its footer
    /// inside the allocated column.
    #[gtk::test]
    fn tall_sidebar_scrolls_and_keeps_footer_inside() {
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("Settings", "Preferences");
        for group in 0..8 {
            sidebar.add_heading("Group");
            for item in 0..4 {
                sidebar.add_item("emblem-system-symbolic", &format!("{group}-{item}"));
            }
        }
        let footer = Label::new(Some("footer"));
        sidebar.add_footer(&footer);
        let root = sidebar.widget().clone();
        let natural = sidebar.nav_scroller.measure(Orientation::Vertical, 224).1;
        assert!(
            natural > 674,
            "long list should have a natural height above the work area, got {natural}"
        );
        root.allocate(224, 674, -1, None);
        let nav_bounds = sidebar
            .nav_scroller
            .compute_bounds(&root)
            .expect("nav allocated");
        assert!(
            nav_bounds.height() > 480.0 && nav_bounds.height() < 674.0,
            "scroller should use the available height and scroll, got {}",
            nav_bounds.height()
        );
        let footer_bounds = footer.compute_bounds(&root).expect("footer allocated");
        assert!(
            f64::from(footer_bounds.y()) + f64::from(footer_bounds.height()) <= 674.5,
            "footer must not be pushed below the column"
        );
    }

    /// `set_body` must withdraw the spacer, or the body sits under a dead gap.
    #[gtk::test]
    fn set_body_hides_the_spacer() {
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("File Manager", "Browse");

        // Before a body is installed the spacer pins the footer down.
        assert!(sidebar.spacer().is_visible());
        assert!(sidebar.spacer().vexpands());

        let body = GtkBox::new(Orientation::Vertical, 0);
        sidebar.set_body(&body);

        assert!(
            !sidebar.spacer().is_visible(),
            "spacer must be hidden once a body is installed"
        );
        assert!(
            !sidebar.spacer().vexpands(),
            "spacer must not expand once a body is installed"
        );
        assert!(
            !sidebar.spacer().parent().expect("spacer handle").is_visible(),
            "the spacer drag handle must be withdrawn with the spacer"
        );
        // The body is nested in the sidebar's body slot, which is inside root.
        let parent = body.parent().expect("the body must be parented");
        assert!(
            parent.is_ancestor(sidebar.widget()),
            "the body must live inside the sidebar column"
        );
    }

    /// An empty nav reserves box spacing between the brand and a full-height
    /// body, which reads as a dead gap above "Places". It must stay hidden
    /// until it actually holds something.
    #[gtk::test]
    fn nav_is_hidden_until_it_holds_content() {
        let sidebar = TupaiSidebar::new();
        assert!(
            !sidebar.nav.is_visible(),
            "an empty nav must not reserve space"
        );
        sidebar.add_heading("Places");
        assert!(sidebar.nav.is_visible(), "a heading reveals the nav column");
    }

    /// The body must take the expansion while the nav stays collapsed, so a
    /// `PlacesSidebar` sits directly under the brand.
    #[gtk::test]
    fn body_without_nav_leaves_no_spacer_gap() {
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("File Manager", "Browse");
        let body = GtkBox::new(Orientation::Vertical, 0);
        sidebar.set_body(&body);
        assert!(!sidebar.spacer.is_visible());
        assert!(!sidebar.spacer.vexpands());
        assert!(!sidebar.nav.is_visible());
        assert!(body.vexpands());
    }

    /// The brand block must not be mistaken for the spacer.
    ///
    /// The previous implementation found the spacer by walking `first_child()`
    /// and skipping nav/body/footer, which matched the brand box instead.
    #[gtk::test]
    fn spacer_is_not_the_brand() {
        let sidebar = TupaiSidebar::new();
        sidebar.add_brand("File Manager", "Browse");
        let body = GtkBox::new(Orientation::Vertical, 0);
        sidebar.set_body(&body);

        let handle = sidebar
            .widget()
            .first_child()
            .expect("the brand handle is prepended as the first child");
        assert!(
            handle.is::<WindowHandle>(),
            "the brand band must be a window drag handle"
        );
        let brand = handle
            .first_child()
            .expect("the brand block lives inside the handle");
        assert!(
            brand.has_css_class("tupai-sidebar-brand"),
            "the brand block keeps its style class"
        );
        assert_ne!(
            brand,
            sidebar.spacer().clone().upcast::<gtk::Widget>(),
            "the stored spacer must not be the brand block"
        );
        assert!(
            !sidebar.spacer().has_css_class("tupai-sidebar-brand"),
            "the stored spacer must not carry the brand class"
        );
    }

    /// The brand band and empty spacer are drag surfaces, while search
    /// entries, nav rows and scrollers remain outside them so they keep their
    /// own clicks, text selection and drag-and-drop.
    #[gtk::test]
    fn drag_handles_wrap_only_the_brand_and_empty_area() {
        let sidebar = TupaiSidebar::new();
        let search = gtk::SearchEntry::new();
        sidebar.widget().prepend(&search);
        sidebar.add_brand("Settings", "Preferences");
        let item = sidebar.add_item("emblem-system-symbolic", "Appearance");

        let brand_handle = sidebar
            .widget()
            .first_child()
            .expect("brand handle first")
            .downcast::<WindowHandle>()
            .expect("brand band is a WindowHandle");
        assert!(brand_handle.first_child().is_some());
        let search_widget: gtk::Widget = search.clone().upcast();
        assert!(
            !brand_handle.is_ancestor(&search_widget),
            "the search entry must stay interactive, outside the drag handle"
        );
        let item_widget: gtk::Widget = item.widget().clone().upcast();
        assert!(
            !brand_handle.is_ancestor(&item_widget),
            "nav rows must stay outside the drag handle"
        );
        let spacer_widget: gtk::Widget = sidebar.spacer().clone().upcast();
        assert!(
            !brand_handle.is_ancestor(&spacer_widget),
            "the empty-area handle must be distinct from the brand handle"
        );
        let spacer_parent = sidebar
            .spacer()
            .parent()
            .expect("spacer has a parent")
            .downcast::<WindowHandle>()
            .expect("empty spacer is wrapped in a WindowHandle");
        assert!(
            !spacer_parent.is_ancestor(&search_widget)
                && !spacer_parent.is_ancestor(&item_widget),
            "the empty-area handle must not wrap interactive controls"
        );
    }

    /// A Settings-like sidebar (search entry + brand + many rows, no body)
    /// inside a 720px column must keep the nav scroller usable instead of
    /// letting the expanding empty spacer crush it to its 58px natural minimum.
    #[gtk::test]
    fn settings_sidebar_keeps_nav_visible_in_tall_window() {
        let sidebar = TupaiSidebar::new();
        let search = gtk::SearchEntry::new();
        sidebar.widget().prepend(&search);
        sidebar.add_brand("Settings", "Preferences");
        let mut items = Vec::new();
        for group in 0..4 {
            sidebar.add_heading("Group");
            for item in 0..3 {
                items.push(
                    sidebar
                        .add_item("emblem-system-symbolic", &format!("{group}-{item}"))
                        .widget()
                        .clone(),
                );
            }
        }

        let container = GtkBox::new(Orientation::Vertical, 0);
        container.set_size_request(224, 720);
        sidebar.widget().set_vexpand(true);
        container.append(sidebar.widget());
        container.allocate(224, 720, -1, None);

        assert!(
            sidebar.nav_scroller.height() > 200,
            "nav scroller was squeezed to {}px",
            sidebar.nav_scroller.height()
        );
        for item in &items {
            assert!(
                item.height() > 0,
                "nav row must keep a non-zero allocation, got {}",
                item.height()
            );
        }
    }

    /// Removing the old 480px `max_content_height` cap lets the nav list use
    /// the full available column height on a tall Settings window, so the
    /// scrollbar only appears when the rows genuinely exceed that height.
    #[gtk::test]
    fn settings_nav_expands_past_the_old_480px_cap_without_a_body() {
        let sidebar = TupaiSidebar::new();
        let search = gtk::SearchEntry::new();
        sidebar.widget().prepend(&search);
        sidebar.add_brand("Settings", "Preferences");
        let mut count = 0;
        for group in 0..4 {
            sidebar.add_heading("Group");
            for item in 0..3 {
                sidebar.add_item("emblem-system-symbolic", &format!("{group}-{item}"));
                count += 1;
            }
        }
        assert_eq!(count, 12, "Settings fixture should have 12 rows");
        let footer = Label::new(Some("footer"));
        sidebar.add_footer(&footer);

        let container = GtkBox::new(Orientation::Vertical, 0);
        container.set_size_request(224, 800);
        sidebar.widget().set_vexpand(true);
        container.append(sidebar.widget());
        container.allocate(224, 800, -1, None);

        let nav_bounds = sidebar
            .nav_scroller
            .compute_bounds(&container)
            .expect("nav allocated");
        assert!(
            nav_bounds.height() > 480.0,
            "nav scroller was capped at {}px instead of expanding to the 800px sidebar",
            nav_bounds.height()
        );
        assert!(
            nav_bounds.height() <= 800.5,
            "nav scroller {} exceeded the sidebar height",
            nav_bounds.height()
        );
        let footer_bounds = footer.compute_bounds(&container).expect("footer allocated");
        let footer_bottom = f64::from(footer_bounds.y()) + f64::from(footer_bounds.height());
        assert!(
            footer_bottom <= 800.5 && footer_bottom >= 760.0,
            "footer sits at {footer_bottom}, not near the bottom"
        );
    }


    #[gtk::test]
    fn removing_the_last_item_hides_the_nav_scroller() {
        let sidebar = TupaiSidebar::new();
        let item = sidebar.add_item("emblem-system-symbolic", "Only");
        assert!(sidebar.nav.is_visible());
        assert!(sidebar.nav_scroller.is_visible());
        sidebar.remove_item(&item);
        assert!(
            !sidebar.nav.is_visible(),
            "an empty nav must not keep its box spacing visible"
        );
        assert!(!sidebar.nav_scroller.is_visible());
    }

    #[gtk::test]
    fn activation_can_reregister_its_own_callback() {
        let sidebar = TupaiSidebar::new();
        let item = sidebar.add_item("emblem-system-symbolic", "Row");
        let hits = Rc::new(std::cell::Cell::new(0));
        let hits_clone = hits.clone();
        let item_clone = item.clone();
        item.connect_activated(move || {
            hits_clone.set(hits_clone.get() + 1);
            // Re-entrant registration must not panic on a live `RefCell` borrow.
            item_clone.connect_activated(|| {});
        });
        item.widget().emit_clicked();
        assert_eq!(hits.get(), 1);
    }

}
