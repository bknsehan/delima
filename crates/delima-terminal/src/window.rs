//! The terminal window: Tupai chrome, tab strip, split panes and search.
//!
//! One window owns a list of [`Tab`]s; each tab owns a pane tree whose leaves
//! are [`TerminalPane`]s. The window is the only place that knows how panes map
//! to widgets, so layout changes are tree surgery plus a widget re-parent.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tupai::{TupaiDialog, TupaiSwitch, TupaiWindow, HeaderMode, ThemeManager};
use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DropDown, Entry, Grid, Label, MenuButton, Orientation, Overlay,
    Paned, PolicyType, Popover, Revealer, ScrolledWindow,
};

use crate::APP_NAME;
use crate::config::{Config, CursorShape};
use crate::layout::{Direction, Node, Orientation as SplitOrientation, PaneId, Tab};
use crate::pane::TerminalPane;
use crate::style;

/// A symbolic button shared by the header and search bar.
fn icon_button(icon: &str, tooltip: &str) -> Button {
    let button = Button::from_icon_name(icon);
    button.add_css_class("tupai-flat");
    button.add_css_class("delima-terminal-tool");
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

/// Whether a press at widget-local `(x, y)` landed on a header control.
fn press_hits_control(root: &gtk::Widget, x: f64, y: f64) -> bool {
    let Some(widget) = root.pick(x, y, gtk::PickFlags::DEFAULT) else {
        return false;
    };
    ancestor_is_header_control(widget, root)
}

/// Whether `widget` or an ancestor below `root` is a header control.
///
/// A control owns its press: moving the terminal's focus over it would steal
/// clicks from buttons, the tab strip, the search entry and the window
/// controls. The set matches Tupai's own header gesture guard, so "this press
/// is interactive" means the same thing to both.
fn ancestor_is_header_control(mut widget: gtk::Widget, root: &gtk::Widget) -> bool {
    loop {
        if widget == *root {
            return false;
        }
        if is_header_control(&widget) {
            return true;
        }
        let Some(parent) = widget.parent() else {
            return false;
        };
        widget = parent;
    }
}

fn is_header_control(widget: &gtk::Widget) -> bool {
    widget.is::<Button>()
        || widget.is::<gtk::ToggleButton>()
        || widget.is::<MenuButton>()
        || widget.is::<gtk::CheckButton>()
        || widget.is::<gtk::LinkButton>()
        || widget.is::<Entry>()
        || widget.is::<gtk::Text>()
        || widget.is::<DropDown>()
        || widget.is::<gtk::Switch>()
        || widget.is::<gtk::SpinButton>()
        || widget.is::<gtk::Scale>()
}

/// The terminal window.
#[derive(Clone)]
pub struct TerminalWindow {
    inner: Rc<Inner>,
}

struct Inner {
    window: TupaiWindow,
    theme: ThemeManager,
    tabs: RefCell<Vec<TabState>>,
    active: RefCell<usize>,
    panes: RefCell<HashMap<u64, TerminalPane>>,
    next_id: RefCell<u64>,
    stack: GtkBox,
    tabstrip: GtkBox,
    /// Persistent tab row widgets, parallel to `tabs` while the strip is built.
    tab_widgets: RefCell<Vec<TabWidget>>,
    /// Last title published to the toplevel window.
    window_title: RefCell<String>,
    /// Horizontal scroller around the tab strip.
    ///
    /// Many tabs must scroll inside the header instead of widening it, or the
    /// window controls and the `+`/split/search buttons get crowded out.
    tab_scroller: ScrolledWindow,
    search_revealer: Revealer,
    search_entry: Entry,
    search_status: Label,
    /// Header readout button that also resets zoom to the configured size.
    zoom_reset: Button,
    shell: Option<OsString>,
    config: RefCell<Config>,
    /// Explicit config file path; `None` in unit tests and headless callers,
    /// which must not touch the user's `terminal.conf`.
    config_path: Option<PathBuf>,
    /// Cursor comet state shared by every pane.
    smear_enabled: std::cell::Cell<bool>,
    /// Pending trailing title-label refresh.
    title_timeout: RefCell<Option<glib::SourceId>>,
    /// Invalidates stale title coalescing callbacks.
    title_generation: Cell<u64>,
    /// Last time title labels were refreshed from the model.
    title_last_update: Cell<Option<Instant>>,
    /// Active tab right-click menu.
    tab_popover: RefCell<Option<Popover>>,
    /// Preferences popover and its controls.
    prefs_popover: RefCell<Option<Popover>>,
    prefs_controls: RefCell<Option<PrefsControls>>,
    /// Guards programmatic preference-control updates.
    prefs_syncing: Cell<bool>,
    /// Open running-command close confirmation dialog.
    close_guard_dialog: RefCell<Option<TupaiDialog>>,
    /// Set after the user confirms closing the window, bypassing the guard.
    closing: Cell<bool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.title_generation
            .set(self.title_generation.get().wrapping_add(1));
        if let Some(id) = self.title_timeout.borrow_mut().take() {
            id.remove();
        }
        if let Some(popover) = self.tab_popover.borrow_mut().take() {
            popover.popdown();
        }
        if let Some(popover) = self.prefs_popover.borrow_mut().take() {
            popover.popdown();
        }
    }
}

#[derive(Clone)]
struct PrefsControls {
    font_entry: Entry,
    font_preset: DropDown,
    font_size: Label,
    cursor_shape: DropDown,
    cursor_blink: TupaiSwitch,
    cursor_smear: TupaiSwitch,
}

struct TabState {
    /// Stable identity of the tab (its initial pane ID).
    id: u64,
    tab: Tab,
    root: GtkBox,
    /// User-assigned title override; `None` follows the shell title.
    title_override: Option<String>,
}

impl TabState {
    fn effective_title(&self) -> String {
        self.title_override
            .clone()
            .unwrap_or_else(|| self.tab.title().to_owned())
    }
}

/// Widgets owned by one tab row in the strip.
struct TabWidget {
    tab_id: u64,
    root: GtkBox,
    dot: Label,
    label: Label,
    #[allow(dead_code)]
    close: Button,
    /// Current index in `Inner::tabs`, shared with the row's click closures.
    index: Rc<Cell<usize>>,
}

impl TerminalWindow {
    /// Builds the window and opens one tab at `cwd`.
    ///
    /// Changes are kept in memory only: callers that own a configuration file
    /// use [`Self::new_with_config_path`] so zoom persists across restarts.
    pub fn new(
        application: &impl IsA<gtk::Application>,
        theme: &ThemeManager,
        cwd: Option<PathBuf>,
        config: Config,
    ) -> Self {
        Self::new_with_config_path(application, theme, cwd, config, None)
    }

    /// Builds the window, persisting configuration changes to `config_path`.
    pub fn new_with_config_path(
        application: &impl IsA<gtk::Application>,
        theme: &ThemeManager,
        cwd: Option<PathBuf>,
        config: Config,
        config_path: Option<PathBuf>,
    ) -> Self {
        Self::new_with_options(
            application,
            theme,
            cwd,
            config,
            config_path,
            std::env::var_os("SHELL"),
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_shell_for_test(
        application: &impl IsA<gtk::Application>,
        theme: &ThemeManager,
        shell: &str,
    ) -> Self {
        Self::new_with_options(
            application,
            theme,
            None,
            Config::default(),
            None,
            Some(std::ffi::OsString::from(shell)),
        )
    }

    fn new_with_options(
        application: &impl IsA<gtk::Application>,
        theme: &ThemeManager,
        cwd: Option<PathBuf>,
        config: Config,
        config_path: Option<PathBuf>,
        shell: Option<std::ffi::OsString>,
    ) -> Self {
        style::install();
        let window = TupaiWindow::new(application, APP_NAME);
        window.window().add_css_class(style::WINDOW_CLASS);
        window.set_header_mode(HeaderMode::Static);
        window.set_glass(true);
        window.set_title(APP_NAME);
        window.set_header_title_visible(false);

        let tabstrip = GtkBox::new(Orientation::Horizontal, 4);
        tabstrip.add_css_class("tupai-tabstrip");
        tabstrip.add_css_class("delima-terminal-tabstrip");

        let tab_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::External)
            .vscrollbar_policy(PolicyType::Never)
            .propagate_natural_width(false)
            .min_content_width(0)
            .hexpand(true)
            .halign(gtk::Align::Fill)
            .valign(gtk::Align::Center)
            // The wheel controller below owns scrolling; a kinetic pan gesture
            // would swallow drags meant for the header's window handle.
            .kinetic_scrolling(false)
            .child(&tabstrip)
            .build();
        tab_scroller.add_css_class("delima-terminal-tabstrip-scroller");

        let add = icon_button("list-add-symbolic", "New Tab (Ctrl+Shift+T)");
        let split_h = icon_button(
            "view-split-horizontal-symbolic",
            "Split Right (Ctrl+Shift+D)",
        );
        let split_v = icon_button("view-split-vertical-symbolic", "Split Down (Ctrl+Shift+E)");
        let search = icon_button("edit-find-symbolic", "Search (Ctrl+Shift+F)");
        let prefs_button = MenuButton::new();
        prefs_button.set_icon_name("emblem-system-symbolic");
        prefs_button.add_css_class("tupai-flat");
        prefs_button.add_css_class("delima-terminal-tool");
        prefs_button.set_tooltip_text(Some("Preferences (Ctrl+,)"));
        prefs_button.update_property(&[gtk::accessible::Property::Label("Preferences")]);
        let zoom_out = icon_button("list-remove-symbolic", "Zoom Out (Ctrl+-)");
        let zoom_reset = Button::with_label("11pt");
        zoom_reset.add_css_class("tupai-flat");
        zoom_reset.add_css_class("delima-terminal-tool");
        zoom_reset.add_css_class("delima-terminal-zoom-label");
        zoom_reset.set_tooltip_text(Some("Reset Zoom (Ctrl+0)"));
        zoom_reset.update_property(&[gtk::accessible::Property::Label("Reset zoom")]);
        let zoom_in = icon_button("list-add-symbolic", "Zoom In (Ctrl+=)");
        let zoom_box = GtkBox::new(Orientation::Horizontal, 0);
        zoom_box.add_css_class("delima-terminal-zoom");
        zoom_box.append(&zoom_out);
        zoom_box.append(&zoom_reset);
        zoom_box.append(&zoom_in);

        let header = window.header();
        header.pack_start(&tab_scroller);
        header.pack_start(&add);
        header.pack_start(&split_h);
        header.pack_start(&split_v);
        header.pack_end(&search);
        header.pack_end(&zoom_box);
        header.pack_end(&prefs_button);

        let stack = GtkBox::new(Orientation::Vertical, 0);
        stack.set_vexpand(true);
        stack.set_hexpand(true);

        let search_entry = Entry::new();
        search_entry.set_placeholder_text(Some("Find in terminal"));
        search_entry.set_hexpand(true);
        let search_status = Label::new(None);
        search_status.add_css_class("delima-terminal-search-status");
        let search_next = icon_button("pan-down-symbolic", "Next match (Enter)");
        let search_previous = icon_button("pan-up-symbolic", "Previous match (Shift+Enter)");
        let search_close = icon_button("window-close-symbolic", "Close search (Escape)");

        let search_bar = GtkBox::new(Orientation::Horizontal, 6);
        search_bar.add_css_class("delima-terminal-search");
        search_bar.append(&search_entry);
        search_bar.append(&search_status);
        search_bar.append(&search_previous);
        search_bar.append(&search_next);
        search_bar.append(&search_close);

        let search_revealer = Revealer::new();
        search_revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        search_revealer.set_child(Some(&search_bar));
        search_revealer.set_reveal_child(false);

        window.content().set_spacing(0);
        window.content().append(&search_revealer);
        window.content().append(&stack);

        let entry_for_wiring = search_entry.clone();
        let smear_enabled = config.cursor_smear;
        let inner = Rc::new(Inner {
            window: window.clone(),
            theme: theme.clone(),
            tabs: RefCell::new(Vec::new()),
            active: RefCell::new(0),
            panes: RefCell::new(HashMap::new()),
            next_id: RefCell::new(1),
            stack,
            tabstrip,
            tab_widgets: RefCell::new(Vec::new()),
            window_title: RefCell::new(String::new()),
            tab_scroller,
            search_revealer,
            search_entry,
            search_status,
            zoom_reset: zoom_reset.clone(),
            shell,
            config: RefCell::new(config),
            config_path,
            smear_enabled: std::cell::Cell::new(smear_enabled),
            title_timeout: RefCell::new(None),
            title_generation: Cell::new(0),
            title_last_update: Cell::new(None),
            tab_popover: RefCell::new(None),
            prefs_popover: RefCell::new(None),
            prefs_controls: RefCell::new(None),
            prefs_syncing: Cell::new(false),
            close_guard_dialog: RefCell::new(None),
            closing: Cell::new(false),
        });

        let this = Self { inner };
        this.build_preferences(&prefs_button);
        this.wire_close_guard();
        this.wire_header(
            &add,
            &split_h,
            &split_v,
            &search,
            &zoom_out,
            &zoom_reset,
            &zoom_in,
        );
        this.wire_header_focus();
        this.wire_tab_scroll();
        this.wire_search(
            &entry_for_wiring,
            &search_next,
            &search_previous,
            &search_close,
        );
        this.wire_keys();
        this.new_tab(cwd);
        this.sync_preferences_controls();
        this
    }

    /// The toplevel window.
    pub fn window(&self) -> &gtk::ApplicationWindow {
        self.inner.window.window()
    }

    /// Shows the window.
    pub fn present(&self) {
        self.inner.window.present();
    }

    /// Opens a tab, inheriting the active pane's directory when none is given.
    pub fn new_tab(&self, cwd: Option<PathBuf>) {
        let cwd = cwd.or_else(|| self.active_pane().and_then(|pane| pane.cwd()));
        self.add_tab(cwd);
    }

    fn add_tab(&self, cwd: Option<PathBuf>) {
        let id = self.allocate_id();
        let pane = {
            let config = self.inner.config.borrow();
            TerminalPane::new(
                id,
                &self.inner.theme,
                cwd,
                self.inner.shell.clone(),
                &config,
            )
        };
        self.wire_pane(&pane);
        self.inner.panes.borrow_mut().insert(id, pane.clone());

        let root = GtkBox::new(Orientation::Vertical, 0);
        root.set_vexpand(true);
        root.append(pane.widget());

        let tab = Tab::new(id);
        self.inner.tabs.borrow_mut().push(TabState {
            id,
            tab,
            root,
            title_override: None,
        });
        *self.inner.active.borrow_mut() = self.inner.tabs.borrow().len() - 1;
        self.sync();
    }

    /// Directory of the tab's focused pane, when `OSC 7` reported one.
    fn tab_cwd(&self, index: usize) -> Option<PathBuf> {
        let (reported, focus) = {
            let tabs = self.inner.tabs.borrow();
            let state = tabs.get(index)?;
            (state.tab.cwd().map(PathBuf::from), state.tab.focus())
        };
        reported.or_else(|| {
            self.inner
                .panes
                .borrow()
                .get(&focus)
                .and_then(TerminalPane::cwd)
        })
    }

    /// Duplicates tab `index` in the same working directory.
    pub fn duplicate_tab(&self, index: usize) {
        if index >= self.inner.tabs.borrow().len() {
            return;
        }
        self.add_tab(self.tab_cwd(index));
    }

    /// Renames tab `index`; `None` or an empty string clears the override.
    pub fn rename_tab(&self, index: usize, title: Option<String>) {
        let override_title = title
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        {
            let mut tabs = self.inner.tabs.borrow_mut();
            let Some(state) = tabs.get_mut(index) else {
                return;
            };
            state.title_override = override_title;
        }
        self.render_tabstrip();
        if index == *self.inner.active.borrow() {
            let title = self.inner.tabs.borrow()[index].effective_title();
            self.update_window_title(&display_title(&title));
        }
    }

    /// Closes every tab except `keep`, asking first when a command is running.
    pub fn close_other_tabs(&self, keep: usize) {
        if keep >= self.inner.tabs.borrow().len() {
            return;
        }
        if self.other_tabs_have_running(keep) {
            self.confirm_running_close("Close Other Tabs?", move |this| {
                this.close_other_tabs_now(keep);
            });
            return;
        }
        self.close_other_tabs_now(keep);
    }

    fn close_other_tabs_now(&self, keep: usize) {
        let keep_id = {
            let tabs = self.inner.tabs.borrow();
            let Some(state) = tabs.get(keep) else {
                return;
            };
            state.id
        };
        loop {
            let remove_index = {
                let tabs = self.inner.tabs.borrow();
                tabs.iter().position(|state| state.id != keep_id)
            };
            let Some(remove_index) = remove_index else {
                break;
            };
            self.remove_tab_at(remove_index);
        }
        let active = {
            let tabs = self.inner.tabs.borrow();
            tabs.iter()
                .position(|state| state.id == keep_id)
                .unwrap_or(0)
        };
        *self.inner.active.borrow_mut() = active;
        self.sync();
    }

    /// Closes the active tab, or the whole window for the last one.
    pub fn close_active_tab(&self) {
        let index = *self.inner.active.borrow();
        self.close_tab(index);
    }

    /// Closes tab `index`, confirming first when a command is running.
    pub fn close_tab(&self, index: usize) {
        if index >= self.inner.tabs.borrow().len() {
            return;
        }
        if self.tab_has_running_pane(index) {
            self.confirm_running_close("Close Tab?", move |this| this.close_tab_now(index));
            return;
        }
        self.close_tab_now(index);
    }

    fn close_tab_now(&self, index: usize) {
        if !self.remove_tab_at(index) {
            return;
        }
        if self.inner.tabs.borrow().is_empty() {
            self.inner.window.window().close();
            return;
        }
        self.sync();
    }

    /// Detaches and drops one tab without closing the window.
    fn remove_tab_at(&self, index: usize) -> bool {
        let state = {
            let mut tabs = self.inner.tabs.borrow_mut();
            if index >= tabs.len() {
                return false;
            }
            tabs.remove(index)
        };
        for id in state.tab.panes() {
            if let Some(pane) = self.inner.panes.borrow_mut().remove(&id) {
                detach_from_parent(pane.widget().upcast_ref());
            }
        }
        self.inner.stack.remove(&state.root);
        let remaining = self.inner.tabs.borrow().len();
        if remaining > 0 {
            let active = *self.inner.active.borrow();
            let adjusted = if active > index {
                active - 1
            } else {
                active.min(remaining - 1)
            };
            *self.inner.active.borrow_mut() = adjusted;
        }
        true
    }

    /// Pane IDs of the active tab, for tests.
    #[cfg(test)]
    pub(crate) fn pane_ids_for_test(&self) -> Vec<PaneId> {
        let active = *self.inner.active.borrow();
        self.inner
            .tabs
            .borrow()
            .get(active)
            .map(|state| state.tab.panes())
            .unwrap_or_default()
    }

    /// A pane by ID, for tests.
    #[cfg(test)]
    pub(crate) fn pane_for_test(&self, id: PaneId) -> Option<TerminalPane> {
        self.inner.panes.borrow().get(&id).cloned()
    }

    /// Activates tab `index`.
    pub fn select_tab(&self, index: usize) {
        if index >= self.inner.tabs.borrow().len() {
            return;
        }
        *self.inner.active.borrow_mut() = index;
        self.sync();
    }

    /// Switches to the tab `delta` positions relative to the active one.
    pub fn select_relative_tab(&self, delta: isize) {
        let len = self.inner.tabs.borrow().len();
        let Some(index) = relative_tab_index(*self.inner.active.borrow(), len, delta) else {
            return;
        };
        self.select_tab(index);
    }

    /// Splits the focused pane.
    pub fn split(&self, orientation: SplitOrientation) {
        let index = *self.inner.active.borrow();
        let cwd = self.active_pane().and_then(|pane| pane.cwd());
        let id = self.allocate_id();
        let pane = {
            let config = self.inner.config.borrow();
            TerminalPane::new(
                id,
                &self.inner.theme,
                cwd,
                self.inner.shell.clone(),
                &config,
            )
        };
        self.wire_pane(&pane);
        self.inner.panes.borrow_mut().insert(id, pane);

        let split = {
            let mut tabs = self.inner.tabs.borrow_mut();
            let Some(state) = tabs.get_mut(index) else {
                return;
            };
            state.tab.split(orientation, id)
        };
        if !split {
            return;
        }
        self.rebuild_tab(index);
        self.sync();
    }

    /// Closes the focused pane, closing the tab when it was the last one.
    pub fn close_focused_pane(&self) {
        let index = *self.inner.active.borrow();
        let (pane_id, count) = {
            let tabs = self.inner.tabs.borrow();
            let Some(state) = tabs.get(index) else {
                return;
            };
            (state.tab.focus(), state.tab.panes().len())
        };
        if count <= 1 {
            self.close_tab(index);
        } else {
            self.close_pane(pane_id);
        }
    }

    /// Closes one pane of a split tab, restoring focus to its sibling.
    ///
    /// Single-pane tabs are left alone here: `close_focused_pane` and the tab
    /// close button decide whether the whole tab goes away. Widgets are
    /// detached before the tree is rebuilt so a `GtkPaned` can adopt the
    /// surviving pane without silently failing.
    pub fn close_pane(&self, id: PaneId) {
        let index = {
            let mut tabs = self.inner.tabs.borrow_mut();
            let Some(index) = tabs
                .iter()
                .position(|state| state.tab.panes().contains(&id))
            else {
                return;
            };
            let state = &mut tabs[index];
            if state.tab.panes().len() <= 1 || !state.tab.close(id) {
                return;
            }
            index
        };
        if let Some(pane) = self.inner.panes.borrow_mut().remove(&id) {
            detach_from_parent(pane.widget().upcast_ref());
        }
        self.rebuild_tab(index);
        self.sync();
    }

    /// Moves focus between panes in reading order.
    pub fn focus_pane(&self, forward: bool) {
        let index = *self.inner.active.borrow();
        let target = {
            let mut tabs = self.inner.tabs.borrow_mut();
            let Some(state) = tabs.get_mut(index) else {
                return;
            };
            if forward {
                state.tab.focus_next();
            } else {
                state.tab.focus_previous();
            }
            state.tab.focus()
        };
        self.apply_pane_focus(index, target);
    }

    /// Moves focus to the pane in `direction`.
    pub fn focus_direction(&self, direction: Direction) {
        let index = *self.inner.active.borrow();
        let target = {
            let mut tabs = self.inner.tabs.borrow_mut();
            let Some(state) = tabs.get_mut(index) else {
                return;
            };
            state.tab.focus_direction(direction);
            state.tab.focus()
        };
        self.apply_pane_focus(index, target);
    }

    /// Mirrors the tab's focused pane into GTK focus and per-pane readouts.
    ///
    /// The tab tree is the single source of truth for `active_pane()`, so copy
    /// and paste always target the pane `Ctrl+Tab`, `Ctrl+Shift+Arrow`, or a
    /// click last selected.
    fn apply_pane_focus(&self, index: usize, id: PaneId) {
        if let Some(pane) = self.inner.panes.borrow().get(&id) {
            pane.focus();
        }
        if index == *self.inner.active.borrow() {
            self.refresh_zoom_readout();
            self.refresh_title_labels();
        }
    }

    /// The focused pane, if any.
    pub fn active_pane(&self) -> Option<TerminalPane> {
        let index = *self.inner.active.borrow();
        let id = {
            let tabs = self.inner.tabs.borrow();
            tabs.get(index).map(|state| state.tab.focus())?
        };
        self.inner.panes.borrow().get(&id).cloned()
    }

    /// Toggles the search bar.
    pub fn toggle_search(&self) {
        let open = !self.inner.search_revealer.reveals_child();
        self.inner.search_revealer.set_reveal_child(open);
        if let Some(pane) = self.active_pane() {
            pane.set_search_open(open);
            if open {
                self.inner.search_entry.grab_focus();
            } else {
                pane.focus();
            }
        }
        if !open {
            self.inner.search_entry.set_text("");
            self.inner.search_status.set_text("");
        }
    }

    /// Applies a zoom step to the active pane.
    pub fn zoom(&self, step: f64) {
        if let Some(pane) = self.active_pane() {
            pane.zoom(step);
            self.record_font_size(pane.font_size());
            self.refresh_zoom_readout();
        }
    }

    /// Persists a new font size to the resolved `terminal.conf`, when one is set.
    fn record_font_size(&self, size: f64) {
        let clamped = size.clamp(crate::FONT_SIZE_MIN, crate::FONT_SIZE_MAX);
        self.inner.config.borrow_mut().font_size = clamped;
        self.persist_config();
    }

    fn persist_config(&self) {
        let Some(path) = self.inner.config_path.as_deref() else {
            return;
        };
        let config = self.inner.config.borrow().clone();
        if let Err(error) = config.save(path) {
            eprintln!(
                "delima-terminal: could not write {}: {error}",
                path.display()
            );
        }
    }

    /// Toggles the cursor comet for every pane in the window.
    ///
    /// The setting lives in the configuration file, so a restart keeps it.
    pub fn toggle_smear(&self) {
        self.set_smear(!self.inner.smear_enabled.get());
    }

    /// Applies the cursor comet preference live and persists it.
    pub fn set_smear(&self, enabled: bool) {
        self.inner.smear_enabled.set(enabled);
        for pane in self.inner.panes.borrow().values() {
            pane.set_smear_enabled(enabled);
        }
        self.inner.config.borrow_mut().cursor_smear = enabled;
        self.persist_config();
        self.sync_preferences_controls();
    }

    /// Applies a font family to every open pane and persists it.
    pub fn set_font_family(&self, family: &str) {
        let family = family.trim();
        if family.is_empty() {
            return;
        }
        self.inner.config.borrow_mut().font_family = family.to_owned();
        for pane in self.inner.panes.borrow().values() {
            pane.set_font_family(family);
        }
        self.persist_config();
        self.sync_preferences_controls();
    }

    /// Applies a cursor shape to every open pane and persists it.
    pub fn set_cursor_shape(&self, shape: CursorShape) {
        self.inner.config.borrow_mut().cursor_shape = shape;
        for pane in self.inner.panes.borrow().values() {
            pane.set_cursor_shape(shape);
        }
        self.persist_config();
        self.sync_preferences_controls();
    }

    /// Applies the cursor blink preference to every pane and persists it.
    pub fn set_cursor_blink(&self, enabled: bool) {
        self.inner.config.borrow_mut().cursor_blink = enabled;
        for pane in self.inner.panes.borrow().values() {
            pane.set_cursor_blink(enabled);
        }
        self.persist_config();
        self.sync_preferences_controls();
    }

    /// Toggles the preferences popover.
    pub fn toggle_preferences(&self) {
        let popover = self.inner.prefs_popover.borrow().clone();
        if let Some(popover) = popover {
            if popover.is_visible() {
                popover.popdown();
            } else {
                popover.popup();
            }
        }
    }

    fn build_preferences(&self, button: &MenuButton) {
        let config = self.inner.config.borrow().clone();
        let popover = Popover::new();
        popover.add_css_class(tupai::style::GLASS);
        popover.set_has_arrow(false);

        let body = GtkBox::new(Orientation::Vertical, 12);
        body.add_css_class("delima-terminal-prefs");
        body.set_margin_top(8);
        body.set_margin_bottom(8);
        body.set_margin_start(8);
        body.set_margin_end(8);
        body.set_size_request(320, -1);

        let title = Label::new(Some("Preferences"));
        title.add_css_class("tupai-card-title");
        title.set_halign(Align::Start);
        body.append(&title);

        let grid = Grid::new();
        grid.set_row_spacing(8);
        grid.set_column_spacing(14);
        grid.set_hexpand(true);

        let key = |text: &str| {
            let label = Label::new(Some(text));
            label.add_css_class("tupai-popover-key");
            label.set_halign(Align::Start);
            label
        };

        let font_entry = Entry::new();
        font_entry.set_text(&config.font_family);
        font_entry.set_hexpand(true);
        font_entry.set_placeholder_text(Some(crate::FONT_FAMILY));
        font_entry.update_property(&[gtk::accessible::Property::Label("Font family")]);

        const FONT_PRESETS: [&str; 5] = [
            "Monospace",
            "JetBrains Mono",
            "Fira Code",
            "DejaVu Sans Mono",
            "Ubuntu Mono",
        ];
        let font_preset = DropDown::from_strings(&FONT_PRESETS);
        font_preset.set_hexpand(true);
        font_preset.set_selected(
            FONT_PRESETS
                .iter()
                .position(|preset| *preset == config.font_family)
                .map_or(gtk::INVALID_LIST_POSITION, |index| index as u32),
        );

        let font_size = Label::new(Some(&format!("{:.0} pt", config.font_size)));
        font_size.set_halign(Align::Start);

        let shape_labels: Vec<&str> = CursorShape::ALL.iter().map(|shape| shape.label()).collect();
        let cursor_shape = DropDown::from_strings(&shape_labels);
        cursor_shape.set_hexpand(true);
        cursor_shape.set_selected(
            CursorShape::ALL
                .iter()
                .position(|shape| *shape == config.cursor_shape)
                .unwrap_or(0) as u32,
        );

        let cursor_blink = TupaiSwitch::with_active(config.cursor_blink);
        let cursor_smear = TupaiSwitch::with_active(config.cursor_smear);

        grid.attach(&key("Font family"), 0, 0, 1, 1);
        grid.attach(&font_entry, 1, 0, 1, 1);
        grid.attach(&key("Preset"), 0, 1, 1, 1);
        grid.attach(&font_preset, 1, 1, 1, 1);
        grid.attach(&key("Font size"), 0, 2, 1, 1);
        grid.attach(&font_size, 1, 2, 1, 1);
        grid.attach(&key("Cursor shape"), 0, 3, 1, 1);
        grid.attach(&cursor_shape, 1, 3, 1, 1);
        grid.attach(&key("Cursor blink"), 0, 4, 1, 1);
        grid.attach(cursor_blink.widget(), 1, 4, 1, 1);
        grid.attach(&key("Cursor smear"), 0, 5, 1, 1);
        grid.attach(cursor_smear.widget(), 1, 5, 1, 1);
        body.append(&grid);

        popover.set_child(Some(&body));
        button.set_popover(Some(&popover));

        let controls = PrefsControls {
            font_entry: font_entry.clone(),
            font_preset: font_preset.clone(),
            font_size,
            cursor_shape: cursor_shape.clone(),
            cursor_blink: cursor_blink.clone(),
            cursor_smear: cursor_smear.clone(),
        };
        *self.inner.prefs_popover.borrow_mut() = Some(popover);
        *self.inner.prefs_controls.borrow_mut() = Some(controls);

        {
            let this = self.clone();
            font_entry.connect_changed(move |entry| {
                if this.inner.prefs_syncing.get() {
                    return;
                }
                this.set_font_family(&entry.text());
            });
        }
        {
            let this = self.clone();
            font_preset.connect_selected_notify(move |dropdown| {
                if this.inner.prefs_syncing.get() {
                    return;
                }
                let selected = dropdown.selected();
                if let Some(preset) = FONT_PRESETS.get(selected as usize)
                    && this
                        .inner
                        .prefs_controls
                        .borrow()
                        .as_ref()
                        .is_some_and(|controls| controls.font_entry.text().as_str() != *preset)
                {
                    if let Some(controls) = this.inner.prefs_controls.borrow().as_ref() {
                        controls.font_entry.set_text(preset);
                    }
                }
            });
        }
        {
            let this = self.clone();
            cursor_shape.connect_selected_notify(move |dropdown| {
                if this.inner.prefs_syncing.get() {
                    return;
                }
                if let Some(shape) = CursorShape::ALL.get(dropdown.selected() as usize) {
                    this.set_cursor_shape(*shape);
                }
            });
        }
        {
            let this = self.clone();
            cursor_blink.connect_toggled(move |active| {
                if !this.inner.prefs_syncing.get() {
                    this.set_cursor_blink(active);
                }
            });
        }
        {
            let this = self.clone();
            cursor_smear.connect_toggled(move |active| {
                if !this.inner.prefs_syncing.get() {
                    this.set_smear(active);
                }
            });
        }
    }

    fn sync_preferences_controls(&self) {
        let Some(controls) = self.inner.prefs_controls.borrow().clone() else {
            return;
        };
        let config = self.inner.config.borrow().clone();
        let size = self
            .active_pane()
            .map_or(config.font_size, |pane| pane.font_size());
        self.inner.prefs_syncing.set(true);
        if controls.font_entry.text().as_str() != config.font_family {
            controls.font_entry.set_text(&config.font_family);
        }
        let preset = [
            "Monospace",
            "JetBrains Mono",
            "Fira Code",
            "DejaVu Sans Mono",
            "Ubuntu Mono",
        ]
        .iter()
        .position(|candidate| *candidate == config.font_family)
        .map_or(gtk::INVALID_LIST_POSITION, |index| index as u32);
        controls.font_preset.set_selected(preset);
        controls.font_size.set_text(&format!("{size:.0} pt"));
        controls.cursor_shape.set_selected(
            CursorShape::ALL
                .iter()
                .position(|shape| *shape == config.cursor_shape)
                .unwrap_or(0) as u32,
        );
        controls.cursor_blink.set_active(config.cursor_blink);
        controls.cursor_smear.set_active(config.cursor_smear);
        self.inner.prefs_syncing.set(false);
    }

    /// Whether the cursor comet is on.
    #[must_use]
    pub fn smear_enabled(&self) -> bool {
        self.inner.smear_enabled.get()
    }

    /// Copies the selection of the active pane.
    pub fn copy(&self) {
        if let Some(pane) = self.active_pane() {
            pane.copy_selection();
        }
    }

    /// Pastes into the active pane.
    pub fn paste(&self) {
        if let Some(pane) = self.active_pane() {
            pane.paste();
        }
    }

    fn allocate_id(&self) -> u64 {
        let mut next = self.inner.next_id.borrow_mut();
        let id = *next;
        *next += 1;
        id
    }

    fn wire_pane(&self, pane: &TerminalPane) {
        {
            let this = self.clone();
            pane.connect_title(move |id, title| this.on_pane_title(id, title));
        }
        {
            let this = self.clone();
            pane.connect_cwd(move |id, cwd| this.on_pane_cwd(id, cwd));
        }
        {
            let this = self.clone();
            pane.connect_focus(move |id| this.on_pane_focus(id));
        }
        {
            let this = self.clone();
            pane.connect_exited(move |id| this.on_pane_exited(id));
        }
        {
            let this = self.clone();
            pane.connect_running(move |id, running, status| {
                this.on_pane_running(id, running, status);
            });
        }
        {
            let this = self.clone();
            pane.connect_zoom(move |id, size| this.on_pane_zoom(id, size));
        }
        {
            let this = self.clone();
            pane.connect_split(move |id, vertical| this.split_from_pane(id, vertical));
        }
        {
            let this = self.clone();
            pane.connect_close_split(move |id| this.close_pane(id));
        }
    }

    fn on_pane_zoom(&self, id: u64, size: f64) {
        self.record_font_size(size);
        let active = self.active_pane().map(|pane| pane.id());
        if active == Some(id) {
            self.refresh_zoom_readout();
        }
    }

    fn split_from_pane(&self, id: u64, vertical: bool) {
        let index = {
            let mut tabs = self.inner.tabs.borrow_mut();
            tabs.iter_mut().position(|state| state.tab.focus_pane(id))
        };
        if let Some(index) = index {
            *self.inner.active.borrow_mut() = index;
            self.split(if vertical {
                SplitOrientation::Vertical
            } else {
                SplitOrientation::Horizontal
            });
        }
    }

    fn on_pane_title(&self, id: u64, title: String) {
        let visible_changed = {
            let mut tabs = self.inner.tabs.borrow_mut();
            let Some(state) = tabs
                .iter_mut()
                .find(|state| state.tab.panes().contains(&id))
            else {
                return;
            };
            // Titles belong to the pane that emitted them. A background pane
            // may change its title freely without disturbing the visible tab;
            // only the focused pane feeds the tab strip and window title.
            if state.tab.pane_title(id) == title {
                return;
            }
            let focused = state.tab.focus() == id;
            state.tab.set_pane_title(id, title);
            focused && state.title_override.is_none()
        };
        if visible_changed {
            self.schedule_title_refresh();
        }
    }

    fn on_pane_cwd(&self, id: u64, cwd: PathBuf) {
        let mut tabs = self.inner.tabs.borrow_mut();
        if let Some(state) = tabs
            .iter_mut()
            .find(|state| state.tab.panes().contains(&id))
            && state.tab.focus() == id
        {
            state.tab.set_cwd(cwd);
        }
    }

    fn on_pane_focus(&self, id: u64) {
        let (index, changed) = {
            let mut tabs = self.inner.tabs.borrow_mut();
            let mut found = None;
            for (index, state) in tabs.iter_mut().enumerate() {
                if state.tab.panes().contains(&id) {
                    let changed = state.tab.focus() != id;
                    state.tab.focus_pane(id);
                    found = Some((index, changed));
                    break;
                }
            }
            let Some(found) = found else {
                return;
            };
            found
        };
        if index != *self.inner.active.borrow() {
            *self.inner.active.borrow_mut() = index;
            self.sync();
        } else if changed {
            // Focus moved inside the visible tab: the zoom readout and the
            // displayed title follow the focused pane even though the layout
            // itself did not change.
            self.refresh_zoom_readout();
            self.refresh_title_labels();
        }
    }

    /// Marks the pane's tab while a command is running or after it failed.
    fn on_pane_running(&self, id: u64, running: bool, status: Option<i32>) {
        let changed = {
            let mut tabs = self.inner.tabs.borrow_mut();
            let Some(state) = tabs
                .iter_mut()
                .find(|state| state.tab.panes().contains(&id))
                .filter(|state| state.tab.focus() == id)
            else {
                return;
            };
            let changed = state.tab.is_running() != running
                || state.tab.failed() != status.is_some_and(|code| code != 0);
            state.tab.set_running(running);
            state.tab.set_last_status(status);
            changed
        };
        if changed {
            self.render_tabstrip();
        }
    }

    fn on_pane_exited(&self, id: u64) {
        let (index, count) = {
            let tabs = self.inner.tabs.borrow();
            match tabs
                .iter()
                .position(|state| state.tab.panes().contains(&id))
            {
                Some(index) => (index, tabs[index].tab.panes().len()),
                None => return,
            }
        };
        // A split pane whose shell exits is collapsed away cleanly so the
        // surviving sibling takes its place. A lone pane stays visible so its
        // final output is readable; the tab title marks it.
        if count > 1 {
            self.close_pane(id);
            return;
        }
        {
            let mut tabs = self.inner.tabs.borrow_mut();
            if let Some(state) = tabs.get_mut(index) {
                let title = state.tab.title().to_owned();
                state.tab.set_title(format!("{title} [exited]"));
            }
        }
        self.render_tabstrip();
    }

    /// Rebuilds the widget tree for tab `index` from its pane tree.
    ///
    /// Every child is detached before the new tree is built: a widget that
    /// still has a parent cannot be adopted by a `GtkPaned`, and the adoption
    /// would fail silently, leaving a pane invisible.
    fn rebuild_tab(&self, index: usize) {
        {
            let tabs = self.inner.tabs.borrow();
            let Some(state) = tabs.get(index) else {
                return;
            };
            let panes = self.inner.panes.borrow();
            for id in state.tab.panes() {
                if let Some(pane) = panes.get(&id) {
                    detach_from_parent(pane.widget().upcast_ref());
                }
            }
        }
        {
            let tabs = self.inner.tabs.borrow();
            let Some(state) = tabs.get(index) else {
                return;
            };
            while let Some(child) = state.root.first_child() {
                state.root.remove(&child);
            }
        }
        {
            let tabs = self.inner.tabs.borrow();
            let Some(state) = tabs.get(index) else {
                return;
            };
            let ids = state.tab.panes();
            for id in &ids {
                if let Some(pane) = self.inner.panes.borrow().get(id) {
                    pane.set_split_available(ids.len() > 1);
                }
            }
            let widget = self.build_node(state.tab.root(), ids.len());
            state.root.append(&widget);
        }
        let focus = {
            let tabs = self.inner.tabs.borrow();
            tabs.get(index).map(|state| state.tab.focus())
        };
        if let Some(pane) = focus.and_then(|id| self.inner.panes.borrow().get(&id).cloned()) {
            pane.focus();
        }
    }

    fn build_node(&self, node: &Node, pane_count: usize) -> gtk::Widget {
        match node {
            Node::Pane(id) => match self.inner.panes.borrow().get(id) {
                Some(pane) => {
                    if pane_count <= 1 {
                        // A lone pane fills the tab; no overlay, no close
                        // affordance, and no wrapper to re-parent through.
                        return pane.widget().clone().upcast();
                    }
                    let overlay = Overlay::new();
                    overlay.set_hexpand(true);
                    overlay.set_vexpand(true);
                    overlay.set_child(Some(pane.widget()));
                    let close = Button::builder()
                        .icon_name("window-close-symbolic")
                        .has_frame(false)
                        .tooltip_text("Close Pane (Ctrl+Shift+W)")
                        .build();
                    close.add_css_class("delima-terminal-pane-close");
                    close.set_halign(Align::End);
                    close.set_valign(Align::Start);
                    close.set_margin_top(4);
                    close.set_margin_end(4);
                    close.set_focus_on_click(false);
                    close.set_can_focus(false);
                    {
                        let this = self.clone();
                        let id = *id;
                        close.connect_clicked(move |_| {
                            let this = this.clone();
                            glib::idle_add_local_once(move || this.close_pane(id));
                        });
                    }
                    overlay.add_overlay(&close);
                    overlay.set_measure_overlay(&close, false);
                    overlay.upcast()
                }
                None => GtkBox::new(Orientation::Vertical, 0).upcast(),
            },
            Node::Split {
                orientation,
                first,
                second,
                ratio,
            } => {
                let paned = Paned::new(match orientation {
                    SplitOrientation::Horizontal => Orientation::Horizontal,
                    SplitOrientation::Vertical => Orientation::Vertical,
                });
                paned.add_css_class("delima-terminal-split");
                paned.set_resize_start_child(true);
                paned.set_resize_end_child(true);
                paned.set_shrink_start_child(false);
                paned.set_shrink_end_child(false);
                paned.set_start_child(Some(&self.build_node(first, pane_count)));
                paned.set_end_child(Some(&self.build_node(second, pane_count)));
                seed_divider(&paned, *ratio);
                paned.upcast()
            }
        }
    }

    /// Coalesces rapid title-label updates to at most one per 100 ms.
    fn schedule_title_refresh(&self) {
        const TITLE_COALESCE: Duration = Duration::from_millis(100);
        let now = Instant::now();
        let elapsed = self
            .inner
            .title_last_update
            .get()
            .map_or(TITLE_COALESCE, |last| now.saturating_duration_since(last));
        if elapsed >= TITLE_COALESCE {
            self.flush_title_refresh();
            return;
        }
        if self.inner.title_timeout.borrow().is_some() {
            return;
        }
        let delay = TITLE_COALESCE.saturating_sub(elapsed);
        let generation = self.inner.title_generation.get().wrapping_add(1);
        self.inner.title_generation.set(generation);
        let weak = Rc::downgrade(&self.inner);
        let id = glib::timeout_add_local_once(delay, move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.title_generation.get() != generation {
                return;
            }
            inner.title_timeout.borrow_mut().take();
            TerminalWindow { inner }.flush_title_refresh();
        });
        *self.inner.title_timeout.borrow_mut() = Some(id);
    }

    fn cancel_title_timeout(&self) {
        self.inner
            .title_generation
            .set(self.inner.title_generation.get().wrapping_add(1));
        if let Some(id) = self.inner.title_timeout.borrow_mut().take() {
            id.remove();
        }
    }

    fn flush_title_refresh(&self) {
        self.cancel_title_timeout();
        self.refresh_title_labels();
    }

    /// Updates existing tab labels in place; never creates, detaches or
    /// re-orders tab widgets, so pointer targets stay stable.
    fn refresh_title_labels(&self) {
        let active = *self.inner.active.borrow();
        let (items, active_title) = {
            let tabs = self.inner.tabs.borrow();
            let items: Vec<(u64, String)> = tabs
                .iter()
                .enumerate()
                .map(|(index, state)| (state.id, tab_label(&state.effective_title(), index)))
                .collect();
            let active_title = tabs
                .get(active)
                .map(TabState::effective_title)
                .unwrap_or_default();
            (items, active_title)
        };
        {
            let widgets = self.inner.tab_widgets.borrow();
            for widget in widgets.iter() {
                let Some((_, text)) = items.iter().find(|(id, _)| *id == widget.tab_id) else {
                    continue;
                };
                if widget.label.text() != *text {
                    widget.label.set_text(text);
                }
                if widget.root.tooltip_text().as_deref() != Some(text.as_str()) {
                    widget.root.set_tooltip_text(Some(text));
                }
            }
        }
        self.inner.title_last_update.set(Some(Instant::now()));
        self.update_window_title(&display_title(&active_title));
    }

    /// Shows the active tab and refreshes the strip and title.
    fn sync(&self) {
        let active = *self.inner.active.borrow();
        {
            let tabs = self.inner.tabs.borrow();
            for (index, state) in tabs.iter().enumerate() {
                if index == active {
                    if state.root.parent().is_none() {
                        self.inner.stack.append(&state.root);
                    }
                    state.root.set_visible(true);
                } else {
                    state.root.set_visible(false);
                }
            }
        }
        let title = self
            .inner
            .tabs
            .borrow()
            .get(active)
            .map(TabState::effective_title)
            .unwrap_or_default();
        self.update_window_title(&display_title(&title));
        self.render_tabstrip();
        self.refresh_zoom_readout();
        if let Some(pane) = self.active_pane() {
            pane.focus();
        }
    }

    fn refresh_zoom_readout(&self) {
        let Some(pane) = self.active_pane() else {
            return;
        };
        let size = pane.font_size();
        let percent = pane.zoom_percent();
        self.inner.zoom_reset.set_label(&format!("{size:.0}pt"));
        self.inner.zoom_reset.set_tooltip_text(Some(&format!(
            "Zoom {percent:.0}% — click to reset (Ctrl+0)"
        )));
        self.inner
            .zoom_reset
            .update_property(&[gtk::accessible::Property::Label(&format!(
                "Zoom {size:.0} points, {percent:.0} percent"
            ))]);
        if let Some(controls) = self.inner.prefs_controls.borrow().as_ref() {
            controls.font_size.set_text(&format!("{size:.0} pt"));
        }
    }

    /// Sets the toplevel title only when the text actually changed.
    fn update_window_title(&self, title: &str) {
        let mut current = self.inner.window_title.borrow_mut();
        if *current != title {
            self.inner.window.set_title(title);
            *current = title.to_owned();
        }
    }

    fn render_tabstrip(&self) {
        self.cancel_title_timeout();
        let active = *self.inner.active.borrow();
        let tabs: Vec<(u64, String, bool, bool)> = self
            .inner
            .tabs
            .borrow()
            .iter()
            .map(|state| {
                (
                    state.id,
                    state.effective_title(),
                    state.tab.is_running(),
                    state.tab.failed(),
                )
            })
            .collect();
        let strip_empty = tabs.is_empty();

        // Reconcile persistent rows by tab identity: only rows for added or
        // removed tabs are created/destroyed; existing rows are updated in
        // place so animated OSC titles never tear down click targets.
        let structure_changed = {
            let mut widgets = self.inner.tab_widgets.borrow_mut();
            let mut structure_changed = false;
            let before_len = widgets.len();

            // Drop rows whose tab disappeared.
            widgets.retain(|widget| {
                let keep = tabs.iter().any(|(id, ..)| *id == widget.tab_id);
                if !keep {
                    self.inner.tabstrip.remove(&widget.root);
                }
                keep
            });
            structure_changed |= widgets.len() != before_len;

            // Create rows for tabs that have no row yet.
            for (tab_id, ..) in &tabs {
                if !widgets.iter().any(|widget| widget.tab_id == *tab_id) {
                    widgets.push(self.new_tab_widget(*tab_id));
                    structure_changed = true;
                }
            }

            // Keep strip child order aligned with `tabs`, and attach new rows.
            let order_matches = widgets
                .iter()
                .zip(&tabs)
                .all(|(widget, (id, ..))| widget.tab_id == *id);
            if !order_matches {
                widgets.sort_by_key(|widget| {
                    tabs.iter()
                        .position(|(id, ..)| *id == widget.tab_id)
                        .unwrap_or(usize::MAX)
                });
                for widget in widgets.iter() {
                    if widget.root.parent().is_some() {
                        self.inner.tabstrip.remove(&widget.root);
                    }
                }
                for widget in widgets.iter() {
                    self.inner.tabstrip.append(&widget.root);
                }
                structure_changed = true;
            } else {
                for widget in widgets.iter() {
                    if widget.root.parent().is_none() {
                        self.inner.tabstrip.append(&widget.root);
                        structure_changed = true;
                    }
                }
            }

            for (index, (widget, (_, title, running, failed))) in
                widgets.iter().zip(&tabs).enumerate()
            {
                if widget.index.get() != index {
                    widget.index.set(index);
                }
                let selected = index == active;
                if selected != widget.root.has_css_class("tupai-selected") {
                    if selected {
                        widget.root.add_css_class("tupai-selected");
                    } else {
                        widget.root.remove_css_class("tupai-selected");
                    }
                }
                let text = tab_label(title, index);
                if widget.label.text() != text {
                    widget.label.set_text(&text);
                }
                let tooltip = widget.root.tooltip_text();
                if tooltip.as_deref() != Some(text.as_str()) {
                    widget.root.set_tooltip_text(Some(&text));
                }
                let show_dot = *running || *failed;
                let opacity = if show_dot { 1.0 } else { 0.0 };
                if (widget.dot.opacity() - opacity).abs() > f64::EPSILON {
                    widget.dot.set_opacity(opacity);
                }
                if show_dot {
                    let failed_class = *failed;
                    if failed_class != widget.dot.has_css_class("delima-terminal-failed") {
                        if failed_class {
                            widget.dot.remove_css_class("delima-terminal-running");
                            widget.dot.add_css_class("delima-terminal-failed");
                        } else {
                            widget.dot.remove_css_class("delima-terminal-failed");
                            widget.dot.add_css_class("delima-terminal-running");
                        }
                    }
                }
            }
            structure_changed
        };

        self.inner.title_last_update.set(Some(Instant::now()));
        self.inner.tabstrip.set_visible(!strip_empty);
        self.inner.tab_scroller.set_visible(!strip_empty);
        if structure_changed && !strip_empty {
            // After the rebuilt strip is allocated the active tab may sit
            // outside the visible span; one idle pass scrolls it back in.
            let this = self.clone();
            gtk::glib::idle_add_local_once(move || this.scroll_to_active_tab());
        }
    }

    fn new_tab_widget(&self, tab_id: u64) -> TabWidget {
        // A `Box`, not a `Button`: nesting the close `Button` inside an
        // outer `Button` breaks GTK4 click routing, so `×` never fires.
        let tab = GtkBox::new(Orientation::Horizontal, 6);
        tab.add_css_class("tupai-tab");
        tab.add_css_class("delima-terminal-tab");
        tab.set_valign(Align::Center);
        tab.set_cursor_from_name(Some("pointer"));

        // A dot, not a spinner: it changes on the `OSC 133` mark and needs
        // no animation frames while a build runs for minutes.
        let dot = Label::new(Some("●"));
        // Keep the dot's width reserved even while hidden so the running
        // indicator never shifts the title or neighboring tabs.
        dot.set_opacity(0.0);
        tab.append(&dot);

        let label = Label::new(None);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        // Fixed character width keeps every tab the same size as titles
        // change; max-width alone would let short titles shrink the tab and
        // move its neighbors.
        label.set_width_chars(22);
        label.set_max_width_chars(22);
        label.set_single_line_mode(true);
        tab.append(&label);

        let close = Button::builder()
            .icon_name("window-close-symbolic")
            .has_frame(false)
            .tooltip_text("Close Tab (Ctrl+Shift+W)")
            .build();
        close.add_css_class("tupai-tab-close");
        close.set_focus_on_click(false);
        let index_cell = Rc::new(Cell::new(0));
        {
            let this = self.clone();
            let index_cell = Rc::clone(&index_cell);
            close.connect_clicked(move |_| this.close_tab(index_cell.get()));
        }
        tab.append(&close);

        let click = gtk::GestureClick::new();
        click.set_button(0);
        {
            let this = self.clone();
            let index_cell = Rc::clone(&index_cell);
            let menu_parent = tab.clone();
            click.connect_pressed(move |gesture, _, x, y| match gesture.current_button() {
                gdk::BUTTON_PRIMARY => this.select_tab(index_cell.get()),
                gdk::BUTTON_MIDDLE => this.close_tab(index_cell.get()),
                gdk::BUTTON_SECONDARY => this.show_tab_menu(tab_id, &menu_parent, x, y),
                _ => {}
            });
        }
        tab.add_controller(click);
        TabWidget {
            tab_id,
            root: tab,
            dot,
            label,
            close,
            index: index_cell,
        }
    }

    fn tab_index_by_id(&self, tab_id: u64) -> Option<usize> {
        self.inner
            .tabs
            .borrow()
            .iter()
            .position(|state| state.id == tab_id)
    }

    /// Shows the non-focusable right-click menu for one tab.
    fn show_tab_menu(&self, tab_id: u64, parent: &GtkBox, x: f64, y: f64) {
        if self.tab_index_by_id(tab_id).is_none() {
            return;
        }
        if let Some(previous) = self.inner.tab_popover.borrow_mut().take() {
            previous.popdown();
        }
        let popover = Popover::new();
        popover.set_has_arrow(false);
        popover.set_parent(parent);

        let body = tupai::context_menu::body();
        let add_item = |text: &str, enabled: bool, action: Rc<dyn Fn()>| {
            let label = gtk::Label::new(Some(text));
            label.set_halign(Align::Start);
            label.set_hexpand(true);
            let button = tupai::context_menu::item(&label);
            button.add_css_class("tupai-popover-row");
            button.set_sensitive(enabled);
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                action();
            });
            body.append(&button);
        };

        {
            let this = self.clone();
            add_item(
                "Rename Tab…",
                true,
                Rc::new(move || this.open_rename_dialog(tab_id)),
            );
        }
        {
            let this = self.clone();
            add_item(
                "Duplicate Tab",
                true,
                Rc::new(move || {
                    if let Some(index) = this.tab_index_by_id(tab_id) {
                        this.duplicate_tab(index);
                    }
                }),
            );
        }
        body.append(&gtk::Separator::new(Orientation::Horizontal));
        {
            let this = self.clone();
            let tab_count = self.inner.tabs.borrow().len();
            add_item(
                "Close Other Tabs",
                tab_count > 1,
                Rc::new(move || {
                    if let Some(index) = this.tab_index_by_id(tab_id) {
                        this.close_other_tabs(index);
                    }
                }),
            );
        }
        {
            let this = self.clone();
            add_item(
                "Close Tab",
                true,
                Rc::new(move || {
                    if let Some(index) = this.tab_index_by_id(tab_id) {
                        this.close_tab(index);
                    }
                }),
            );
        }

        tupai::context_menu::install(&popover, &body);
        let weak = Rc::downgrade(&self.inner);
        popover.connect_closed(move |popover| {
            if let Some(inner) = weak.upgrade() {
                let mut slot = inner.tab_popover.borrow_mut();
                if slot.as_ref().is_some_and(|active| active == popover) {
                    slot.take();
                }
            }
            if popover.parent().is_some() {
                popover.unparent();
            }
        });
        popover.set_child(Some(&body));
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        *self.inner.tab_popover.borrow_mut() = Some(popover.clone());
        tupai::context_menu::present(&popover, &body);
    }

    fn open_rename_dialog(&self, tab_id: u64) {
        let Some(index) = self.tab_index_by_id(tab_id) else {
            return;
        };
        let current = {
            let tabs = self.inner.tabs.borrow();
            tabs.get(index)
                .map(|state| {
                    state
                        .title_override
                        .clone()
                        .unwrap_or_else(|| state.tab.title().to_owned())
                })
                .unwrap_or_default()
        };
        let dialog = TupaiDialog::new(Some(self.inner.window.window()), "Rename Tab", 380, 170);
        dialog.set_min_size(340, 150);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(10);
        body.set_margin_bottom(10);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let caption = Label::new(Some("Leave empty to follow the shell title."));
        caption.add_css_class("tupai-caption");
        caption.set_halign(Align::Start);
        caption.set_wrap(true);
        let entry = Entry::new();
        entry.set_text(&current);
        entry.set_placeholder_text(Some("Tab title"));
        entry.update_property(&[gtk::accessible::Property::Label("Tab title")]);
        body.append(&caption);
        body.append(&entry);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let apply = Button::with_label("Rename");
        apply.add_css_class("tupai-primary");
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        let commit = {
            let this = self.clone();
            let dialog = dialog.clone();
            let entry = entry.clone();
            Rc::new(move || {
                let text = entry.text().to_string();
                dialog.close();
                if let Some(index) = this.tab_index_by_id(tab_id) {
                    this.rename_tab(index, Some(text));
                }
            })
        };
        {
            let commit = Rc::clone(&commit);
            apply.connect_clicked(move |_| commit());
        }
        {
            let commit = Rc::clone(&commit);
            entry.connect_activate(move |_| commit());
        }
        dialog.add_action(&cancel);
        dialog.add_action(&apply);
        dialog.present();
        entry.grab_focus();
    }

    /// Wheel over the tab strip scrolls it horizontally.
    ///
    /// `GtkScrolledWindow` only scrolls horizontally with Shift held, which is
    /// undiscoverable in a tab strip; a plain vertical wheel notch moves the
    /// strip by a fixed step instead.
    fn wire_tab_scroll(&self) {
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let scroller = self.inner.tab_scroller.clone();
        scroll.connect_scroll(move |_, _dx, dy| {
            let adjustment = scroller.hadjustment();
            adjustment.set_value(wheel_target(
                adjustment.value(),
                adjustment.page_size(),
                adjustment.lower(),
                adjustment.upper(),
                dy,
            ));
            gtk::glib::Propagation::Stop
        });
        self.inner.tab_scroller.add_controller(scroll);
    }

    /// Scrolls the strip so the active tab is fully visible.
    fn scroll_to_active_tab(&self) {
        let active = *self.inner.active.borrow();
        let children = self.inner.tabstrip.observe_children();
        let Some(button) = children
            .item(active as u32)
            .and_then(|object| object.downcast::<gtk::Widget>().ok())
        else {
            return;
        };
        let adjustment = self.inner.tab_scroller.hadjustment();
        let Some(bounds) = button.compute_bounds(&self.inner.tabstrip) else {
            return;
        };
        let target = reveal_target(
            adjustment.value(),
            adjustment.page_size(),
            f64::from(bounds.x()),
            f64::from(bounds.width()),
        );
        if (target - adjustment.value()).abs() > 0.5 {
            adjustment.set_value(target);
        }
    }

    fn tab_has_running_pane(&self, index: usize) -> bool {
        let ids = {
            let tabs = self.inner.tabs.borrow();
            tabs.get(index)
                .map(|state| state.tab.panes())
                .unwrap_or_default()
        };
        let panes = self.inner.panes.borrow();
        ids.iter()
            .any(|id| panes.get(id).is_some_and(TerminalPane::is_running))
    }

    fn other_tabs_have_running(&self, keep: usize) -> bool {
        let keep_id = {
            let tabs = self.inner.tabs.borrow();
            match tabs.get(keep) {
                Some(state) => state.id,
                None => return false,
            }
        };
        let ids: Vec<PaneId> = {
            let tabs = self.inner.tabs.borrow();
            tabs.iter()
                .filter(|state| state.id != keep_id)
                .flat_map(|state| state.tab.panes())
                .collect()
        };
        let panes = self.inner.panes.borrow();
        ids.iter()
            .any(|id| panes.get(id).is_some_and(TerminalPane::is_running))
    }

    fn window_has_running_pane(&self) -> bool {
        self.inner
            .panes
            .borrow()
            .values()
            .any(TerminalPane::is_running)
    }

    fn wire_close_guard(&self) {
        let this = self.clone();
        self.inner.window.window().connect_close_request(move |_| {
            if this.inner.closing.get() || !this.window_has_running_pane() {
                return glib::Propagation::Proceed;
            }
            this.confirm_running_close("Close Window?", |this| {
                this.inner.closing.set(true);
                this.inner.window.window().close();
            });
            glib::Propagation::Stop
        });
    }

    fn confirm_running_close(&self, title: &str, action: impl Fn(&Self) + 'static) {
        if let Some(existing) = self.inner.close_guard_dialog.borrow().as_ref() {
            existing.present();
            return;
        }
        let dialog = TupaiDialog::new(Some(self.inner.window.window()), title, 420, 190);
        dialog.set_min_size(360, 170);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 10);
        body.set_margin_top(10);
        body.set_margin_bottom(10);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let message = Label::new(Some("A command is still running — Close anyway?"));
        message.set_wrap(true);
        message.set_xalign(0.0);
        message.set_halign(Align::Start);
        body.append(&message);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let close = Button::with_label("Close");
        close.add_css_class("tupai-destructive");
        {
            let dialog = dialog.clone();
            let weak = Rc::downgrade(&self.inner);
            cancel.connect_clicked(move |_| {
                dialog.close();
                if let Some(inner) = weak.upgrade() {
                    *inner.close_guard_dialog.borrow_mut() = None;
                }
            });
        }
        {
            let dialog = dialog.clone();
            let this = self.clone();
            let action: Rc<dyn Fn(&TerminalWindow)> = Rc::new(action);
            close.connect_clicked(move |_| {
                dialog.close();
                *this.inner.close_guard_dialog.borrow_mut() = None;
                action(&this);
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            dialog.window().connect_close_request(move |_| {
                if let Some(inner) = weak.upgrade() {
                    *inner.close_guard_dialog.borrow_mut() = None;
                }
                glib::Propagation::Proceed
            });
        }
        dialog.add_action(&cancel);
        dialog.add_action(&close);
        *self.inner.close_guard_dialog.borrow_mut() = Some(dialog.clone());
        dialog.present();
    }

    fn wire_header(
        &self,
        add: &Button,
        split_h: &Button,
        split_v: &Button,
        search: &Button,
        zoom_out: &Button,
        zoom_reset: &Button,
        zoom_in: &Button,
    ) {
        {
            let this = self.clone();
            add.connect_clicked(move |_| this.new_tab(None));
        }
        {
            let this = self.clone();
            split_h.connect_clicked(move |_| this.split(SplitOrientation::Horizontal));
        }
        {
            let this = self.clone();
            split_v.connect_clicked(move |_| this.split(SplitOrientation::Vertical));
        }
        {
            let this = self.clone();
            search.connect_clicked(move |_| this.toggle_search());
        }
        {
            let this = self.clone();
            zoom_out.connect_clicked(move |_| this.zoom(-1.0));
        }
        {
            let this = self.clone();
            zoom_reset.connect_clicked(move |_| this.zoom(0.0));
        }
        {
            let this = self.clone();
            zoom_in.connect_clicked(move |_| this.zoom(1.0));
        }
    }

    /// Returns keyboard focus to the active pane when the blank part of the
    /// header is pressed.
    ///
    /// A click on the bar's background (or the empty run of the tab strip)
    /// targets no focusable control, so GTK leaves the window's focus widget
    /// wherever it was — a header button, or nothing at all after another
    /// window had keyboard focus. Typing then never reaches the terminal. The
    /// tab tree already names the pane to use ([`Self::active_pane`]), including
    /// the second half of a split, so the press simply hands it the focus.
    ///
    /// The handler sits at the capture phase and never claims the event:
    /// buttons, tabs, the search entry and the window controls keep their own
    /// press, click, drag and maximize handling, and the header's drag gesture
    /// is untouched.
    fn wire_header_focus(&self) {
        let header = self.inner.window.header().widget().clone();
        // Motion supplies widget-local coordinates; press events alone would
        // need a surface-to-widget conversion for the pick.
        let last = Rc::new(Cell::new(None::<(f64, f64)>));
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let last = last.clone();
            motion.connect_motion(move |_, x, y| last.set(Some((x, y))));
        }
        header.add_controller(motion);

        let press = gtk::EventControllerLegacy::new();
        press.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let weak = Rc::downgrade(&self.inner);
            let root = header.clone().upcast::<gtk::Widget>();
            press.connect_event(move |_, event| {
                if event.event_type() != gdk::EventType::ButtonPress {
                    return glib::Propagation::Proceed;
                }
                let Some(button) = event.downcast_ref::<gdk::ButtonEvent>() else {
                    return glib::Propagation::Proceed;
                };
                if button.button() != gdk::BUTTON_PRIMARY {
                    return glib::Propagation::Proceed;
                }
                let Some((x, y)) = last.get().or_else(|| event.position()) else {
                    return glib::Propagation::Proceed;
                };
                if press_hits_control(&root, x, y) {
                    return glib::Propagation::Proceed;
                }
                if let Some(inner) = weak.upgrade() {
                    TerminalWindow { inner }.focus_active_pane();
                }
                glib::Propagation::Proceed
            });
        }
        header.add_controller(press);
    }

    /// Hands keyboard focus to the tab's focused pane.
    fn focus_active_pane(&self) {
        if let Some(pane) = self.active_pane() {
            pane.focus();
        }
    }

    fn wire_search(&self, entry: &Entry, next: &Button, previous: &Button, close: &Button) {
        {
            let this = self.clone();
            entry.connect_changed(move |entry| {
                let query = entry.text().to_string();
                if let Some(pane) = this.active_pane() {
                    pane.set_search_query(&query);
                    this.inner.search_status.set_text(&pane.search_summary());
                }
            });
        }
        {
            let this = self.clone();
            entry.connect_activate(move |_| {
                if let Some(pane) = this.active_pane() {
                    pane.search_next();
                    this.inner.search_status.set_text(&pane.search_summary());
                }
            });
        }
        {
            let this = self.clone();
            next.connect_clicked(move |_| {
                if let Some(pane) = this.active_pane() {
                    pane.search_next();
                    this.inner.search_status.set_text(&pane.search_summary());
                }
            });
        }
        {
            let this = self.clone();
            previous.connect_clicked(move |_| {
                if let Some(pane) = this.active_pane() {
                    pane.search_previous();
                    this.inner.search_status.set_text(&pane.search_summary());
                }
            });
        }
        {
            let this = self.clone();
            close.connect_clicked(move |_| this.toggle_search());
        }
    }

    /// Window-level shortcuts. Terminal keys are handled by the pane; only
    /// combinations the shell must never see are captured here.
    fn wire_keys(&self) {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let this = self.clone();
            keys.connect_key_pressed(move |_, key, _, state| this.on_shortcut(key, state));
        }
        self.inner.window.window().add_controller(keys);
    }

    fn on_shortcut(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        use gdk::{Key, ModifierType};

        let ctrl = state.contains(ModifierType::CONTROL_MASK);
        let shift = state.contains(ModifierType::SHIFT_MASK);
        let alt = state.contains(ModifierType::ALT_MASK);

        // Escape closes the search bar without ever reaching the shell.
        if key == Key::Escape && self.inner.search_revealer.reveals_child() {
            self.toggle_search();
            return glib::Propagation::Stop;
        }
        if alt && !ctrl {
            if let Some(index) = digit_tab_index(key) {
                let len = self.inner.tabs.borrow().len();
                if index < len {
                    self.select_tab(index);
                }
                return glib::Propagation::Stop;
            }
        }
        if !ctrl {
            return glib::Propagation::Proceed;
        }

        if shift {
            // Pane focus moves in the split direction; the shell never sees
            // these, which keeps `Ctrl+Shift+Arrow` free for the window.
            let direction = match key {
                Key::Left => Some(Direction::Left),
                Key::Right => Some(Direction::Right),
                Key::Up => Some(Direction::Up),
                Key::Down => Some(Direction::Down),
                _ => None,
            };
            if let Some(direction) = direction {
                self.focus_direction(direction);
                return glib::Propagation::Stop;
            }
            match key {
                Key::t | Key::T => {
                    self.new_tab(None);
                    return glib::Propagation::Stop;
                }
                Key::w | Key::W => {
                    self.close_focused_pane();
                    return glib::Propagation::Stop;
                }
                Key::f | Key::F => {
                    self.toggle_search();
                    return glib::Propagation::Stop;
                }
                Key::c | Key::C => {
                    self.copy();
                    return glib::Propagation::Stop;
                }
                Key::v | Key::V => {
                    self.paste();
                    return glib::Propagation::Stop;
                }
                Key::d | Key::D => {
                    self.split(SplitOrientation::Horizontal);
                    return glib::Propagation::Stop;
                }
                Key::e | Key::E => {
                    self.split(SplitOrientation::Vertical);
                    return glib::Propagation::Stop;
                }
                Key::s | Key::S => {
                    self.toggle_smear();
                    return glib::Propagation::Stop;
                }
                Key::n | Key::N => {
                    let cwd = self.active_pane().and_then(|pane| pane.cwd());
                    if let Err(error) = crate::app::launch_new_window(cwd.as_deref()) {
                        eprintln!("delima-terminal: could not open a new window: {error}");
                    }
                    return glib::Propagation::Stop;
                }
                Key::k | Key::K => {
                    if let Some(pane) = self.active_pane() {
                        pane.clear_scrollback();
                    }
                    return glib::Propagation::Stop;
                }
                Key::Tab => {
                    self.focus_pane(false);
                    return glib::Propagation::Stop;
                }
                _ => {}
            }
        }

        match key {
            Key::comma => {
                self.toggle_preferences();
                glib::Propagation::Stop
            }
            Key::Tab => {
                self.focus_pane(true);
                glib::Propagation::Stop
            }
            Key::plus | Key::equal | Key::KP_Add => {
                self.zoom(1.0);
                glib::Propagation::Stop
            }
            Key::minus | Key::KP_Subtract => {
                self.zoom(-1.0);
                glib::Propagation::Stop
            }
            Key::_0 | Key::KP_0 => {
                self.zoom(0.0);
                glib::Propagation::Stop
            }
            // `OSC 133` prompt navigation. Alt is accepted as well, because a
            // shell or an input method may claim `Ctrl+Up`/`Ctrl+Down`.
            Key::Up if alt || !shift => {
                if let Some(pane) = self.active_pane() {
                    pane.jump_prompt(false);
                }
                glib::Propagation::Stop
            }
            Key::Down if alt || !shift => {
                if let Some(pane) = self.active_pane() {
                    pane.jump_prompt(true);
                }
                glib::Propagation::Stop
            }
            Key::Page_Up => {
                self.select_relative_tab(-1);
                glib::Propagation::Stop
            }
            Key::Page_Down => {
                self.select_relative_tab(1);
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    }
}

/// Maps `Alt+1`..`Alt+9` to a zero-based tab index.
fn digit_tab_index(key: gdk::Key) -> Option<usize> {
    use gdk::Key;

    match key {
        Key::_1 => Some(0),
        Key::_2 => Some(1),
        Key::_3 => Some(2),
        Key::_4 => Some(3),
        Key::_5 => Some(4),
        Key::_6 => Some(5),
        Key::_7 => Some(6),
        Key::_8 => Some(7),
        Key::_9 => Some(8),
        _ => None,
    }
}

/// Wraps a relative tab move inside a strip of `len` tabs.
fn relative_tab_index(active: usize, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let len = len as isize;
    let current = (active as isize).clamp(0, len - 1);
    Some((current + delta).rem_euclid(len) as usize)
}

/// Tab label: the shell's title, or a stable fallback.
/// Places the divider at `ratio` once the paned widget has a real size.
///
/// A `GtkPaned` starts at position 0, which collapses its first child to
/// nothing. The position is seeded on the first frame where the allocation is
/// meaningful, then the tick is removed so the user's drag always wins.
fn seed_divider(paned: &Paned, ratio: f64) {
    let ratio = ratio.clamp(0.1, 0.9);
    let seeded = std::rc::Rc::new(std::cell::Cell::new(false));
    paned.add_tick_callback(move |paned, _clock| {
        if seeded.get() {
            return gtk::glib::ControlFlow::Break;
        }
        let extent = match paned.orientation() {
            Orientation::Horizontal => paned.width(),
            _ => paned.height(),
        };
        if extent > 32 {
            paned.set_position((f64::from(extent) * ratio) as i32);
            seeded.set(true);
            return gtk::glib::ControlFlow::Break;
        }
        gtk::glib::ControlFlow::Continue
    });
}

/// Horizontal offset for one wheel notch over the tab strip.
///
/// A notch moves a quarter of the visible span (at least one tab), clamped to
/// the scrollable range so a wheel event can never overscroll.
fn wheel_target(value: f64, page: f64, lower: f64, upper: f64, dy: f64) -> f64 {
    let step = (page * 0.25).max(64.0);
    let max = (upper - page).max(lower);
    (value + dy * step).clamp(lower, max)
}

/// Offset that brings the span `start..start + width` fully into view.
///
/// Returns `value` when the span is already visible, so a settled strip never
/// queues a scroll.
fn reveal_target(value: f64, page: f64, start: f64, width: f64) -> f64 {
    if page <= 0.0 {
        return value;
    }
    if start < value {
        start
    } else if start + width > value + page {
        start + width - page
    } else {
        value
    }
}

fn tab_label(title: &str, index: usize) -> String {
    if title.trim().is_empty() {
        format!("Terminal {}", index + 1)
    } else {
        title.to_owned()
    }
}

/// Detaches `widget` through its parent container's own API.
///
/// Calling raw `widget.unparent()` on a child inside `GtkOverlay` leaves the
/// overlay's `child` reference pointing at `widget`; when that overlay is
/// later disposed, GTK tears `widget` back out of its *new* parent and collapses
/// the tab to zero height.
fn detach_from_parent(widget: &gtk::Widget) {
    let Some(parent) = widget.parent() else {
        return;
    };
    if let Ok(overlay) = parent.clone().downcast::<Overlay>()
        && overlay.child().as_ref() == Some(widget)
    {
        overlay.set_child(None::<&gtk::Widget>);
        return;
    }
    if let Ok(paned) = parent.clone().downcast::<Paned>() {
        if paned.start_child().as_ref() == Some(widget) {
            paned.set_start_child(None::<&gtk::Widget>);
            return;
        }
        if paned.end_child().as_ref() == Some(widget) {
            paned.set_end_child(None::<&gtk::Widget>);
            return;
        }
    }
    if let Ok(container) = parent.downcast::<GtkBox>() {
        container.remove(widget);
        return;
    }
    widget.unparent();
}

/// Window title: the pane title, or the application name.
fn display_title(title: &str) -> String {
    if title.trim().is_empty() {
        APP_NAME.to_owned()
    } else {
        format!("{title} — {APP_NAME}")
    }
}

impl std::fmt::Debug for TerminalWindow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TerminalWindow")
            .field("tabs", &self.inner.tabs.borrow().len())
            .field("active", &self.inner.active.borrow())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flush_title_timeout(win: &TerminalWindow, expected: &str) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if win
                .inner
                .tab_widgets
                .borrow()
                .first()
                .is_some_and(|widget| widget.label.text() == expected)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            win.inner.tab_widgets.borrow()[0].label.text(),
            expected,
            "coalesced title update did not land"
        );
    }

    #[test]
    fn tab_digit_and_relative_routing_helpers() {
        use gdk::Key;

        assert_eq!(digit_tab_index(Key::_1), Some(0));
        assert_eq!(digit_tab_index(Key::_9), Some(8));
        assert_eq!(digit_tab_index(Key::_0), None);

        assert_eq!(relative_tab_index(0, 3, 1), Some(1));
        assert_eq!(relative_tab_index(2, 3, 1), Some(0));
        assert_eq!(relative_tab_index(0, 3, -1), Some(2));
        assert_eq!(relative_tab_index(0, 0, 1), None);
        assert_eq!(relative_tab_index(9, 3, 1), Some(0));
    }

    #[test]
    fn tab_labels_fall_back_to_the_index() {
        assert_eq!(tab_label("", 0), "Terminal 1");
        assert_eq!(tab_label("   ", 2), "Terminal 3");
        assert_eq!(tab_label("nvim", 0), "nvim");
    }

    #[test]
    fn window_titles_carry_the_app_name() {
        assert_eq!(display_title(""), APP_NAME);
        assert_eq!(display_title("~/src"), "~/src — Terminal");
    }

    #[test]
    fn wheel_notches_scroll_within_the_strip() {
        // One notch down scrolls forward by a quarter page (min 64px).
        assert_eq!(wheel_target(0.0, 400.0, 0.0, 1000.0, 1.0), 100.0);
        assert_eq!(wheel_target(100.0, 400.0, 0.0, 1000.0, -1.0), 0.0);
        // Clamped at both ends.
        assert_eq!(wheel_target(0.0, 400.0, 0.0, 1000.0, -3.0), 0.0);
        assert_eq!(wheel_target(600.0, 400.0, 0.0, 1000.0, 9.0), 600.0);
        // A strip narrower than the viewport cannot scroll at all.
        assert_eq!(wheel_target(0.0, 500.0, 0.0, 300.0, 1.0), 0.0);
    }

    #[test]
    fn reveal_target_only_moves_a_hidden_tab() {
        // Already visible: no scroll.
        assert_eq!(reveal_target(0.0, 300.0, 40.0, 100.0), 0.0);
        // Hidden behind the start edge.
        assert_eq!(reveal_target(200.0, 300.0, 120.0, 60.0), 120.0);
        // Hidden past the end edge.
        assert_eq!(reveal_target(0.0, 300.0, 260.0, 100.0), 60.0);
        // An unallocated strip never scrolls.
        assert_eq!(reveal_target(42.0, 0.0, 10.0, 10.0), 42.0);
    }

    #[gtk::test]
    fn terminal_tools_use_bundled_symbolic_icons() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let path =
            std::env::temp_dir().join(format!("delima-term-icons-{}.conf", std::process::id()));
        let theme = ThemeManager::install_with_path(path.clone());
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        let icons = gtk::IconTheme::new();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/icons")
            .canonicalize()
            .unwrap();
        icons.set_search_path(&[root.as_path()]);
        icons.set_theme_name(Some("tupaicons"));

        let mut expected = HashMap::from([
            ("New Tab", "list-add-symbolic"),
            ("Split Right", "view-split-horizontal-symbolic"),
            ("Split Down", "view-split-vertical-symbolic"),
            ("Search", "edit-find-symbolic"),
            ("Preferences", "emblem-system-symbolic"),
            ("Zoom Out", "list-remove-symbolic"),
            ("Zoom In", "list-add-symbolic"),
            ("Next match", "pan-down-symbolic"),
            ("Previous match", "pan-up-symbolic"),
            ("Close search", "window-close-symbolic"),
        ]);
        let mut widgets = vec![win.window().clone().upcast::<gtk::Widget>()];
        while let Some(widget) = widgets.pop() {
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                widgets.push(current);
            }
            if !widget.has_css_class("delima-terminal-tool")
                || widget.has_css_class("delima-terminal-zoom-label")
            {
                continue;
            }
            let tooltip = widget.tooltip_text().unwrap();
            let action = tooltip.split(" (").next().unwrap();
            let name = expected.remove(action).expect("unexpected terminal tool");
            let actual = if let Some(menu) = widget.downcast_ref::<MenuButton>() {
                menu.icon_name()
            } else {
                widget.downcast_ref::<Button>().unwrap().icon_name()
            };
            assert_eq!(actual.as_deref(), Some(name), "{action}");
            let icon = icons.lookup_icon(
                name,
                &[],
                16,
                1,
                gtk::TextDirection::Ltr,
                gtk::IconLookupFlags::FORCE_SYMBOLIC,
            );
            let file = icon.file().and_then(|f| f.path()).expect(name);
            assert!(file.ends_with(format!("{name}.svg")), "{file:?}");
            assert!(
                file.starts_with(root.join("tupaicons/scalable")),
                "{file:?}"
            );
        }
        assert!(expected.is_empty(), "missing tools: {expected:?}");
        let _ = std::fs::remove_file(path);
    }

    #[gtk::test]
    fn tab_close_button_is_a_sibling_and_closes_the_tab() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!("delima-term-tab-close-{}.conf", std::process::id()))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        win.new_tab(None);
        assert_eq!(win.inner.tabs.borrow().len(), 2);

        let tab_widget = win
            .inner
            .tabstrip
            .first_child()
            .expect("first tab widget exists");
        let tab_box = tab_widget
            .clone()
            .downcast::<GtkBox>()
            .expect("tab is a Box, not a Button");
        assert!(tab_box.has_css_class("tupai-tab"));
        assert!(tab_box.has_css_class("delima-terminal-tab"));

        let mut close: Option<Button> = None;
        let mut child = tab_box.first_child();
        while let Some(widget) = child {
            if let Ok(button) = widget.clone().downcast::<Button>()
                && button.has_css_class("tupai-tab-close")
            {
                close = Some(button);
            }
            child = widget.next_sibling();
        }
        let close = close.expect("tab close button is a direct child of the tab Box");
        assert_eq!(
            close.parent().as_ref(),
            Some(tab_box.upcast_ref::<gtk::Widget>()),
            "close button must be a sibling of the title label, not nested in another Button"
        );

        close.emit_clicked();
        assert_eq!(
            win.inner.tabs.borrow().len(),
            1,
            "emit_clicked on the tab close button must close the tab"
        );
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn pane_title_updates_tab_label_in_place() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!("delima-term-tab-title-{}.conf", std::process::id()))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");

        let pane_id = win.inner.tabs.borrow()[0].tab.focus();
        let original_box = win.inner.tab_widgets.borrow()[0].root.clone();
        let original_ptr = original_box.as_ptr();

        for title in ["build", "build ...", "done"] {
            win.on_pane_title(pane_id, title.to_owned());
            flush_title_timeout(&win, title);
            let widgets = win.inner.tab_widgets.borrow();
            assert_eq!(
                widgets[0].root.as_ptr(),
                original_ptr,
                "tab row widget must be preserved across title updates"
            );
            assert_eq!(widgets[0].label.text(), title);
            assert_eq!(widgets[0].root.tooltip_text().as_deref(), Some(title));
        }

        // Adding a second tab keeps the first row's identity and updates its
        // click index so switching still targets the right tab.
        win.new_tab(None);
        assert_eq!(win.inner.tabs.borrow().len(), 2);
        let widgets = win.inner.tab_widgets.borrow();
        assert_eq!(widgets[0].root.as_ptr(), original_ptr);
        let first_index = widgets[0].index.get();
        assert_eq!(first_index, 0);
        let second_index = widgets[1].index.get();
        assert_eq!(second_index, 1);
        let first_label = widgets[0].label.clone();
        let second_close = widgets[1].close.clone();
        drop(widgets);

        win.on_pane_title(pane_id, "renamed".to_owned());
        flush_title_timeout(&win, "renamed");
        assert_eq!(first_label.text(), "renamed");
        assert_eq!(
            win.inner.tab_widgets.borrow()[0].root.as_ptr(),
            original_ptr
        );

        win.select_tab(0);
        assert_eq!(*win.inner.active.borrow(), 0);
        assert!(
            win.inner.tab_widgets.borrow()[0]
                .root
                .has_css_class("tupai-selected")
        );
        assert!(
            !win.inner.tab_widgets.borrow()[1]
                .root
                .has_css_class("tupai-selected")
        );

        second_close.emit_clicked();
        assert_eq!(win.inner.tabs.borrow().len(), 1);
        assert_eq!(win.inner.tab_widgets.borrow().len(), 1);
        assert_eq!(
            win.inner.tab_widgets.borrow()[0].root.as_ptr(),
            original_ptr
        );
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn rapid_titles_coalesce_without_rebuilding_widgets() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!(
                "delima-term-title-spam-{}.conf",
                std::process::id()
            ))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        let pane_id = win.inner.tabs.borrow()[0].tab.focus();
        let original_ptr = win.inner.tab_widgets.borrow()[0].root.as_ptr();
        let original_label_ptr = win.inner.tab_widgets.borrow()[0].label.as_ptr();

        win.on_pane_title(pane_id, "settled".to_owned());
        flush_title_timeout(&win, "settled");
        win.on_pane_title(pane_id, "settled".to_owned());
        assert!(
            win.inner.title_timeout.borrow().is_none(),
            "duplicate title must not schedule a refresh"
        );

        for index in 0..40 {
            win.on_pane_title(pane_id, format!("spam {index}"));
            assert_eq!(
                win.inner.tab_widgets.borrow()[0].root.as_ptr(),
                original_ptr,
                "title spam must never rebuild the tab row"
            );
            assert_eq!(
                win.inner.tab_widgets.borrow()[0].label.as_ptr(),
                original_label_ptr,
                "title spam must reuse the existing label"
            );
        }
        flush_title_timeout(&win, "spam 39");
        assert_eq!(
            win.inner.tab_widgets.borrow()[0].root.as_ptr(),
            original_ptr
        );
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn rename_override_wins_until_cleared() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!("delima-term-rename-{}.conf", std::process::id()))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        let pane_id = win.inner.tabs.borrow()[0].tab.focus();

        win.rename_tab(0, Some("Build".to_owned()));
        assert_eq!(win.inner.tab_widgets.borrow()[0].label.text(), "Build");

        win.on_pane_title(pane_id, "shell title".to_owned());
        flush_title_timeout(&win, "Build");
        assert_eq!(
            win.inner.tab_widgets.borrow()[0].label.text(),
            "Build",
            "shell titles must not override a custom tab name"
        );

        win.rename_tab(0, None);
        assert_eq!(
            win.inner.tab_widgets.borrow()[0].label.text(),
            "shell title"
        );
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn shortcuts_route_tabs_by_alt_digit_and_ctrl_page_keys() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!("delima-term-tab-keys-{}.conf", std::process::id()))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        win.new_tab(None);
        win.new_tab(None);
        assert_eq!(win.inner.tabs.borrow().len(), 3);

        win.select_tab(0);
        win.on_shortcut(gdk::Key::_2, gdk::ModifierType::ALT_MASK);
        assert_eq!(*win.inner.active.borrow(), 1);
        win.on_shortcut(gdk::Key::_9, gdk::ModifierType::ALT_MASK);
        assert_eq!(
            *win.inner.active.borrow(),
            1,
            "out-of-range Alt+9 is ignored"
        );

        let ctrl = gdk::ModifierType::CONTROL_MASK;
        win.on_shortcut(gdk::Key::Page_Down, ctrl);
        assert_eq!(*win.inner.active.borrow(), 2);
        win.on_shortcut(gdk::Key::Page_Down, ctrl);
        assert_eq!(*win.inner.active.borrow(), 0);
        win.on_shortcut(gdk::Key::Page_Up, ctrl);
        assert_eq!(*win.inner.active.borrow(), 2);
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn running_tab_close_guard_confirms_before_closing() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!(
                "delima-term-close-guard-{}.conf",
                std::process::id()
            ))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        win.new_tab(None);
        let pane_id = win.inner.tabs.borrow()[1].tab.focus();
        win.pane_for_test(pane_id)
            .expect("pane exists")
            .set_running_for_test(true);
        assert!(win.tab_has_running_pane(1));
        assert!(win.window_has_running_pane());

        win.close_tab(1);
        assert_eq!(
            win.inner.tabs.borrow().len(),
            2,
            "a running tab must wait for confirmation"
        );
        let dialog = win
            .inner
            .close_guard_dialog
            .borrow()
            .clone()
            .expect("confirmation dialog opens");
        let mut child = dialog.actions().first_child();
        let mut close_button = None;
        while let Some(widget) = child {
            if let Ok(button) = widget.clone().downcast::<Button>()
                && button.label().as_deref() == Some("Close")
            {
                close_button = Some(button);
            }
            child = widget.next_sibling();
        }
        close_button.expect("Close action exists").emit_clicked();
        assert_eq!(win.inner.tabs.borrow().len(), 1);
        assert!(win.inner.close_guard_dialog.borrow().is_none());
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn closing_split_pane_preserves_surviving_pane_inside_tab() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!("delima-term-split-{}.conf", std::process::id()))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        win.split(SplitOrientation::Horizontal);

        let pane_ids = win.inner.tabs.borrow()[0].tab.panes();
        assert_eq!(pane_ids.len(), 2);
        let survivor_id = pane_ids[0];
        let closed_id = pane_ids[1];

        win.close_pane(closed_id);

        let context = glib::MainContext::default();
        while context.pending() {
            let _ = context.iteration(false);
        }

        let survivor = win
            .inner
            .panes
            .borrow()
            .get(&survivor_id)
            .expect("surviving pane exists")
            .clone();
        let tab_root = win.inner.tabs.borrow()[0].root.clone();
        assert_eq!(win.inner.tabs.borrow()[0].tab.panes(), vec![survivor_id]);
        assert!(
            tab_root.first_child().is_some(),
            "tab root must retain surviving pane after closing split overlay"
        );
        assert_eq!(
            survivor.widget().parent().as_ref(),
            Some(tab_root.upcast_ref()),
            "surviving pane must stay parented to tab root after old GtkOverlay drops"
        );
        let _ = std::fs::remove_file(theme_path);
    }
    #[gtk::test]
    fn split_panes_store_their_own_titles_with_stable_tab_geometry() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!("delima-term-split-titles-{}.conf", std::process::id()))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        win.split(SplitOrientation::Horizontal);
        let panes = win.inner.tabs.borrow()[0].tab.panes();
        assert_eq!(panes.len(), 2);
        let (first, second) = (panes[0], panes[1]);
        assert_eq!(win.inner.tabs.borrow()[0].tab.focus(), second);
        let row = win.inner.tab_widgets.borrow()[0].root.clone();
        let row_ptr = row.as_ptr();
        let label = win.inner.tab_widgets.borrow()[0].label.clone();
        assert_eq!(label.width_chars(), 22);
        assert_eq!(label.max_width_chars(), 22);
        assert_eq!(label.ellipsize(), gtk::pango::EllipsizeMode::Middle);

        // A background pane's title is remembered without touching the visible
        // label or scheduling a refresh.
        win.on_pane_title(first, "first-pane-title".to_owned());
        assert!(win.inner.title_timeout.borrow().is_none());
        assert_eq!(win.inner.tab_widgets.borrow()[0].label.text(), "Terminal 1");

        win.on_pane_title(second, "second-pane-title".to_owned());
        flush_title_timeout(&win, "second-pane-title");
        assert_eq!(win.inner.tab_widgets.borrow()[0].root.as_ptr(), row_ptr);

        // Focusing the sibling shows its own title, not the last speaker's.
        win.focus_direction(Direction::Left);
        assert_eq!(win.inner.tabs.borrow()[0].tab.focus(), first);
        assert_eq!(win.inner.tab_widgets.borrow()[0].label.text(), "first-pane-title");

        // Long titles keep the same fixed label geometry and ellipsize.
        let long = "x".repeat(200);
        win.on_pane_title(first, long.clone());
        flush_title_timeout(&win, &long);
        assert_eq!(win.inner.tab_widgets.borrow()[0].root.as_ptr(), row_ptr);
        assert_eq!(win.inner.tab_widgets.borrow()[0].label.width_chars(), 22);
        assert_eq!(win.inner.tab_widgets.borrow()[0].label.max_width_chars(), 22);

        // Two panes emitting the same text keep independent entries.
        win.on_pane_title(first, "shared".to_owned());
        win.on_pane_title(second, "shared".to_owned());
        win.focus_direction(Direction::Right);
        flush_title_timeout(&win, "shared");
        assert_eq!(win.inner.tab_widgets.borrow()[0].label.text(), "shared");
        let _ = std::fs::remove_file(theme_path);
    }

    /// A blank header press hands keyboard focus back to the tab's focused pane.
    ///
    /// Clicking into another window and then clicking the terminal's empty
    /// header leaves no control owning the press, so without the handoff the
    /// focus widget is whatever it was (or none) and typing never reaches the
    /// terminal. The second half of a split must win because the tab tree, not
    /// widget order, names the active pane.
    #[gtk::test]
    fn blank_header_press_focuses_the_active_split_pane() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!(
                "delima-term-header-focus-{}.conf",
                std::process::id()
            ))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        win.split(SplitOrientation::Horizontal);
        let panes = win.pane_ids_for_test();
        assert_eq!(panes.len(), 2);

        // Splitting focuses the new pane, i.e. the second half of the split.
        let second = win.active_pane().expect("active pane");
        assert_eq!(second.id(), panes[1]);

        // What a click into another window leaves behind: no focus widget.
        gtk::prelude::GtkWindowExt::set_focus(win.window(), None::<&gtk::Widget>);
        assert!(gtk::prelude::RootExt::focus(win.window()).is_none());

        win.focus_active_pane();

        let focused = gtk::prelude::RootExt::focus(win.window()).expect("the pane took focus");
        assert_eq!(
            focused.as_ptr(),
            second.area().upcast_ref::<gtk::Widget>().as_ptr(),
            "focus must land on the split's focused pane, not the first pane"
        );
        assert_eq!(win.active_pane().expect("active pane").id(), panes[1]);
        let _ = std::fs::remove_file(theme_path);
    }

    /// An interactive header target keeps its own press.
    ///
    /// Buttons, the tab strip, the search entry and the window controls must
    /// never be treated as empty bar, or the focus handoff would steal their
    /// clicks; a label or a plain box is empty bar.
    #[gtk::test]
    fn header_control_predicate_keeps_controls_interactive() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() {
            return;
        }
        let root = GtkBox::new(Orientation::Vertical, 0);
        let button = Button::with_label("New Tab");
        let label = Label::new(Some("Title"));
        let wrapper = GtkBox::new(Orientation::Horizontal, 0);
        let nested = Button::from_icon_name("list-add-symbolic");
        wrapper.append(&nested);
        root.append(&button);
        root.append(&label);
        root.append(&wrapper);
        let root = root.upcast_ref::<gtk::Widget>();

        assert!(ancestor_is_header_control(
            button.clone().upcast::<gtk::Widget>(),
            root
        ));
        assert!(ancestor_is_header_control(
            nested.clone().upcast::<gtk::Widget>(),
            root
        ));
        assert!(!ancestor_is_header_control(
            label.clone().upcast::<gtk::Widget>(),
            root
        ));
        assert!(!ancestor_is_header_control((*root).clone(), root));
    }
}
