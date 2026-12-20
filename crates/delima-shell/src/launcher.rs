//! Start canvas (launcher): Windows 8.1-inspired Pinned groups + All Apps,
//! instant type-to-search, and an integrated Edit Applications pane.
//!
//! All of it lives inside one `gtk::Stack` so the `Super` overview never opens
//! another toplevel window (`Layer::Overlay` would cover it).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, Entry, FlowBox, FlowBoxChild, GestureClick, Grid, Label,
    Orientation, Overlay, Popover, PropagationPhase, ScrolledWindow, SearchEntry, Stack,
};

use crate::app_editor::{self, AppDraft};
use crate::desktop_apps::{DesktopApp, launch_exec};
use crate::launcher_store::{LauncherStore, StartGroup, TileSize};
use crate::panel::menu_button;
use crate::pin_state::PinState;
use crate::shell_ui::{install_menu_keyboard, label, surface_popover};

thread_local! {
    /// Shell-wide launch route installed by `ShellView`, so launcher clicks get
    /// launch tokens and placeholder feedback like every other entry point.
    static LAUNCH_HOOK: RefCell<Option<Rc<dyn Fn(&DesktopApp) -> bool>>> =
        const { RefCell::new(None) };
    /// Shell-wide clipboard copy route installed by `ShellView`. Returning
    /// `false` lets the launcher fall back to the GDK display clipboard.
    static COPY_HOOK: RefCell<Option<Rc<dyn Fn(&str) -> bool>>> =
        const { RefCell::new(None) };
    /// Shell-wide transient toast route installed by `ShellView`.
    static TOAST_HOOK: RefCell<Option<Rc<dyn Fn(&str, &str)>>> =
        const { RefCell::new(None) };
}

/// Installs the shell launch route used by launcher tile clicks.
pub(crate) fn set_launch_hook(hook: Rc<dyn Fn(&DesktopApp) -> bool>) {
    LAUNCH_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(hook);
    });
}

/// Installs the shell clipboard route used by the inline calculator.
pub(crate) fn set_copy_hook(hook: Rc<dyn Fn(&str) -> bool>) {
    COPY_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(hook);
    });
}

/// Installs the shell transient-toast route used for pin/unpin feedback.
pub(crate) fn set_toast_hook(hook: Rc<dyn Fn(&str, &str)>) {
    TOAST_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(hook);
    });
}

/// Shows a brief shell toast when the shell installed one.
fn notify_toast(title: &str, body: &str) {
    TOAST_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow().as_ref() {
            hook(title, body);
        }
    });
}

/// Copies text through the shell route, or the GDK clipboard when unavailable.
fn copy_text(text: &str) -> bool {
    let handled = COPY_HOOK.with(|slot| slot.borrow().as_ref().is_some_and(|hook| hook(text)));
    if handled {
        return true;
    }
    let Some(display) = gtk::gdk::Display::default() else {
        return false;
    };
    display.clipboard().set_text(text);
    true
}

/// Fixed dimensions of every Start/All Apps tile, in logical pixels.
const TILE_W: i32 = 96;
const TILE_H: i32 = 78;
/// Tile icon size.
const TILE_ICON: i32 = 44;
/// Wide featured tile icon size.
const WIDE_ICON: i32 = 28;
/// Row icon size in the editor list.
const EDIT_ICON: i32 = 20;

/// Pixels one discrete notch travels: a little over one 82px tile row, so a
/// long All Apps list scrolls crisply instead of creeping.
///
/// GTK normalizes a wheel event to `unit == Wheel`, `delta == 1.0` per notch
/// (the compositor's 15 continuous axis units arrive as one notch), so the
/// delta is scaled directly by this budget.
const WHEEL_NOTCH_PIXELS: f64 = 120.0;
/// Fraction of the remaining distance covered per 16ms glide tick.
const GLIDE_FRACTION: f64 = 0.34;

/// Event-driven editor opener installed by the edit page once its list exists.
type EditOpener = Rc<RefCell<Option<Rc<dyn Fn(&str)>>>>;
/// Verification probe writer installed by the layer-shell mount.
type ProbeWriter = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// Pixels a scroll event should move for `unit`/`delta`.
///
/// A discrete wheel notch arrives as `Wheel`/`1.0` and travels a whole tile
/// row; a high-resolution wheel's fraction stays proportional. Touchpad
/// (`Surface`) deltas are already in pixels and stay 1:1.
fn scroll_pixels(unit: gtk::gdk::ScrollUnit, delta: f64) -> f64 {
    match unit {
        gtk::gdk::ScrollUnit::Wheel => delta * WHEEL_NOTCH_PIXELS,
        _ => delta,
    }
}

/// One exponential ease-out step. `None` once the target is reached, which is
/// what lets the glide timer drop at rest (zero idle polling).
///
/// Kept as the fixed-16ms reference the frame-delta variant is tested
/// against; the running shell always uses the frame clock.
#[cfg(test)]
fn glide_step(current: f64, target: f64) -> Option<f64> {
    glide_step_for_delta(current, target, 16.0)
}

/// Frame-clock step: the same exponential chase, scaled by the actual frame
/// delta so a 30Hz or jittery frame clock moves the same distance per
/// millisecond instead of drifting against a fixed 16ms timer.
fn glide_step_for_delta(current: f64, target: f64, delta_ms: f64) -> Option<f64> {
    let remaining = target - current;
    if remaining.abs() < 0.5 {
        return None;
    }
    // Two 8ms frames cover the distance of one 16ms frame; a 64ms hitch must
    // not teleport the list, so the exponent is clamped.
    let frames = (delta_ms / 16.0).clamp(0.25, 4.0);
    let fraction = 1.0 - (1.0 - GLIDE_FRACTION).powf(frames);
    let step = remaining * fraction;
    // A full remaining distance for the last sub-pixel step avoids an endless
    // tail of 0.3px moves.
    Some(current + if step.abs() < 1.0 { remaining } else { step })
}

/// Smooth vertical wheel scrolling for a scroller.
///
/// Discrete notches move ~120px; continuous touchpad deltas stay 1:1. The
/// glide runs on the widget's `GdkFrameClock` tick callback, so every step is
/// one compositor frame and the callback removes itself as soon as the
/// adjustment reaches its target (zero idle wakeups at rest).
#[derive(Clone)]
struct ScrollGlide {
    scroller: ScrolledWindow,
    adjustment: gtk::Adjustment,
    target: Rc<Cell<f64>>,
    tick: Rc<RefCell<Option<gtk::TickCallbackId>>>,
    last_frame: Rc<Cell<i64>>,
}

impl ScrollGlide {
    fn new(scroller: &ScrolledWindow) -> Self {
        Self {
            scroller: scroller.clone(),
            adjustment: scroller.vadjustment(),
            target: Rc::new(Cell::new(0.0)),
            tick: Rc::new(RefCell::new(None)),
            last_frame: Rc::new(Cell::new(0)),
        }
    }

    /// Installs a capture-phase scroll controller, which stops the
    /// ScrolledWindow's own step-at-a-time handler from also running.
    fn install(&self, scroller: &ScrolledWindow) {
        let controller = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        controller.set_propagation_phase(PropagationPhase::Capture);
        let this = self.clone();
        controller.connect_scroll(move |controller, _dx, dy| {
            let pixels = scroll_pixels(controller.unit(), dy);
            if pixels == 0.0 {
                return gtk::glib::Propagation::Proceed;
            }
            this.scroll_by(pixels);
            gtk::glib::Propagation::Stop
        });
        scroller.add_controller(controller);
    }

    fn scroll_by(&self, pixels: f64) {
        let adjustment = &self.adjustment;
        let lower = adjustment.lower();
        let upper = (adjustment.upper() - adjustment.page_size()).max(lower);
        // While a glide is in flight, every new event (a wheel notch or a
        // stream of touchpad `Surface` deltas) extends the same target instead
        // of restarting the chase, so continuous input stays smooth.
        let base = if self.tick.borrow().is_some() {
            self.target.get()
        } else {
            adjustment.value()
        };
        self.target.set((base + pixels).clamp(lower, upper));
        self.arm();
    }

    fn arm(&self) {
        if self.tick.borrow().is_some() {
            return;
        }
        if (self.target.get() - self.adjustment.value()).abs() < 0.5 {
            return;
        }
        self.last_frame.set(0);
        let this = self.clone();
        let id = self
            .scroller
            .add_tick_callback(move |_widget, frame_clock| {
                let now = frame_clock.frame_time();
                let previous = this.last_frame.replace(now);
                let delta_ms = if previous <= 0 {
                    16.0
                } else {
                    ((now - previous) as f64 / 1000.0).clamp(1.0, 64.0)
                };
                match glide_step_for_delta(this.adjustment.value(), this.target.get(), delta_ms) {
                    Some(next) => {
                        this.adjustment.set_value(next);
                        gtk::glib::ControlFlow::Continue
                    }
                    None => {
                        this.adjustment.set_value(this.target.get());
                        this.last_frame.set(0);
                        *this.tick.borrow_mut() = None;
                        gtk::glib::ControlFlow::Break
                    }
                }
            });
        *self.tick.borrow_mut() = Some(id);
    }
}

/// Start pages of the launcher stack.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StartTab {
    Pinned,
    All,
}

impl StartTab {
    /// Page name inside the launcher stack.
    fn name(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::All => "all",
        }
    }
}

/// Cloneable state of the two Start pages.
///
/// Every render path goes through this type, so a store change rebuilds the
/// Pinned groups (header controls and empty-state fallback included) and the
/// All Apps grid identically. It also owns the selected tab, the search entry
/// and the segmented buttons, so the stack, the highlight and the
/// clear-search path can never disagree about which page is current.
#[derive(Clone)]
struct StartCanvas {
    stack: Stack,
    pinned_rows: GtkBox,
    all_grid: FlowBox,
    /// Fixed column count shared by every Start grid.
    columns: Rc<Cell<u32>>,
    /// Start Sheet scale in percent; drives tile and icon metrics.
    scale: Rc<Cell<u8>>,
    /// Per-group Pinned grids, re-packed when `set_columns` changes.
    pinned_grids: Rc<RefCell<Vec<Grid>>>,
    all_tiles: Rc<RefCell<Vec<(FlowBoxChild, DesktopApp)>>>,
    search: SearchEntry,
    /// Inline calculation card above the search results (hidden unless active).
    calc_banner: GtkBox,
    calc_label: Label,
    calc_copy: Button,
    calc_open: Button,
    /// Live calculation behind the banner, copied by Enter or the Copy button.
    calc: Rc<RefCell<Option<crate::calc_eval::CalcResult>>>,
    empty: Label,
    pinned_tab: Button,
    all_tab: Button,
    edit_button: Button,
    store: LauncherStore,
    pins: PinState,
    status: Label,
    apps: Rc<RefCell<Vec<DesktopApp>>>,
    /// Start tab `Done` returns to; search results and the Edit page never
    /// overwrite it.
    tab: Rc<Cell<StartTab>>,
    /// Opens the editor on one app; installed by `build_edit_page` once its
    /// list exists. Event-driven: context menus call it directly.
    edit_entry: EditOpener,
    /// Verification probe writer, installed by the layer-shell mount.
    probe: ProbeWriter,
    /// One deferred probe write is already scheduled.
    probe_armed: Rc<Cell<bool>>,
    /// Dismisses the `Super` overview after an app launches.
    on_close: Rc<dyn Fn()>,
}

impl StartCanvas {
    fn selected_tab(&self) -> StartTab {
        self.tab.get()
    }

    /// `(tile width, tile height, tile icon, wide icon)` for the active scale.
    fn tile_metrics(&self) -> (i32, i32, i32, i32) {
        let factor =
            f64::from(tupai::Appearance::clamp_launcher_scale(self.scale.get())) / 100.0;
        let scaled = |value: i32| (f64::from(value) * factor).round() as i32;
        (
            scaled(TILE_W),
            scaled(TILE_H),
            scaled(TILE_ICON),
            scaled(WIDE_ICON),
        )
    }

    /// Marks `tab` as highlighted without touching the remembered selection.
    fn highlight(&self, tab: StartTab) {
        set_segment_active(&self.pinned_tab, tab == StartTab::Pinned);
        set_segment_active(&self.all_tab, tab == StartTab::All);
    }

    /// Tracks `tab` as the selected Start tab; the stack keeps showing whatever
    /// page is on screen (search results, the Edit page).
    fn remember_tab(&self, tab: StartTab) {
        self.tab.set(tab);
        self.highlight(tab);
    }

    /// Shows `tab` and remembers it as the page `Done` returns to.
    fn select_tab(&self, tab: StartTab) {
        self.remember_tab(tab);
        self.show_page(tab.name());
    }

    /// A direct Pinned/All Apps click wins over a search query: the query is
    /// cleared first, then the clicked tab is selected, so the highlight and
    /// the visible page always agree.
    fn click_tab(&self, tab: StartTab) {
        if !self.search.text().is_empty() {
            self.search.set_text("");
        }
        self.select_tab(tab);
    }

    fn show_page(&self, page: &str) {
        self.stack.set_visible_child_name(page);
        self.notify_probe();
    }

    /// Schedules one deferred probe write after a page switch or a scroll:
    /// allocations and glide steps settle on the next main-loop turn. Rapid
    /// events coalesce into that single write.
    fn notify_probe(&self) {
        if self.probe_armed.replace(true) {
            return;
        }
        let canvas = self.clone();
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(16), move || {
            canvas.probe_armed.set(false);
            if let Some(write) = canvas.probe.borrow().clone() {
                write();
            }
        });
    }

    /// Clears the search query and restores the selected Start tab. Used by
    /// `Done`, `clear_search` and the drawer's close path.
    fn restore_tab(&self) {
        if !self.search.text().is_empty() {
            self.search.set_text("");
        }
        self.select_tab(self.selected_tab());
    }

    /// Installs the verification probe writer (one deferred write per page
    /// switch).
    fn set_probe(&self, write: Rc<dyn Fn()>) {
        *self.probe.borrow_mut() = Some(write);
    }

    /// Opens the integrated editor on `app_id` immediately, without polling.
    fn open_editor(&self, app_id: &str) {
        self.show_page("edit");
        if let Some(open) = self.edit_entry.borrow().clone() {
            open(app_id);
        }
    }

    /// Starts `app` and dismisses the overview.
    fn launch_app(&self, app: &DesktopApp) {
        launch(app);
        (self.on_close)();
    }

    /// Live apps, filtered to everything not hidden.
    fn visible_apps(&self) -> Vec<DesktopApp> {
        self.apps
            .borrow()
            .iter()
            .filter(|app| !self.store.is_hidden(&app.id))
            .cloned()
            .collect()
    }

    /// Applies the current query to the All Apps tiles. Returns whether any
    /// tile matched.
    fn filter_tiles(&self) -> bool {
        let needle = self.search.text().to_lowercase();
        let mut any = false;
        for (child, app) in self.all_tiles.borrow().iter() {
            let visible = needle.is_empty()
                || app.name.to_lowercase().contains(&needle)
                || app.id.to_lowercase().contains(&needle);
            child.set_visible(visible);
            any |= visible;
        }
        self.empty.set_visible(!any && !needle.is_empty());
        any
    }

    /// The calculator application, when installed in the launcher list.
    fn calculator_app(&self) -> Option<DesktopApp> {
        self.apps.borrow().iter().find_map(|app| {
            let id = app.id.to_ascii_lowercase();
            let exec_program = app
                .exec
                .split_whitespace()
                .next()
                .and_then(|word| word.rsplit('/').next())
                .unwrap_or_default();
            (id == "delima-calc"
                || exec_program == "delima-calc"
                || app.name.eq_ignore_ascii_case("calculator"))
            .then(|| app.clone())
        })
    }

    /// Updates the inline calculation card from the current query.
    fn update_calc(&self, query: &str) {
        match crate::calc_eval::eval_query(query) {
            Some(result) => {
                self.calc_label
                    .set_label(&format!("{} = {}", query.trim(), result.formatted));
                self.calc_banner.set_visible(true);
                self.calc_copy.set_visible(true);
                self.calc_open.set_visible(self.calculator_app().is_some());
                *self.calc.borrow_mut() = Some(result);
            }
            None => {
                self.calc_banner.set_visible(false);
                *self.calc.borrow_mut() = None;
            }
        }
    }

    /// Copies the active calculation result and reports it in the status line.
    fn copy_calc_result(&self) {
        let Some(result) = self.calc.borrow().clone() else {
            return;
        };
        if copy_text(&result.formatted) {
            self.status
                .set_label(&format!("Copied {} to clipboard.", result.formatted));
        } else {
            self.status.set_label(&format!(
                "Could not copy {} to clipboard.",
                result.formatted
            ));
        }
    }

    /// Instant type-to-search: a query always lands on the All Apps results
    /// (highlighted as such) while the selected Start tab stays remembered, so
    /// clearing the query restores that tab.
    fn apply_search(&self) {
        let text = self.search.text().to_string();
        let querying = !text.is_empty();
        self.status.set_label("");
        self.update_calc(&text);
        let _ = self.filter_tiles();
        if self.calc.borrow().is_some() {
            // The calculation card is the result; do not also claim that no
            // applications matched.
            self.empty.set_visible(false);
        }
        if querying {
            // Results are All Apps results, but the remembered Start tab is
            // untouched so clearing the query (or pressing Done) returns the
            // user to the tab they actually selected.
            self.highlight(StartTab::All);
            self.show_page(StartTab::All.name());
        } else {
            self.select_tab(self.selected_tab());
        }
    }

    /// (Re)renders the Pinned groups canvas.
    fn render_pinned(&self) {
        while let Some(child) = self.pinned_rows.first_child() {
            self.pinned_rows.remove(&child);
        }
        self.pinned_grids.borrow_mut().clear();
        let apps = self.visible_apps();
        let config = self.store.config();
        for group in &config.groups {
            let section = self.build_group_section(group, &apps);
            self.pinned_rows.append(&section);
        }
        if config.groups.is_empty() {
            self.pinned_rows.append(&label(
                "No Start groups yet. Use Edit to add one.",
                Some("tupai-dim"),
            ));
        }
    }

    /// One named group: header row (name, rename, remove, add) + calm tile grid.
    fn build_group_section(&self, group: &StartGroup, apps: &[DesktopApp]) -> GtkBox {
        let section = GtkBox::new(Orientation::Vertical, 6);
        section.add_css_class("tupai-start-group");

        let head = GtkBox::new(Orientation::Horizontal, 6);
        head.set_valign(Align::Center);
        let name = label(&group.name, Some("tupai-start-group-name"));
        name.set_halign(Align::Start);
        name.set_hexpand(true);
        head.append(&name);

        let rename = Button::from_icon_name("document-edit-symbolic");
        rename.add_css_class("tupai-start-group-btn");
        rename.set_tooltip_text(Some("Rename group"));
        {
            let store = self.store.clone();
            let group_id = group.id.clone();
            let current = group.name.clone();
            let anchor = rename.clone();
            rename.connect_clicked(move |_| {
                let store = store.clone();
                let group_id = group_id.clone();
                prompt_group_name(anchor.upcast_ref(), &current, move |name| {
                    store.rename_group(&group_id, &name);
                });
            });
        }
        head.append(&rename);

        let remove = Button::from_icon_name("user-trash-symbolic");
        remove.add_css_class("tupai-start-group-btn");
        remove.set_tooltip_text(Some("Remove group"));
        {
            let store = self.store.clone();
            let group_id = group.id.clone();
            remove.connect_clicked(move |_| {
                store.remove_group(&group_id);
            });
        }
        head.append(&remove);

        let add_app = Button::from_icon_name("list-add-symbolic");
        add_app.add_css_class("tupai-start-group-btn");
        add_app.set_tooltip_text(Some("Pin an app to this group"));
        {
            let store = self.store.clone();
            let group_id = group.id.clone();
            let apps: Vec<DesktopApp> = apps.to_vec();
            let anchor = add_app.clone();
            add_app.connect_clicked(move |_| {
                pick_app_for_group(anchor.upcast_ref(), &apps, &store, &group_id);
            });
        }
        head.append(&add_app);

        section.append(&head);

        let grid = Grid::new();
        grid.add_css_class("tupai-start-grid");
        // One tooltip per grid instead of one per tile: while scrolling, the
        // pointer crosses many children and per-tile tooltip bookkeeping
        // churns GTK's hover machinery. A grid-level tooltip still appears on
        // hover and keeps the verification's tooltip popup probe working.
        grid.set_tooltip_text(Some(&group.name));
        grid.set_column_homogeneous(true);
        grid.set_column_spacing(6);
        grid.set_row_spacing(8);
        grid.set_halign(Align::Fill);
        grid.set_hexpand(true);
        let columns = self.columns.get().clamp(4, 7) as i32;
        self.pinned_grids.borrow_mut().push(grid.clone());
        let tiles: Vec<_> = group
            .items
            .iter()
            .filter_map(|(id, size)| {
                apps.iter()
                    .find(|app| &app.id == id)
                    .map(|app| (app, *size))
            })
            .collect();
        for (index, col, row, span) in pinned_layout(tiles.iter().map(|(_, size)| *size), columns) {
            let (app, size) = tiles[index];
            let child = match size {
                TileSize::Compact => compact_tile(app, self),
                TileSize::Wide => wide_tile(app, self),
            };
            attach_start_context_menu(&child, app, self);
            grid.attach(&child, col, row, span, 1);
        }
        section.append(&grid);
        section
    }

    /// (Re)renders the alphabetical All Apps grid.
    fn render_all(&self) {
        while let Some(child) = self.all_grid.first_child() {
            self.all_grid.remove(&child);
        }
        self.all_tiles.borrow_mut().clear();
        let mut apps = self.visible_apps();
        apps.sort_by_key(|app| app.name.to_lowercase());
        for app in apps {
            let child = flat_tile(&app, self);
            attach_all_context_menu(&child, &app, self);
            self.all_grid.append(&child);
            self.all_tiles.borrow_mut().push((child, app));
        }
        // A store change while a query is active must not resurrect hidden
        // matches: re-apply the filter to the fresh tiles.
        let _ = self.filter_tiles();
    }

    /// Rebuilds both Start pages (store changes, Save/Reset/Delete).
    fn render_all_pages(&self) {
        self.render_pinned();
        self.render_all();
    }
}

/// App grid + search + context actions + Edit pane.
pub struct Launcher {
    root: GtkBox,
    canvas: StartCanvas,
    /// Focused tile scroll viewports.
    pinned_scroller: ScrolledWindow,
    all_scroller: ScrolledWindow,
    edit: EditPage,
}

impl Launcher {
    pub fn new(
        apps: Vec<DesktopApp>,
        store: LauncherStore,
        pins: PinState,
        on_settings: impl Fn() + 'static,
        on_close: impl Fn() + 'static,
    ) -> Self {
        let root = GtkBox::new(Orientation::Vertical, 10);
        root.add_css_class("tupai-launcher");

        let apps = Rc::new(RefCell::new(crate::desktop_apps::launcher_apps(apps)));

        // --- Header row: segmented Pinned/All Apps, search, Edit. -------
        let header = GtkBox::new(Orientation::Horizontal, 8);
        header.set_valign(Align::Center);

        let segmented = GtkBox::new(Orientation::Horizontal, 0);
        segmented.add_css_class("tupai-segmented");
        let pinned_tab = Button::with_label("Pinned");
        pinned_tab.add_css_class("tupai-segment");
        let all_tab = Button::with_label("All Apps");
        all_tab.add_css_class("tupai-segment");
        segmented.append(&pinned_tab);
        segmented.append(&all_tab);

        let search = SearchEntry::new();
        search.add_css_class("tupai-launcher-search");
        search.set_placeholder_text(Some("Search applications…"));
        search.set_hexpand(true);
        search.set_valign(Align::Center);
        search.update_property(&[gtk::accessible::Property::Label("Search applications")]);

        let edit = Button::from_icon_name("document-edit-symbolic");
        edit.add_css_class("tupai-register-btn");
        edit.set_valign(Align::Center);
        edit.set_tooltip_text(Some("Edit Applications"));
        edit.update_property(&[gtk::accessible::Property::Label("Edit Applications")]);

        header.append(&segmented);
        header.append(&search);
        header.append(&edit);

        // --- Start stack: Pinned / All Apps / Edit Apps. ---------------
        let stack = Stack::new();
        stack.set_vhomogeneous(true);
        stack.set_hhomogeneous(true);
        stack.add_css_class("tupai-launcher-stack");

        let pinned_rows = GtkBox::new(Orientation::Vertical, 12);
        pinned_rows.set_valign(Align::Start);
        let pinned_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .min_content_height(260)
            .propagate_natural_height(false)
            .kinetic_scrolling(false)
            .child(&pinned_rows)
            .build();
        stack.add_named(&pinned_scroller, Some(StartTab::Pinned.name()));

        let all_grid = FlowBox::new();
        all_grid.add_css_class("tupai-app-grid");
        all_grid.set_selection_mode(gtk::SelectionMode::None);
        all_grid.set_column_spacing(6);
        all_grid.set_row_spacing(6);
        all_grid.set_homogeneous(true);
        all_grid.set_halign(Align::Fill);
        all_grid.set_valign(Align::Start);
        all_grid.set_min_children_per_line(4);
        all_grid.set_max_children_per_line(4);
        let all_tiles = Rc::new(RefCell::new(Vec::new()));
        let all_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .min_content_height(260)
            .propagate_natural_height(false)
            .kinetic_scrolling(false)
            .child(&all_grid)
            .build();
        stack.add_named(&all_scroller, Some(StartTab::All.name()));

        // Scroll both long Start pages by whole tile rows per wheel notch,
        // with a short exponential glide instead of GTK's tiny default step.
        for scroller in [&pinned_scroller, &all_scroller] {
            ScrollGlide::new(scroller).install(scroller);
        }

        let calc_banner = GtkBox::new(Orientation::Horizontal, 8);
        calc_banner.add_css_class("tupai-calc-banner");
        calc_banner.set_valign(Align::Center);
        calc_banner.set_visible(false);
        let calc_icon = gtk::Image::from_icon_name("accessories-calculator-symbolic");
        calc_icon.add_css_class("tupai-calc-icon");
        let calc_label = label("", Some("tupai-calc-expr"));
        calc_label.set_hexpand(true);
        calc_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let calc_copy = Button::with_label("Copy");
        calc_copy.add_css_class("tupai-calc-action");
        calc_copy.set_valign(Align::Center);
        let calc_open = Button::with_label("Calculator");
        calc_open.add_css_class("tupai-calc-action");
        calc_open.set_valign(Align::Center);
        calc_open.set_visible(false);
        calc_banner.append(&calc_icon);
        calc_banner.append(&calc_label);
        calc_banner.append(&calc_copy);
        calc_banner.append(&calc_open);

        let empty = label("No matching applications.", Some("tupai-dim"));
        empty.set_halign(Align::Center);
        empty.set_valign(Align::Center);
        empty.set_visible(false);
        empty.set_can_target(false);

        let status = label("", Some("tupai-caption"));
        status.set_visible(true);
        status.set_size_request(-1, 18);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let stack_overlay = Overlay::new();
        stack_overlay.set_vexpand(true);
        stack_overlay.set_child(Some(&stack));
        stack_overlay.add_overlay(&empty);
        stack_overlay.set_measure_overlay(&empty, false);

        let canvas = StartCanvas {
            stack: stack.clone(),
            pinned_rows,
            all_grid,
            columns: Rc::new(Cell::new(4)),
            scale: Rc::new(Cell::new(tupai::Appearance::DEFAULT_LAUNCHER_SCALE)),
            pinned_grids: Rc::new(RefCell::new(Vec::new())),
            all_tiles,
            search: search.clone(),
            calc_banner: calc_banner.clone(),
            calc_label: calc_label.clone(),
            calc_copy: calc_copy.clone(),
            calc_open: calc_open.clone(),
            calc: Rc::new(RefCell::new(None)),
            empty: empty.clone(),
            pinned_tab: pinned_tab.clone(),
            all_tab: all_tab.clone(),
            edit_button: edit.clone(),
            store: store.clone(),
            pins: pins.clone(),
            status: status.clone(),
            apps,
            tab: Rc::new(Cell::new(StartTab::Pinned)),
            edit_entry: Rc::new(RefCell::new(None)),
            probe: Rc::new(RefCell::new(None)),
            probe_armed: Rc::new(Cell::new(false)),
            on_close: Rc::new(on_close),
        };

        let (edit_page, edit) = build_edit_page(&canvas, on_settings);
        stack.add_named(&edit_page, Some("edit"));

        root.append(&header);
        root.append(&calc_banner);
        root.append(&stack_overlay);
        root.append(&status);

        let launcher = Self {
            root,
            canvas,
            pinned_scroller,
            all_scroller,
            edit,
        };

        launcher.canvas.render_all_pages();
        launcher.canvas.select_tab(StartTab::Pinned);
        launcher.wire();
        launcher
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    pub fn focus_search(&self) {
        let apps = crate::desktop_apps::launcher_apps(crate::desktop_apps::load_apps());
        if *self.canvas.apps.borrow() != apps {
            *self.canvas.apps.borrow_mut() = apps;
            self.canvas.render_all_pages();
            (self.edit.rebuild)();
        }
        self.canvas.search.grab_focus();
    }

    /// Locks both Start viewports to one fixed content size.
    pub fn set_grid_viewport(&self, width: i32, height: i32) {
        let width = width.max(1);
        let height = height.max(1);
        for scroller in [&self.pinned_scroller, &self.all_scroller] {
            scroller.set_min_content_width(width);
            scroller.set_max_content_width(width);
            scroller.set_min_content_height(height);
            scroller.set_max_content_height(height);
        }
    }

    /// Applies the Launcher Scale and rebuilds both tile pages in place.
    ///
    /// Search text, selected tab, pins and groups survive: only the metrics
    /// change.
    pub fn set_scale(&self, percent: u8) {
        let percent = tupai::Appearance::clamp_launcher_scale(percent);
        if self.canvas.scale.replace(percent) == percent {
            return;
        }
        self.canvas.render_all_pages();
    }

    /// Widens the icon grid to use the available overview width (5-7 columns).
    pub fn set_columns(&self, columns: u32) {
        let columns = columns.clamp(4, 7);
        let previous = self.canvas.columns.replace(columns);
        self.canvas.all_grid.set_max_children_per_line(columns);
        self.canvas.all_grid.set_min_children_per_line(columns);
        if previous != columns {
            self.canvas.render_pinned();
        }
    }

    /// Clears the query and returns to the selected Start tab.
    pub fn clear_search(&self) {
        self.canvas.restore_tab();
    }

    /// The Edit Applications page widget inside the launcher stack.
    pub fn edit_page_widget(&self) -> Option<gtk::Widget> {
        self.canvas.stack.child_by_name("edit")
    }

    /// Named widgets the nested verification drives; coordinates are resolved
    /// against the overlay window by the probe writer.
    #[cfg_attr(not(feature = "layer-shell"), allow(dead_code))]
    pub fn probe_widgets(&self) -> Vec<(&'static str, gtk::Widget)> {
        const TILE_PROBES: [&str; 6] = [
            "tile-all-0",
            "tile-all-1",
            "tile-all-2",
            "tile-all-3",
            "tile-all-4",
            "tile-all-5",
        ];
        let mut widgets: Vec<(&'static str, gtk::Widget)> = vec![
            ("start-pinned", self.canvas.pinned_tab.clone().upcast()),
            ("start-all", self.canvas.all_tab.clone().upcast()),
            ("start-edit", self.canvas.edit_button.clone().upcast()),
            ("start-search", self.canvas.search.clone().upcast()),
            ("edit-done", self.edit.done.clone().upcast()),
        ];
        if let Some(row) = self.edit.list.first_child() {
            widgets.push(("edit-row-first", row.upcast()));
        }
        for (index, (child, _)) in self.canvas.all_tiles.borrow().iter().take(6).enumerate() {
            widgets.push((TILE_PROBES[index], child.clone().upcast()));
        }
        widgets
    }

    /// Calls `write` shortly after every launcher page switch (All Apps, Edit,
    /// Done, search results). The page-switch paths themselves trigger it: a
    /// size-preserving swap (Done → Start tab) does not reliably emit a surface
    /// layout, so GTK signals alone are not a safe trigger.
    pub fn watch_probe(&self, write: Rc<dyn Fn()>) {
        self.canvas.set_probe(write);
        // Scroll offsets are part of the probe, so a glide must refresh it
        // too; the 16ms coalescing keeps this to one write per frame.
        for scroller in [&self.pinned_scroller, &self.all_scroller] {
            let canvas = self.canvas.clone();
            scroller
                .vadjustment()
                .connect_value_changed(move |_| canvas.notify_probe());
        }
    }

    /// Shell-side truth of the launcher state, appended to the probe report.
    #[cfg_attr(not(feature = "layer-shell"), allow(dead_code))]
    pub fn probe_state(&self) -> String {
        let stack = &self.canvas.stack;
        let page = stack.visible_child_name().unwrap_or_default();
        let selected = self
            .edit
            .selected
            .borrow()
            .clone()
            .unwrap_or_else(|| "none".to_string());
        format!(
            "page {page}\ntab {}\nedit-selected {selected}\nscroll {:.0} {:.0}",
            self.canvas.selected_tab().name(),
            self.pinned_scroller.vadjustment().value(),
            self.all_scroller.vadjustment().value()
        )
    }

    fn wire(&self) {
        // Tab switching: a direct click clears any active query first, so the
        // segment highlight and the visible page stay in sync.
        {
            let canvas = self.canvas.clone();
            self.canvas.pinned_tab.connect_clicked(move |_| {
                canvas.click_tab(StartTab::Pinned);
            });
            let canvas = self.canvas.clone();
            self.canvas.all_tab.connect_clicked(move |_| {
                canvas.click_tab(StartTab::All);
            });
        }

        // Instant type-to-search across all visible apps: while a query is
        // active the All Apps page shows the filtered matches regardless of
        // the selected Start tab; clearing it restores that tab.
        {
            // `changed`, not `search-changed`: the latter is debounced by
            // GtkSearchEntry, and type-to-search must filter on the keystroke.
            let canvas = self.canvas.clone();
            self.canvas
                .search
                .connect_changed(move |_| canvas.apply_search());
        }
        {
            let canvas = self.canvas.clone();
            self.canvas.calc_copy.connect_clicked(move |_| {
                canvas.copy_calc_result();
            });
        }
        {
            let canvas = self.canvas.clone();
            self.canvas.calc_open.connect_clicked(move |_| {
                if let Some(app) = canvas.calculator_app() {
                    canvas.launch_app(&app);
                }
            });
        }
        {
            let canvas = self.canvas.clone();
            self.canvas.search.connect_activate(move |_| {
                // A live calculation wins over app launch: typing a math query
                // and pressing Enter copies its result instead of launching the
                // first alphabetical tile that happened to match.
                if canvas.calc.borrow().is_some() {
                    canvas.copy_calc_result();
                    return;
                }
                let app = canvas
                    .all_tiles
                    .borrow()
                    .iter()
                    .find(|(child, _)| child.is_visible())
                    .map(|(_, app)| app.clone());
                if let Some(app) = app {
                    canvas.launch_app(&app);
                }
            });
        }

        // Store mutations re-render both Start pages live.
        {
            let canvas = self.canvas.clone();
            self.canvas
                .store
                .connect_changed(move || canvas.render_all_pages());
        }

        // Edit opens the integrated Edit Applications page (same stack; the
        // overview must never open another toplevel under Layer::Overlay).
        {
            let canvas = self.canvas.clone();
            self.canvas.edit_button.connect_clicked(move |_| {
                canvas.show_page("edit");
            });
        }
    }
}

fn set_segment_active(button: &Button, active: bool) {
    if active {
        button.add_css_class("tupai-segment-active");
    } else {
        button.remove_css_class("tupai-segment-active");
    }
}

fn launch(app: &DesktopApp) {
    let handled = LAUNCH_HOOK.with(|slot| slot.borrow().as_ref().is_some_and(|hook| hook(app)));
    if handled {
        return;
    }
    if let Err(error) = launch_exec(&app.exec) {
        eprintln!("delima-shell: failed to launch {}: {error}", app.name);
    }
}

/// Immediate subtle feedback on a clicked launcher tile.
fn flash_launch_feedback(button: &Button) {
    button.add_css_class("tupai-launching");
    let weak = gtk::glib::clone::Downgrade::downgrade(button);
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(280), move || {
        if let Some(button) = weak.upgrade() {
            button.remove_css_class("tupai-launching");
        }
    });
}

/// Compact Start tile: icon + name (one fixed grid cell).
fn compact_tile(app: &DesktopApp, canvas: &StartCanvas) -> FlowBoxChild {
    let (tile_w, tile_h, tile_icon, _) = canvas.tile_metrics();
    let child = FlowBoxChild::new();
    child.set_size_request(tile_w, tile_h);
    child.set_hexpand(true);
    child.set_halign(Align::Fill);

    let button = Button::new();
    button.add_css_class("tupai-app-tile");
    button.set_size_request(tile_w, tile_h);
    button.set_hexpand(true);
    button.set_halign(Align::Fill);
    button.update_property(&[gtk::accessible::Property::Label(&app.name)]);

    let content = GtkBox::new(Orientation::Vertical, 4);
    content.set_halign(Align::Fill);
    content.set_valign(Align::Center);
    let icon = crate::panel::app_icon(&app.icon, tile_icon);
    icon.set_halign(Align::Center);
    let name = Label::new(Some(&app.name));
    name.set_halign(Align::Fill);
    name.set_xalign(0.5);
    name.set_justify(gtk::Justification::Center);
    name.set_wrap(true);
    name.set_width_chars(1);
    name.set_max_width_chars(1);
    name.set_lines(2);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.add_css_class("tupai-app-tile-name");
    content.append(&icon);
    content.append(&name);

    button.set_child(Some(&content));
    {
        let app = app.clone();
        let canvas = canvas.clone();
        let feedback = button.clone();
        button.connect_clicked(move |_| {
            flash_launch_feedback(&feedback);
            canvas.launch_app(&app);
        });
    }
    child.set_child(Some(&button));
    child
}

/// Wide featured Start tile: calm glass card with icon, title, exec subtitle.
fn wide_tile(app: &DesktopApp, canvas: &StartCanvas) -> FlowBoxChild {
    let (tile_w, tile_h, _, wide_icon) = canvas.tile_metrics();
    let wide_width = (tile_w * 2) + 6;
    let child = FlowBoxChild::new();
    child.add_css_class("tupai-start-wide-child");
    child.set_size_request(wide_width, tile_h);
    child.set_halign(Align::Fill);
    child.set_hexpand(true);

    let button = Button::new();
    button.add_css_class("tupai-start-wide");
    button.update_property(&[gtk::accessible::Property::Label(&app.name)]);
    button.set_size_request(wide_width, tile_h);
    button.set_halign(Align::Fill);
    button.set_hexpand(true);

    let content = GtkBox::new(Orientation::Horizontal, 10);
    content.set_halign(Align::Fill);
    content.set_valign(Align::Center);
    content.set_hexpand(true);
    let icon = crate::panel::app_icon(&app.icon, wide_icon);
    icon.set_valign(Align::Center);
    let text = GtkBox::new(Orientation::Vertical, 2);
    text.set_valign(Align::Center);
    text.set_hexpand(true);
    let name = Label::new(Some(&app.name));
    name.add_css_class("tupai-start-wide-name");
    let subtitle = label(first_exec_word(&app.exec), Some("tupai-start-wide-sub"));
    // Let the span determine the available text width, never the reverse.
    for line in [&name, &subtitle] {
        line.set_halign(Align::Fill);
        line.set_xalign(0.0);
        line.set_hexpand(true);
        line.set_ellipsize(gtk::pango::EllipsizeMode::End);
        line.set_width_chars(1);
        line.set_max_width_chars(1);
    }
    text.append(&name);
    text.append(&subtitle);
    content.append(&icon);
    content.append(&text);

    button.set_child(Some(&content));
    {
        let app = app.clone();
        let canvas = canvas.clone();
        let feedback = button.clone();
        button.connect_clicked(move |_| {
            flash_launch_feedback(&feedback);
            canvas.launch_app(&app);
        });
    }
    child.set_child(Some(&button));
    child
}

/// The program name of an `Exec` line for the wide tile subtitle.
fn first_exec_word(exec: &str) -> &str {
    exec.split_whitespace()
        .find(|word| !word.starts_with('%'))
        .unwrap_or(exec)
}

/// All Apps tile: flat, GNOME-density (icon + name, no chrome).
fn flat_tile(app: &DesktopApp, canvas: &StartCanvas) -> FlowBoxChild {
    compact_tile(app, canvas)
}

/// Context menu (Start tiles): panel pin, Start pin/size, edit entry, hide.
fn attach_start_context_menu(child: &impl IsA<gtk::Widget>, app: &DesktopApp, canvas: &StartCanvas) {
    let click = GestureClick::new();
    click.set_button(gtk::gdk::BUTTON_SECONDARY);
    click.set_propagation_phase(PropagationPhase::Capture);

    let app = app.clone();
    let canvas = canvas.clone();
    click.connect_pressed(move |gesture, _n, x, y| {
        if let Some(widget) = gesture.widget() {
            show_start_context_menu(&widget, &app, &canvas, x, y);
        }
    });
    child.add_controller(click);
}

/// Context menu (All Apps tiles): pin to Start, pin to panel, edit, hide.
fn attach_all_context_menu(child: &FlowBoxChild, app: &DesktopApp, canvas: &StartCanvas) {
    let click = GestureClick::new();
    click.set_button(gtk::gdk::BUTTON_SECONDARY);
    click.set_propagation_phase(PropagationPhase::Capture);

    let app = app.clone();
    let canvas = canvas.clone();
    click.connect_pressed(move |gesture, _n, x, y| {
        if let Some(widget) = gesture.widget() {
            show_all_context_menu(&widget, &app, &canvas, x, y);
        }
    });
    child.add_controller(click);
}

fn show_start_context_menu(
    anchor: &gtk::Widget,
    app: &DesktopApp,
    canvas: &StartCanvas,
    x: f64,
    y: f64,
) {
    let pins = canvas.pins.clone();
    let store = canvas.store.clone();
    let status = canvas.status.clone();
    let popover = surface_popover("tupai-context-menu");
    popover.set_parent(anchor);

    let content = GtkBox::new(Orientation::Vertical, 2);
    install_menu_keyboard(&popover, &content);

    let title = label(&app.name, Some("tupai-popover-key"));
    title.set_margin_bottom(4);
    content.append(&title);

    let pinned = pins.is_pinned(&app.id);
    let pin_label = if pinned {
        "Unpin from Bottom Panel"
    } else {
        "Pin to Bottom Panel"
    };
    let panel_button = menu_button(pin_label, "view-pin-symbolic");
    {
        let pins = pins.clone();
        let app = app.clone();
        let status = status.clone();
        let popover = popover.clone();
        panel_button.connect_clicked(move |_| {
            let was = pins.is_pinned(&app.id);
            let now = pins.toggle_pin(&app);
            report_panel_pin(&status, &app, was, now);
            popover.popdown();
        });
    }
    content.append(&panel_button);

    let unpinned = store.config().group_of(&app.id).is_none();
    let start_label = if unpinned {
        "Pin to Start…"
    } else {
        "Unpin from Start"
    };
    let start_button = menu_button(start_label, "view-grid-symbolic");
    {
        let store = store.clone();
        let app = app.clone();
        // The picker must hang off the tile, not off `start_button`: closing
        // this menu unmaps every child, which would unmap the picker with it.
        let menu_anchor = anchor.clone();
        let status = status.clone();
        let popover = popover.clone();
        start_button.connect_clicked(move |_| {
            popover.popdown();
            if unpinned {
                pick_group_then_pin(
                    &menu_anchor,
                    store.clone(),
                    app.clone(),
                    status.clone(),
                    x,
                    y,
                );
            } else {
                store.unpin_from_groups(&app.id);
            }
        });
    }
    content.append(&start_button);

    if !unpinned {
        let current = store.config().tile_size(&app.id).unwrap_or_default();
        let next = match current {
            TileSize::Compact => TileSize::Wide,
            TileSize::Wide => TileSize::Compact,
        };
        let size_label = match current {
            TileSize::Compact => "Make Wide Tile",
            TileSize::Wide => "Make Compact Tile",
        };
        let size_button = menu_button(size_label, "view-fullscreen-symbolic");
        {
            let store = store.clone();
            let app = app.clone();
            let popover = popover.clone();
            size_button.connect_clicked(move |_| {
                store.set_tile_size(&app.id, next);
                popover.popdown();
            });
        }
        content.append(&size_button);
    }

    let edit_button = menu_button("Edit Entry…", "document-edit-symbolic");
    {
        let popover = popover.clone();
        let canvas = canvas.clone();
        let target = app.id.clone();
        edit_button.connect_clicked(move |_| {
            canvas.open_editor(&target);
            popover.popdown();
        });
    }
    content.append(&edit_button);

    let hide_button = menu_button("Hide from Launcher", "window-close-symbolic");
    {
        let store = store.clone();
        let app = app.clone();
        let status = status.clone();
        let popover = popover.clone();
        hide_button.connect_clicked(move |_| {
            store.set_hidden(&app.id, true);
            status.set_label(&format!("Hid {} from the launcher.", app.name));
            status.set_visible(true);
            popover.popdown();
        });
    }
    content.append(&hide_button);

    finish_popover(&popover, content, x, y);
}

fn show_all_context_menu(
    anchor: &gtk::Widget,
    app: &DesktopApp,
    canvas: &StartCanvas,
    x: f64,
    y: f64,
) {
    let pins = canvas.pins.clone();
    let store = canvas.store.clone();
    let status = canvas.status.clone();
    let popover = surface_popover("tupai-context-menu");
    popover.set_parent(anchor);

    let content = GtkBox::new(Orientation::Vertical, 2);
    install_menu_keyboard(&popover, &content);

    let title = label(&app.name, Some("tupai-popover-key"));
    title.set_margin_bottom(4);
    content.append(&title);

    let start_button = menu_button("Pin to Start…", "view-grid-symbolic");
    {
        let store = store.clone();
        let app = app.clone();
        // Anchor the picker to the tile, then close this menu: a child anchor
        // would be unmapped by the popdown below.
        let menu_anchor = anchor.clone();
        let status = status.clone();
        let popover = popover.clone();
        start_button.connect_clicked(move |_| {
            popover.popdown();
            pick_group_then_pin(
                &menu_anchor,
                store.clone(),
                app.clone(),
                status.clone(),
                x,
                y,
            );
        });
    }
    content.append(&start_button);

    let pinned = pins.is_pinned(&app.id);
    let pin_label = if pinned {
        "Unpin from Bottom Panel"
    } else {
        "Pin to Bottom Panel"
    };
    let panel_button = menu_button(pin_label, "view-pin-symbolic");
    {
        let pins = pins.clone();
        let app = app.clone();
        let status = status.clone();
        let popover = popover.clone();
        panel_button.connect_clicked(move |_| {
            let was = pins.is_pinned(&app.id);
            let now = pins.toggle_pin(&app);
            report_panel_pin(&status, &app, was, now);
            popover.popdown();
        });
    }
    content.append(&panel_button);

    let edit_button = menu_button("Edit Entry…", "document-edit-symbolic");
    {
        let popover = popover.clone();
        let canvas = canvas.clone();
        let target = app.id.clone();
        edit_button.connect_clicked(move |_| {
            canvas.open_editor(&target);
            popover.popdown();
        });
    }
    content.append(&edit_button);

    let hide_button = menu_button("Hide from Launcher", "window-close-symbolic");
    {
        let store = store.clone();
        let app = app.clone();
        let status = status.clone();
        let popover = popover.clone();
        hide_button.connect_clicked(move |_| {
            store.set_hidden(&app.id, true);
            status.set_label(&format!("Hid {} from the launcher.", app.name));
            status.set_visible(true);
            popover.popdown();
        });
    }
    content.append(&hide_button);

    finish_popover(&popover, content, x, y);
}

/// Status line after a panel pin toggle, including the refused-full case.
///
/// `toggle_pin` returns the post-state, which is also `false` when the panel is
/// already full; only `was` tells the two apart.
fn pin_message(app: &DesktopApp, was_pinned: bool, now_pinned: bool) -> String {
    match (was_pinned, now_pinned) {
        (false, true) => format!("Pinned {} to the panel.", app.name),
        (true, false) => format!("Unpinned {} from the panel.", app.name),
        _ => format!(
            "The panel is full ({}) — unpin an app first.",
            PinState::MAX_PINNED
        ),
    }
}

/// Reports a panel pin: success is a brief toast, a refusal stays inline.
fn report_panel_pin(status: &Label, app: &DesktopApp, was_pinned: bool, now_pinned: bool) {
    match (was_pinned, now_pinned) {
        (false, true) => {
            notify_toast("Pinned to panel", &format!("{} is now pinned.", app.name));
            status.set_label("");
        }
        (true, false) => {
            notify_toast(
                "Unpinned from panel",
                &format!("{} was unpinned.", app.name),
            );
            status.set_label("");
        }
        _ => {
            status.set_label(&pin_message(app, was_pinned, now_pinned));
            status.set_visible(true);
        }
    }
}

/// Reports a Start-group pin: success is a brief toast, "already there" stays
/// inline so the user can see why nothing changed.
fn report_group_pin(status: &Label, app: &DesktopApp, group: &str, pinned: bool) {
    if pinned {
        notify_toast(
            "Pinned to Start",
            &format!("{} is now in {group}.", app.name),
        );
        status.set_label("");
    } else {
        status.set_label(&group_pin_message(app, group, pinned));
        status.set_visible(true);
    }
}

fn finish_popover(popover: &Popover, content: GtkBox, x: f64, y: f64) {
    popover.set_child(Some(&content));
    let rect = gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1);
    popover.set_pointing_to(Some(&rect));
    tupai::context_menu::present(popover, &content);
}

/// Small popover asking for a group name, then calling `commit`.
fn prompt_group_name(anchor: &gtk::Widget, current: &str, commit: impl Fn(String) + 'static) {
    let commit = Rc::new(commit);
    let popover = surface_popover("tupai-confirm");
    popover.set_parent(anchor);

    let content = GtkBox::new(Orientation::Vertical, 6);
    let entry = Entry::new();
    entry.set_text(current);
    entry.set_placeholder_text(Some("Group name"));
    entry.add_css_class("tupai-launcher-search");
    entry.set_width_chars(16);
    let buttons = GtkBox::new(Orientation::Horizontal, 6);
    buttons.set_halign(Align::End);
    let cancel = Button::with_label("Cancel");
    cancel.add_css_class("tupai-flat");
    cancel.set_focusable(false);
    let ok = Button::with_label("Save");
    ok.add_css_class("tupai-primary");
    ok.set_focusable(false);
    buttons.append(&cancel);
    buttons.append(&ok);
    content.append(&entry);
    content.append(&buttons);
    popover.set_child(Some(&content));

    {
        let popover = popover.clone();
        cancel.connect_clicked(move |_| popover.popdown());
    }
    let submit = {
        let popover = popover.clone();
        let entry = entry.clone();
        let commit = commit.clone();
        move || {
            let name = entry.text().trim().to_string();
            if !name.is_empty() {
                commit(name);
            }
            popover.popdown();
        }
    };
    {
        let submit = submit.clone();
        ok.connect_clicked(move |_| submit());
    }
    {
        let submit = submit.clone();
        entry.connect_activate(move |_| submit());
    }

    popover.popup();
    entry.grab_focus();
}

/// Builds the Pin to Start group picker: one row per group plus `New Group`.
fn build_group_picker(store: LauncherStore, app: DesktopApp, status: Label) -> (Popover, GtkBox) {
    let popover = surface_popover("tupai-context-menu");

    let content = GtkBox::new(Orientation::Vertical, 2);
    install_menu_keyboard(&popover, &content);
    let title = label("Pin to Start group", Some("tupai-popover-key"));
    title.set_margin_bottom(4);
    content.append(&title);

    for group in store.config().groups {
        let button = menu_button(&group.name, "view-grid-symbolic");
        let store = store.clone();
        let app = app.clone();
        let status = status.clone();
        let group_id = group.id.clone();
        let group_name = group.name.clone();
        let popover = popover.clone();
        button.connect_clicked(move |_| {
            let pinned = store.pin_to_group(&group_id, &app.id);
            report_group_pin(&status, &app, &group_name, pinned);
            popover.popdown();
        });
        content.append(&button);
    }

    let new_group = menu_button("New Group", "list-add-symbolic");
    {
        let store = store.clone();
        let app = app.clone();
        let status = status.clone();
        let popover = popover.clone();
        new_group.connect_clicked(move |_| {
            if let Some(id) = store.add_group("New Group") {
                let name = format!("Group {}", store.config().groups.len());
                store.rename_group(&id, &name);
                let pinned = store.pin_to_group(&id, &app.id);
                report_group_pin(&status, &app, &name, pinned);
            }
            popover.popdown();
        });
    }
    content.append(&new_group);

    (popover, content)
}

/// Popover listing groups (plus `New Group`), pinning `app` to the pick.
///
/// `anchor` is the launcher tile, never a row of the menu that opened this
/// picker: the caller pops that menu down first, which would unmap a child
/// anchor before the picker could map.
fn pick_group_then_pin(
    anchor: &gtk::Widget,
    store: LauncherStore,
    app: DesktopApp,
    status: Label,
    x: f64,
    y: f64,
) {
    let (popover, content) = build_group_picker(store, app, status);
    popover.set_parent(anchor);
    finish_popover(&popover, content, x, y);
}

/// Status line after a Start-group pick, including the already-pinned case.
fn group_pin_message(app: &DesktopApp, group: &str, pinned: bool) -> String {
    if pinned {
        format!("Pinned {} to {group}.", app.name)
    } else {
        format!("{} is already in {group}.", app.name)
    }
}

/// Popover listing every visible app, pinning the pick to `group_id`.
fn pick_app_for_group(
    anchor: &gtk::Widget,
    apps: &[DesktopApp],
    store: &LauncherStore,
    group_id: &str,
) {
    let popover = surface_popover("tupai-context-menu");
    popover.set_parent(anchor);

    let content = GtkBox::new(Orientation::Vertical, 2);
    install_menu_keyboard(&popover, &content);
    let title = label("Add app to group", Some("tupai-popover-key"));
    title.set_margin_bottom(4);
    content.append(&title);

    let list = GtkBox::new(Orientation::Vertical, 2);
    for app in apps.iter().filter(|app| !store.is_hidden(&app.id)) {
        let button = menu_button(&app.name, "application-x-executable-symbolic");
        let store = store.clone();
        let app_id = app.id.clone();
        let group_id = group_id.to_string();
        let popover = popover.clone();
        button.connect_clicked(move |_| {
            store.pin_to_group(&group_id, &app_id);
            popover.popdown();
        });
        list.append(&button);
    }
    // Complete, not truncated: every visible app is reachable inside a bounded
    // scroll viewport instead of a 24-entry cutoff.
    let scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .kinetic_scrolling(false)
        .max_content_height(300)
        .propagate_natural_height(true)
        .child(&list)
        .build();
    content.append(&scroller);

    popover.set_child(Some(&content));
    tupai::context_menu::present(&popover, &content);
}

// ------------------------------------------------------------------- editor
//
// The Edit Applications page lives on the same `gtk::Stack`. `EditPage` hands
// the page's Done button, list and selection back to the launcher, which
// installs the context menu's "Edit Entry…" opener on the canvas. Both paths
// are pure callbacks: no timer polling anywhere.

/// Handles into the integrated editor, kept for the probe.
struct EditPage {
    rebuild: Rc<dyn Fn()>,
    done: Button,
    #[cfg_attr(not(feature = "layer-shell"), allow(dead_code))]
    list: gtk::ListBox,
    selected: Rc<RefCell<Option<String>>>,
}

/// Builds the integrated Edit Applications page: searchable hide/unhide list
/// on the left, a KDE-style editor form on the right, `+ New App`, `Done`.
fn build_edit_page(canvas: &StartCanvas, on_settings: impl Fn() + 'static) -> (GtkBox, EditPage) {
    let apps = canvas.apps.clone();
    let store = canvas.store.clone();
    let pins = canvas.pins.clone();

    let page = GtkBox::new(Orientation::Vertical, 8);
    page.add_css_class("tupai-edit-page");

    let head = GtkBox::new(Orientation::Horizontal, 8);
    head.set_valign(Align::Center);
    let title = label("Edit Applications", Some("tupai-card-title"));
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    head.append(&title);
    let new_app = Button::with_label("+ New App");
    new_app.add_css_class("tupai-flat");
    let done = Button::with_label("Done");
    done.add_css_class("tupai-primary");
    head.append(&new_app);
    head.append(&done);
    page.append(&head);

    let columns = GtkBox::new(Orientation::Horizontal, 12);
    columns.set_vexpand(true);

    // --- Left: searchable list of every app (hidden ones included). ----
    let left = GtkBox::new(Orientation::Vertical, 6);
    left.set_size_request(300, -1);
    let list_search = SearchEntry::new();
    list_search.set_placeholder_text(Some("Filter apps…"));
    list_search.add_css_class("tupai-launcher-search");
    list_search.update_property(&[gtk::accessible::Property::Label("Filter apps")]);
    left.append(&list_search);

    let list = gtk::ListBox::new();
    list.add_css_class("tupai-app-list");
    list.set_selection_mode(gtk::SelectionMode::Single);
    let list_scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .min_content_height(280)
        .propagate_natural_height(false)
        .kinetic_scrolling(false)
        .child(&list)
        .build();
    left.append(&list_scroller);
    columns.append(&left);

    // --- Right: editor form. ------------------------------------------
    let form = GtkBox::new(Orientation::Vertical, 8);
    form.add_css_class("tupai-edit-form");
    form.set_hexpand(true);
    let form_scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .min_content_height(280)
        .propagate_natural_height(false)
        .kinetic_scrolling(false)
        .child(&form)
        .build();
    columns.append(&form_scroller);
    page.append(&columns);

    let row_entries = Rc::new(RefCell::new(Vec::<(String, gtk::ListBoxRow)>::new()));
    let selected = Rc::new(RefCell::new(None::<String>));

    // Editor fields.
    let name_entry = Entry::new();
    let exec_entry = Entry::new();
    let icon_entry = Entry::new();
    let categories_entry = Entry::new();

    for (caption, entry) in [
        ("Name", &name_entry),
        ("Command (Exec)", &exec_entry),
        ("Icon (name or file path)", &icon_entry),
        ("Categories", &categories_entry),
    ] {
        let row = GtkBox::new(Orientation::Vertical, 3);
        let cap = label(caption, Some("tupai-caption"));
        cap.set_halign(Align::Start);
        entry.add_css_class("tupai-launcher-search");
        row.append(&cap);
        row.append(entry);
        form.append(&row);
    }

    // Terminal switch (Tupai's calm switch).
    let terminal_switch = tupai::TupaiSwitch::new();
    {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        let cap = label("Run in terminal", Some("tupai-caption"));
        cap.set_halign(Align::Start);
        cap.set_hexpand(true);
        row.append(&cap);
        row.append(terminal_switch.widget());
        form.append(&row);
    }

    // Live icon preview.
    let preview = crate::panel::app_icon("application-x-executable-symbolic", 48);
    preview.set_halign(Align::Start);
    let preview_wrap = GtkBox::new(Orientation::Horizontal, 8);
    preview_wrap.append(&preview);
    form.append(&preview_wrap);
    {
        let preview = preview.clone();
        let icon_entry = icon_entry.clone();
        icon_entry.connect_changed(move |entry| {
            let name = entry.text().to_string();
            let resolved = if name.is_empty() {
                "application-x-executable-symbolic".to_string()
            } else {
                name
            };
            preview.set_paintable(Some(&crate::panel::app_paintable_at(&resolved, 48)));
        });
    }

    // Bottom Panel pin toggle + Start group membership.
    let panel_switch = tupai::TupaiSwitch::new();
    {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        let cap = label("Pin to Bottom Panel", Some("tupai-caption"));
        cap.set_halign(Align::Start);
        cap.set_hexpand(true);
        row.append(&cap);
        row.append(panel_switch.widget());
        form.append(&row);
    }
    let group_combo = gtk::DropDown::from_strings(&["(none)"]);
    {
        let row = GtkBox::new(Orientation::Vertical, 3);
        let cap = label("Start Group", Some("tupai-caption"));
        cap.set_halign(Align::Start);
        row.append(&cap);
        row.append(&group_combo);
        form.append(&row);
    }

    // Action row: Save / Reset Override / Delete.
    let actions = GtkBox::new(Orientation::Horizontal, 6);
    actions.set_halign(Align::Start);
    let save = Button::with_label("Save");
    save.add_css_class("tupai-primary");
    let reset = Button::with_label("Reset Override");
    reset.add_css_class("tupai-flat");
    let delete = Button::with_label("Delete");
    delete.add_css_class("tupai-flat");
    delete.add_css_class("tupai-context-destructive");
    actions.append(&save);
    actions.append(&reset);
    actions.append(&delete);
    form.append(&actions);

    let editing_custom = Rc::new(RefCell::new(false));

    // Rebuilds the left list and clears the form selection.
    let rebuild_list = {
        let list = list.clone();
        let row_entries = row_entries.clone();
        let selected = selected.clone();
        let apps = apps.clone();
        let store = store.clone();
        let list_search = list_search.clone();
        let form = form.clone();
        move || {
            while let Some(child) = list.first_child() {
                list.remove(&child);
            }
            row_entries.borrow_mut().clear();
            let needle = list_search.text().to_lowercase();
            for app in apps.borrow().iter() {
                if !needle.is_empty()
                    && !app.name.to_lowercase().contains(&needle)
                    && !app.id.to_lowercase().contains(&needle)
                {
                    continue;
                }
                let row = build_editor_row(app, &store);
                list.append(&row);
                row_entries.borrow_mut().push((app.id.clone(), row));
            }
            selected.borrow_mut().take();
            set_form_enabled(&form, false);
        }
    };
    rebuild_list();

    // Loads one app into the form. Shared by the list selection and the
    // context menu's event-driven "Edit Entry…" path, so both show exactly the
    // same values.
    let select_app: Rc<dyn Fn(&str)> = {
        let apps = apps.clone();
        let store = store.clone();
        let pins = pins.clone();
        let selected = selected.clone();
        let editing_custom = editing_custom.clone();
        let name_entry = name_entry.clone();
        let exec_entry = exec_entry.clone();
        let icon_entry = icon_entry.clone();
        let categories_entry = categories_entry.clone();
        let terminal_switch = terminal_switch.clone();
        let panel_switch = panel_switch.clone();
        let group_combo = group_combo.clone();
        let reset = reset.clone();
        let delete = delete.clone();
        let form = form.clone();
        Rc::new(move |id: &str| {
            let Some(app) = apps.borrow().iter().find(|app| app.id == id).cloned() else {
                return;
            };
            *selected.borrow_mut() = Some(id.to_string());

            let draft_path =
                app_editor::user_applications_dir().join(format!("{}.desktop", app.id));
            let (draft, custom) = match std::fs::read_to_string(&draft_path) {
                Ok(text) => (
                    AppDraft::parse(&text).unwrap_or_else(|| AppDraft::from_app(&app)),
                    true,
                ),
                Err(_) => (AppDraft::from_app(&app), false),
            };
            *editing_custom.borrow_mut() = custom
                && app_editor::is_custom_only(
                    &app_editor::user_applications_dir(),
                    &app.id,
                    &system_ids(&apps),
                );
            name_entry.set_text(&draft.name);
            exec_entry.set_text(&draft.exec);
            icon_entry.set_text(&draft.icon);
            categories_entry.set_text(&draft.categories);
            terminal_switch.set_active(draft.terminal);
            panel_switch.set_active(pins.is_pinned(&app.id));

            // Start group membership: `None` = ungrouped.
            let config = store.config();
            let names: Vec<String> = std::iter::once("(none)".to_string())
                .chain(config.groups.iter().map(|group| group.name.clone()))
                .collect();
            group_combo.set_model(Some(&gtk::StringList::new(
                &names.iter().map(String::as_str).collect::<Vec<_>>(),
            )));
            let index = config
                .group_of(&app.id)
                .and_then(|group| config.groups.iter().position(|g| g.id == group.id))
                .map(|position| position as u32 + 1)
                .unwrap_or(0);
            group_combo.set_selected(index);

            set_form_enabled(&form, true);
            let system = !*editing_custom.borrow();
            reset.set_visible(system);
            delete.set_visible(!system);
        })
    };

    // Selecting a row loads it into the form.
    {
        let row_entries = row_entries.clone();
        let select_app = select_app.clone();
        list.connect_row_selected(move |_, row| {
            let Some(row) = row else {
                return;
            };
            let id = row_entries
                .borrow()
                .iter()
                .find(|(_, candidate)| candidate == row)
                .map(|(id, _)| id.clone());
            if let Some(id) = id {
                select_app(&id);
            }
        });
    }

    // Search filter over the left list.
    {
        let row_entries = row_entries.clone();
        list_search.connect_search_changed(move |entry| {
            let needle = entry.text().to_lowercase();
            for (id, row) in row_entries.borrow().iter() {
                let visible = needle.is_empty() || id.to_lowercase().contains(&needle);
                row.set_visible(visible);
            }
        });
    }

    // + New App: blank form, custom mode.
    {
        let form = form.clone();
        let selected = selected.clone();
        let name_entry = name_entry.clone();
        let exec_entry = exec_entry.clone();
        let icon_entry = icon_entry.clone();
        let categories_entry = categories_entry.clone();
        let terminal_switch = terminal_switch.clone();
        let group_combo = group_combo.clone();
        let panel_switch = panel_switch.clone();
        let reset = reset.clone();
        let delete = delete.clone();
        let editing_custom = editing_custom.clone();
        new_app.connect_clicked(move |_| {
            selected.borrow_mut().take();
            *editing_custom.borrow_mut() = true;
            name_entry.set_text("");
            exec_entry.set_text("");
            icon_entry.set_text("");
            categories_entry.set_text("");
            terminal_switch.set_active(false);
            panel_switch.set_active(false);
            group_combo.set_selected(0);
            set_form_enabled(&form, true);
            reset.set_visible(false);
            delete.set_visible(false);
            name_entry.grab_focus();
        });
    }

    // Save: writes the override, refreshes the live app list and both Start
    // grids, then keeps the saved entry selected.
    {
        let selected = selected.clone();
        let apps = apps.clone();
        let store = store.clone();
        let pins = pins.clone();
        let name_entry = name_entry.clone();
        let exec_entry = exec_entry.clone();
        let icon_entry = icon_entry.clone();
        let categories_entry = categories_entry.clone();
        let terminal_switch = terminal_switch.clone();
        let panel_switch = panel_switch.clone();
        let group_combo = group_combo.clone();
        let editing_custom = editing_custom.clone();
        let rebuild_list = rebuild_list.clone();
        let select_app = select_app.clone();
        let canvas = canvas.clone();
        save.connect_clicked(move |_| {
            let editing = selected.borrow().clone();
            let custom = *editing_custom.borrow();
            let name = name_entry.text().trim().to_string();
            let exec = exec_entry.text().trim().to_string();
            if name.is_empty() || exec.is_empty() {
                return;
            }
            let id = match (&editing, custom) {
                (Some(id), _) => id.clone(),
                (None, _) => app_editor::sanitize_desktop_id(&name),
            };
            let draft = AppDraft {
                name,
                exec,
                icon: icon_entry.text().trim().to_string(),
                categories: categories_entry.text().trim().to_string(),
                terminal: terminal_switch.is_active(),
            };
            if let Err(error) =
                app_editor::save_override(&app_editor::user_applications_dir(), &id, &draft)
            {
                eprintln!("delima-shell: saving {id}.desktop: {error}");
                return;
            }
            // Bottom Panel pin mirrors the toggle.
            let app = DesktopApp {
                id: id.clone(),
                name: draft.name.clone(),
                icon: draft.icon.clone(),
                exec: draft.exec.clone(),
                wm_class: None,
            };
            if panel_switch.is_active() != pins.is_pinned(&id) {
                pins.toggle_pin(&app);
            }
            // Start group membership mirrors the combo.
            let mut config = store.config();
            let choice = group_combo.selected() as usize;
            for group in &mut config.groups {
                group.items.retain(|(existing, _)| existing != &id);
            }
            if choice > 0
                && let Some(target) = config.groups.get_mut(choice - 1)
            {
                target.items.push((id.clone(), TileSize::Compact));
            }
            store.replace(config);

            // Refresh the live app list and every Start page so the change is
            // visible without a shell restart.
            reload_apps(&apps);
            canvas.render_all_pages();
            rebuild_list();
            select_app(&id);
        });
    }

    // Reset Override: removes the user file, restores the system entry.
    {
        let selected = selected.clone();
        let apps = apps.clone();
        let rebuild_list = rebuild_list.clone();
        let select_app = select_app.clone();
        let canvas = canvas.clone();
        reset.connect_clicked(move |_| {
            let Some(id) = selected.borrow().clone() else {
                return;
            };
            if app_editor::remove_override(&app_editor::user_applications_dir(), &id) {
                reload_apps(&apps);
                canvas.render_all_pages();
                rebuild_list();
                select_app(&id);
            }
        });
    }

    // Delete: only for purely custom entries.
    {
        let selected = selected.clone();
        let apps = apps.clone();
        let rebuild_list = rebuild_list.clone();
        let editing_custom = editing_custom.clone();
        let canvas = canvas.clone();
        delete.connect_clicked(move |_| {
            let Some(id) = selected.borrow().clone() else {
                return;
            };
            if !*editing_custom.borrow() {
                return;
            }
            if app_editor::remove_override(&app_editor::user_applications_dir(), &id) {
                reload_apps(&apps);
                canvas.render_all_pages();
                rebuild_list();
            }
        });
    }

    // Done: back to the previously selected Start tab (the stack, the segment
    // highlight and a cleared query stay in sync through the canvas).
    {
        let canvas = canvas.clone();
        done.connect_clicked(move |_| canvas.restore_tab());
    }

    // Event-driven "Edit Entry…": select/populate the app and switch pages in
    // the same click, with no polling loop.
    {
        let list = list.clone();
        let row_entries = row_entries.clone();
        let select_app = select_app.clone();
        let open: Rc<dyn Fn(&str)> = Rc::new(move |id: &str| {
            let row = row_entries
                .borrow()
                .iter()
                .find(|(candidate, _)| candidate == id)
                .map(|(_, row)| row.clone());
            if let Some(row) = row {
                list.select_row(Some(&row));
            }
            select_app(id);
        });
        *canvas.edit_entry.borrow_mut() = Some(open);
    }

    let _ = on_settings;
    (
        page,
        EditPage {
            rebuild: Rc::new(rebuild_list),
            done,
            list,
            selected,
        },
    )
}

/// The desktop IDs currently installed system-side (non-user dirs).
fn system_ids(apps: &Rc<RefCell<Vec<DesktopApp>>>) -> Vec<String> {
    apps.borrow().iter().map(|app| app.id.clone()).collect()
}

/// Reloads the installed apps in place (user overrides included).
fn reload_apps(apps: &Rc<RefCell<Vec<DesktopApp>>>) {
    *apps.borrow_mut() = crate::desktop_apps::launcher_apps(crate::desktop_apps::load_apps());
}

/// One row in the editor list: icon, name, desktop ID, Show/Hide switch.
fn build_editor_row(app: &DesktopApp, store: &LauncherStore) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.add_css_class("tupai-editor-row");
    let row_box = GtkBox::new(Orientation::Horizontal, 8);
    row_box.set_margin_start(8);
    row_box.set_margin_end(8);
    row_box.set_margin_top(4);
    row_box.set_margin_bottom(4);

    let icon = crate::panel::app_icon(&app.icon, EDIT_ICON);
    icon.set_valign(Align::Center);
    row_box.append(&icon);

    let text = GtkBox::new(Orientation::Vertical, 1);
    text.set_valign(Align::Center);
    text.set_hexpand(true);
    let name = Label::new(Some(&app.name));
    name.set_halign(Align::Start);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let id = label(&app.id, Some("tupai-caption"));
    id.set_halign(Align::Start);
    id.set_ellipsize(gtk::pango::EllipsizeMode::End);
    text.append(&name);
    text.append(&id);
    row_box.append(&text);

    // The switch is *visible*, not *hidden*: on means the app shows in the
    // launcher, matching the tooltip and `set_hidden(&id, !active)`.
    let switch = tupai::TupaiSwitch::with_active(!store.is_hidden(&app.id));
    switch.widget().set_valign(Align::Center);
    switch
        .widget()
        .set_tooltip_text(Some(visibility_tooltip(!store.is_hidden(&app.id))));
    {
        let widget = switch.widget().clone();
        widget.set_tooltip_text(Some(visibility_tooltip(!store.is_hidden(&app.id))));
        let store = store.clone();
        let id = app.id.clone();
        switch.connect_toggled(move |visible| {
            store.set_hidden(&id, !visible);
            widget.set_tooltip_text(Some(visibility_tooltip(visible)));
        });
    }
    row_box.append(switch.widget());

    row.set_child(Some(&row_box));
    row
}

/// Tooltip for the editor's visibility switch (`true` = visible).
fn visibility_tooltip(visible: bool) -> &'static str {
    if visible {
        "Visible — switch off to hide"
    } else {
        "Hidden — switch on to show"
    }
}

/// Dims/undims the editor form.
fn set_form_enabled(form: &GtkBox, enabled: bool) {
    form.set_sensitive(enabled);
}

/// Place visible tiles without changing the saved order. A wide tile at the
/// right edge borrows the preceding compact cell and carries it to the next row.
fn pinned_layout(
    sizes: impl Iterator<Item = TileSize>,
    columns: i32,
) -> Vec<(usize, i32, i32, i32)> {
    let mut cells: Vec<(usize, i32, i32, i32)> = Vec::new();
    let (mut col, mut row) = (0, 0);
    for (index, size) in sizes.enumerate() {
        let span = if size == TileSize::Wide { 2 } else { 1 };
        if col + span > columns {
            if let Some(last) = cells.iter().rposition(|cell| cell.2 == row && cell.3 == 1) {
                for cell in cells[last + 1..].iter_mut().filter(|cell| cell.2 == row) {
                    cell.1 -= 1;
                }
                cells[last].1 = 0;
                cells[last].2 = row + 1;
                cells.push((index, col - 1, row, span));
                row += 1;
                col = 1;
                continue;
            }
            row += 1;
            col = 0;
        }
        cells.push((index, col, row, span));
        col += span;
        if col == columns {
            row += 1;
            col = 0;
        }
    }
    cells
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_at_right_edge_carries_compact_without_overlapping() {
        use TileSize::{Compact, Wide};
        let mixed = pinned_layout([Compact, Wide, Wide].into_iter(), 4);
        assert_eq!(mixed, vec![(0, 0, 1, 1), (1, 0, 0, 2), (2, 2, 0, 2)]);
        for cols in 4..=7 {
            let cells = pinned_layout(
                std::iter::repeat_n(Compact, cols as usize - 1).chain([Wide, Compact]),
                cols,
            );
            assert_eq!(
                cells[cols as usize - 1],
                (cols as usize - 1, cols - 2, 0, 2)
            );
            assert_eq!(cells[cols as usize - 2].1, 0);
            assert_eq!(cells[cols as usize].1, 1);
        }
    }

    fn app(id: &str) -> DesktopApp {
        DesktopApp {
            id: id.to_string(),
            name: id.to_uppercase(),
            icon: "application-x-executable".to_string(),
            exec: "/bin/true".to_string(),
            wm_class: None,
        }
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("delima-launcher-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    fn build(
        tag: &str,
        on_close: impl Fn() + 'static,
    ) -> (Launcher, LauncherStore, Vec<DesktopApp>) {
        let apps = vec![app("alpha"), app("beta"), app("gamma")];
        let store = LauncherStore::load(scratch(tag).join("launcher.conf"), &apps);
        let launcher = Launcher::new(
            apps.clone(),
            store.clone(),
            PinState::new(Vec::new()),
            || {},
            on_close,
        );
        (launcher, store, apps)
    }

    fn descendant_text(widget: &gtk::Widget) -> Option<String> {
        if let Ok(label) = widget.clone().downcast::<Label>() {
            return Some(label.label().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(text) = descendant_text(&current) {
                return Some(text);
            }
            child = current.next_sibling();
        }
        None
    }

    fn descendant_buttons(widget: &gtk::Widget) -> Vec<Button> {
        let mut out = Vec::new();
        fn walk(widget: &gtk::Widget, out: &mut Vec<Button>) {
            if let Ok(button) = widget.clone().downcast::<Button>() {
                out.push(button);
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                walk(&current, out);
                child = current.next_sibling();
            }
        }
        walk(widget, &mut out);
        out
    }

    fn descendant_icons(widget: &gtk::Widget) -> Vec<String> {
        let mut out = Vec::new();
        fn walk(widget: &gtk::Widget, out: &mut Vec<String>) {
            if let Ok(image) = widget.clone().downcast::<gtk::Image>()
                && let Some(name) = image.icon_name()
            {
                out.push(name.to_string());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                walk(&current, out);
                child = current.next_sibling();
            }
        }
        walk(widget, &mut out);
        out
    }

    #[gtk::test]
    fn group_picker_new_group_creates_and_pins_app() {
        let _gtk = crate::gtk_test_lock::lock();
        let store = LauncherStore::load(scratch("picker-new-group").join("launcher.conf"), &[]);
        let seen = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        let sink = seen.clone();
        set_toast_hook(Rc::new(move |title, body| {
            sink.borrow_mut()
                .push((title.to_string(), body.to_string()));
        }));
        let status = Label::new(None);
        let (popover, content) = build_group_picker(store.clone(), app("alpha"), status.clone());
        let content: gtk::Widget = content.upcast();
        let new_group = descendant_buttons(&content)
            .into_iter()
            .find(|button| descendant_text(button.upcast_ref()).as_deref() == Some("New Group"))
            .expect("New Group row");
        assert!(
            descendant_icons(new_group.upcast_ref())
                .iter()
                .any(|icon| icon == "list-add-symbolic"),
            "the plus icon stays on the renamed row"
        );

        new_group.emit_clicked();
        let config = store.config();
        assert_eq!(config.groups.len(), 2);
        assert_eq!(config.groups[1].name, "Group 2");
        assert_eq!(
            config.groups[1].items,
            vec![("alpha".to_string(), TileSize::Compact)]
        );
        assert_eq!(status.label().as_str(), "");
        assert_eq!(
            seen.borrow().as_slice(),
            &[(
                "Pinned to Start".to_string(),
                "ALPHA is now in Group 2.".to_string()
            )]
        );
        drop(popover);
    }

    #[test]
    fn group_pin_status_message_reports_the_pick() {
        let app = app("firefox");
        assert_eq!(
            group_pin_message(&app, "Games", true),
            "Pinned FIREFOX to Games."
        );
        assert_eq!(
            group_pin_message(&app, "Games", false),
            "FIREFOX is already in Games."
        );
    }

    #[test]
    fn pin_status_message_reports_the_full_panel() {
        // `toggle_pin` answers with the post-state, so a refused pin looks
        // exactly like an unpin unless the caller also passes the prior state.
        // The test helper upper-cases the display name on purpose.
        let app = app("firefox");
        assert_eq!(
            pin_message(&app, false, true),
            "Pinned FIREFOX to the panel."
        );
        assert_eq!(
            pin_message(&app, true, false),
            "Unpinned FIREFOX from the panel."
        );
        assert_eq!(
            pin_message(&app, false, false),
            format!(
                "The panel is full ({}) — unpin an app first.",
                PinState::MAX_PINNED
            )
        );
    }

    #[gtk::test]
    fn successful_pin_uses_the_toast_route_and_errors_stay_inline() {
        let _gtk = crate::gtk_test_lock::lock();
        let seen = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        let sink = seen.clone();
        set_toast_hook(Rc::new(move |title, body| {
            sink.borrow_mut()
                .push((title.to_string(), body.to_string()));
        }));

        let status = Label::new(Some("stale"));
        let app = app("firefox");
        report_panel_pin(&status, &app, false, true);
        assert_eq!(
            status.label().as_str(),
            "",
            "the persistent success line is gone"
        );
        assert_eq!(
            seen.borrow().as_slice(),
            &[(
                "Pinned to panel".to_string(),
                "FIREFOX is now pinned.".to_string()
            )]
        );

        report_panel_pin(&status, &app, false, false);
        assert!(
            status.label().contains("panel is full"),
            "the refusal stays visible"
        );
        assert_eq!(seen.borrow().len(), 1, "a refusal is not a success toast");

        report_panel_pin(&status, &app, true, false);
        assert_eq!(status.label().as_str(), "");
        assert_eq!(seen.borrow().len(), 2);
        assert_eq!(seen.borrow()[1].0, "Unpinned from panel");
    }

    fn children(widget: &impl IsA<gtk::Widget>) -> Vec<gtk::Widget> {
        let mut out = Vec::new();
        let mut child = widget.first_child();
        while let Some(current) = child {
            child = current.next_sibling();
            out.push(current);
        }
        out
    }

    fn find_switch(widget: &gtk::Widget) -> Option<gtk::Switch> {
        if let Ok(switch) = widget.clone().downcast::<gtk::Switch>() {
            return Some(switch);
        }
        for child in children(widget) {
            if let Some(switch) = find_switch(&child) {
                return Some(switch);
            }
        }
        None
    }

    #[gtk::test]
    fn start_sheet_viewports_and_tiles_have_fixed_uniform_size() {
        let _gtk = crate::gtk_test_lock::lock();
        let (launcher, _store, apps) = build("uniform", || {});
        launcher.set_grid_viewport(420, 300);
        launcher.set_columns(4);

        for scroller in [&launcher.pinned_scroller, &launcher.all_scroller] {
            assert_eq!(scroller.min_content_width(), 420);
            assert_eq!(scroller.max_content_width(), 420);
            assert_eq!(scroller.min_content_height(), 300);
            assert_eq!(scroller.max_content_height(), 300);
        }
        assert!(launcher.canvas.all_grid.is_homogeneous());
        assert_eq!(launcher.canvas.all_grid.min_children_per_line(), 4);
        assert_eq!(launcher.canvas.all_grid.max_children_per_line(), 4);

        let first_child = launcher
            .canvas
            .all_grid
            .first_child()
            .expect("all apps tile");
        let first = first_child
            .downcast::<FlowBoxChild>()
            .expect("flow box child");
        assert_eq!(first.width_request(), TILE_W);
        assert_eq!(first.height_request(), TILE_H);

        let pinned_grid = launcher
            .canvas
            .pinned_grids
            .borrow()
            .first()
            .cloned()
            .expect("pinned grid");
        assert!(pinned_grid.is_column_homogeneous());
        assert_eq!(pinned_grid.column_spacing(), 6);
        assert_eq!(pinned_grid.row_spacing(), 8);
        let child = pinned_grid
            .child_at(0, 0)
            .expect("pinned tile")
            .downcast::<FlowBoxChild>()
            .expect("pinned tile child");
        assert_eq!(pinned_grid.query_child(&child), (0, 0, 1, 1));
        assert_eq!(child.width_request(), TILE_W);
        assert_eq!(child.height_request(), TILE_H);
        let _ = apps;
    }

    #[gtk::test]
    fn launcher_scale_resizes_tiles_and_icons_in_place() {
        let _gtk = crate::gtk_test_lock::lock();
        let (launcher, _store, apps) = build("scale", || {});
        assert_eq!(launcher.canvas.scale.get(), 100);

        launcher.set_scale(125);
        let first = launcher
            .canvas
            .all_grid
            .first_child()
            .expect("all apps tile")
            .downcast::<FlowBoxChild>()
            .expect("flow box child");
        assert_eq!(first.width_request(), 120);
        assert_eq!(first.height_request(), 98);
        let first_icon = first
            .child()
            .and_then(|button| button.first_child())
            .expect("tile content");
        fn icon_pixels(widget: &gtk::Widget) -> Option<i32> {
            if let Some(image) = widget.downcast_ref::<gtk::Image>() {
                return Some(image.pixel_size());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if let Some(size) = icon_pixels(&current) {
                    return Some(size);
                }
                child = current.next_sibling();
            }
            None
        }
        assert_eq!(icon_pixels(&first_icon), Some(55));

        // Returning to 100% restores the shipped metrics exactly.
        launcher.set_scale(100);
        let first = launcher
            .canvas
            .all_grid
            .first_child()
            .expect("all apps tile")
            .downcast::<FlowBoxChild>()
            .expect("flow box child");
        assert_eq!(first.width_request(), TILE_W);
        assert_eq!(first.height_request(), TILE_H);

        // Out-of-range values are clamped to the settings slider's range.
        launcher.set_scale(10);
        assert_eq!(launcher.canvas.scale.get(), 80);
        let _ = apps;
    }

    /// Pinned tiles pack into a homogeneous Grid with an exact 2-column span
    /// for Wide tiles, so neighboring Compact columns never shift.
    #[gtk::test]
    fn pinned_grid_spans_wide_tiles_without_shifting_columns() {
        let _gtk = crate::gtk_test_lock::lock();
        let apps = vec![
            app("alpha"),
            DesktopApp {
                name: "Beta with a very long application title".into(),
                exec: "/opt/very-long-executable-name/bin/beta".into(),
                ..app("beta")
            },
            app("gamma"),
            app("delta"),
            app("epsilon"),
        ];
        let store = LauncherStore::load(scratch("pinned-grid").join("launcher.conf"), &apps);
        let launcher = Launcher::new(
            apps.clone(),
            store.clone(),
            PinState::new(Vec::new()),
            || {},
            || {},
        );
        launcher.set_columns(4);

        let compact = launcher.canvas.pinned_grids.borrow()[0].clone();
        let (minimum, natural, ..) = compact.measure(Orientation::Horizontal, -1);
        assert_eq!((minimum, natural), (4 * TILE_W + 18, 4 * TILE_W + 18));
        compact.allocate(420, 300, -1, None);
        let column = |grid: &Grid, col| {
            let cell = grid.child_at(col, 0).unwrap().compute_bounds(grid).unwrap();
            (cell.x(), cell.width())
        };
        let before = [0, 1, 2, 3].map(|col| column(&compact, col));
        store.set_tile_size("beta", TileSize::Wide);
        launcher.canvas.render_pinned();
        let grid = launcher
            .canvas
            .pinned_grids
            .borrow()
            .first()
            .cloned()
            .expect("pinned grid");
        assert!(grid.is_column_homogeneous());
        assert_eq!(grid.column_spacing(), 6);
        assert_eq!(grid.row_spacing(), 8);

        assert_eq!(grid.halign(), Align::Fill);
        assert!(grid.hexpands());
        let (mixed_min, mixed_nat, ..) = grid.measure(Orientation::Horizontal, -1);
        assert_eq!((mixed_min, mixed_nat), (minimum, natural));
        grid.allocate(420, 300, -1, None);
        assert_eq!(column(&grid, 0), before[0]);
        assert_eq!(column(&grid, 3), before[3]);
        assert_eq!(
            column(&grid, 1),
            (before[1].0, before[1].1 + 6.0 + before[2].1)
        );

        // alpha at (0, 0), beta spans (1..=2, 0), gamma at (3, 0),
        // delta wraps to (0, 1), epsilon at (1, 1).
        let compact_positions = [
            (grid.child_at(0, 0), 0, 0, 1),
            (grid.child_at(3, 0), 3, 0, 1),
        ];
        for (child, column, row, width) in compact_positions {
            let child = child
                .expect("compact child")
                .downcast::<FlowBoxChild>()
                .expect("compact tile");
            assert_eq!(grid.query_child(&child), (column, row, width, 1));
            assert_eq!(child.width_request(), TILE_W);
            assert_eq!(child.height_request(), TILE_H);
        }
        let wide = grid
            .child_at(1, 0)
            .expect("wide child")
            .downcast::<FlowBoxChild>()
            .expect("wide tile");
        assert_eq!(grid.query_child(&wide), (1, 0, 2, 1));
        assert_eq!(wide.width_request(), TILE_W * 2 + 6);
        assert_eq!(wide.height_request(), TILE_H);
        let (minimum, natural, ..) = wide.measure(Orientation::Horizontal, -1);
        assert_eq!((minimum, natural), (TILE_W * 2 + 6, TILE_W * 2 + 6));
        let wrapped = grid
            .child_at(0, 1)
            .expect("wrapped row")
            .downcast::<FlowBoxChild>()
            .expect("tile");
        assert_eq!(wrapped.width_request(), TILE_W);
        assert_eq!(wrapped.height_request(), TILE_H);

        // Column 2 is covered by the wide span; column 3 is the next compact.
        let spanned = grid.child_at(2, 0).expect("wide covers column 2");
        assert_eq!(grid.query_child(&spanned), (1, 0, 2, 1));
        assert!(grid.child_at(3, 0).is_some());

        // Re-packing to 6 columns moves delta/epsilon onto the first row.
        launcher.set_columns(6);
        let grid = launcher
            .canvas
            .pinned_grids
            .borrow()
            .first()
            .cloned()
            .expect("re-packed grid");
        let gamma = grid.child_at(3, 0).expect("gamma");
        assert_eq!(grid.query_child(&gamma), (3, 0, 1, 1));
        let delta = grid.child_at(4, 0).expect("delta");
        assert_eq!(grid.query_child(&delta), (4, 0, 1, 1));
        let epsilon = grid.child_at(5, 0).expect("epsilon");
        assert_eq!(grid.query_child(&epsilon), (5, 0, 1, 1));
    }

    /// The editor's switch is *visible*, not *hidden*: a visible app starts
    /// with it on, toggling hides and flips the tooltip with it.
    #[gtk::test]
    fn visibility_switch_is_on_for_visible_apps() {
        let _gtk = crate::gtk_test_lock::lock();
        let (_launcher, store, apps) = build("switch", || {});

        let row = build_editor_row(&apps[0], &store);
        let switch = find_switch(row.upcast_ref()).expect("the row has a visibility switch");
        assert!(switch.is_active(), "a visible app starts switched on");
        assert_eq!(
            switch.tooltip_text().as_deref(),
            Some("Visible — switch off to hide")
        );

        store.set_hidden(&apps[0].id, true);
        let row = build_editor_row(&apps[0], &store);
        let switch = find_switch(row.upcast_ref()).expect("the row has a visibility switch");
        assert!(!switch.is_active(), "a hidden app starts switched off");
        assert_eq!(
            switch.tooltip_text().as_deref(),
            Some("Hidden — switch on to show")
        );

        // Toggling the switch on un-hides the app and updates the tooltip.
        switch.set_active(true);
        assert!(!store.is_hidden(&apps[0].id));
        assert_eq!(
            switch.tooltip_text().as_deref(),
            Some("Visible — switch off to hide")
        );
    }

    /// A store change re-renders the Pinned page through the same path as the
    /// first paint, so the group header controls never disappear.
    #[gtk::test]
    fn store_changes_keep_group_header_controls() {
        let _gtk = crate::gtk_test_lock::lock();
        let (launcher, store, _apps) = build("groups", || {});

        store.set_hidden("beta", true);
        let sections = children(&launcher.canvas.pinned_rows);
        assert_eq!(sections.len(), 1, "one seeded group");
        let section = sections[0].clone().downcast::<GtkBox>().expect("group box");
        let head = section
            .first_child()
            .expect("group header")
            .downcast::<GtkBox>()
            .expect("header row");
        let controls = children(&head);
        assert_eq!(controls.len(), 4, "name label + rename/remove/add buttons");
        let tooltips: Vec<String> = controls
            .iter()
            .filter_map(|widget| widget.tooltip_text())
            .map(|text| text.to_string())
            .collect();
        assert!(tooltips.iter().any(|text| text == "Rename group"));
        assert!(tooltips.iter().any(|text| text == "Remove group"));
        assert!(
            tooltips
                .iter()
                .any(|text| text == "Pin an app to this group")
        );

        // Removing the last group falls back to the empty-state message.
        store.remove_group("g0");
        let remaining = children(&launcher.canvas.pinned_rows);
        assert_eq!(remaining.len(), 1);
        let message = remaining[0]
            .clone()
            .downcast::<Label>()
            .expect("empty-state label");
        assert!(message.text().contains("No Start groups yet"));
    }

    /// Search always shows results on All Apps but never overwrites the
    /// selected Start tab; clearing restores that tab.
    #[gtk::test]
    fn search_clears_back_to_the_selected_tab() {
        let _gtk = crate::gtk_test_lock::lock();
        let (launcher, _store, _apps) = build("search", || {});
        let canvas = &launcher.canvas;

        canvas.click_tab(StartTab::Pinned);
        canvas.search.set_text("alp");
        assert_eq!(canvas.stack.visible_child_name().as_deref(), Some("all"));
        assert_eq!(canvas.selected_tab(), StartTab::Pinned);
        launcher.clear_search();
        assert_eq!(canvas.search.text(), "");
        assert_eq!(
            canvas.stack.visible_child_name().as_deref(),
            Some("pinned"),
            "clearing a query returns to the selected tab"
        );

        // Clicking the other tab while a query is active clears it and selects
        // the clicked tab.
        canvas.search.set_text("bet");
        assert_eq!(canvas.stack.visible_child_name().as_deref(), Some("all"));
        canvas.click_tab(StartTab::All);
        assert_eq!(canvas.search.text(), "");
        assert_eq!(canvas.selected_tab(), StartTab::All);
        assert_eq!(canvas.stack.visible_child_name().as_deref(), Some("all"));
    }

    /// Launching from a tile (or Enter in Search) closes the overview through
    /// the same `on_close` callback the drawer uses.
    #[gtk::test]
    fn launching_closes_the_overview() {
        let _gtk = crate::gtk_test_lock::lock();
        let closed = Rc::new(Cell::new(false));
        let flag = closed.clone();
        let (launcher, _store, apps) = build("launch", move || flag.set(true));

        launcher.canvas.launch_app(&apps[0]);
        assert!(closed.get(), "the overview must dismiss on launch");
    }

    #[gtk::test]
    fn math_query_shows_inline_calculation_banner_only_for_math() {
        let _gtk = crate::gtk_test_lock::lock();
        let (launcher, _store, _apps) = build("calc", || {});
        let canvas = &launcher.canvas;

        canvas.search.set_text("2 + 3 * 4");
        assert!(canvas.calc_banner.is_visible());
        assert_eq!(canvas.calc_label.label().as_str(), "2 + 3 * 4 = 14");
        assert_eq!(
            canvas.calc.borrow().as_ref().map(|r| r.formatted.as_str()),
            Some("14")
        );
        assert!(
            !canvas.calc_open.is_visible(),
            "no Calculator button when delima-calc is absent"
        );

        canvas.search.set_text("alpha");
        assert!(!canvas.calc_banner.is_visible());
        assert!(canvas.calc.borrow().is_none());

        canvas.search.set_text("delima-2");
        assert!(!canvas.calc_banner.is_visible());
    }

    /// One discrete notch travels a whole tile row; touchpad deltas stay
    /// proportional instead of being multiplied.
    #[test]
    fn wheel_notches_travel_a_tile_row() {
        use gtk::gdk::ScrollUnit;
        assert!((scroll_pixels(ScrollUnit::Wheel, 1.0) - 120.0).abs() < f64::EPSILON);
        assert!((scroll_pixels(ScrollUnit::Wheel, 0.5) - 60.0).abs() < f64::EPSILON);
        assert!((scroll_pixels(ScrollUnit::Wheel, -1.0) + 120.0).abs() < f64::EPSILON);
        assert_eq!(scroll_pixels(ScrollUnit::Surface, 12.0), 12.0);
    }

    /// The glide is a bounded exponential ease-out that terminates, so the
    /// frame-clock tick drops at rest.
    #[test]
    fn glide_steps_ease_out_and_stop() {
        let first = glide_step(0.0, 120.0).expect("first step");
        let second = glide_step(first, 120.0).expect("second step");
        assert!(first > 0.0 && first < 120.0);
        assert!(second > first && second < 120.0);
        // Each step is smaller than the previous one.
        assert!(second - first < first);

        let mut value = 0.0;
        let mut steps = 0;
        while let Some(next) = glide_step(value, 120.0) {
            value = next;
            steps += 1;
            assert!(steps < 100, "the glide must terminate");
        }
        assert!((value - 120.0).abs() <= 0.5);
        assert_eq!(glide_step(120.0, 120.0), None);
    }

    /// The frame-clock glide covers the same distance per elapsed time at any
    /// refresh rate, so 8ms + 8ms and one 16ms step agree.
    #[test]
    fn glide_steps_scale_with_frame_delta() {
        let one = glide_step_for_delta(0.0, 120.0, 16.0).expect("16ms step");
        let half = glide_step_for_delta(0.0, 120.0, 8.0).expect("8ms step");
        let double = glide_step_for_delta(0.0, 120.0, 32.0).expect("32ms step");
        assert!(half < one && one < double);
        let two_halves = glide_step_for_delta(half, 120.0, 8.0).expect("second 8ms step");
        assert!((two_halves - one).abs() < 0.01);
        // A long hitch is clamped instead of teleporting the list.
        let hitch = glide_step_for_delta(0.0, 120.0, 500.0).expect("clamped step");
        assert!(hitch < 120.0);
        assert_eq!(glide_step_for_delta(120.0, 120.0, 16.0), None);
    }

    /// The verification's probe follows every page switch, including the ones
    /// that keep the overlay surface size (Done → Start tab).
    #[gtk::test]
    fn page_switch_notifies_the_probe() {
        use std::time::{Duration, Instant};

        let _gtk = crate::gtk_test_lock::lock();
        let (launcher, _store, _apps) = build("probe", || {});
        let writes = Rc::new(Cell::new(0u32));
        {
            let writes = writes.clone();
            let callback: Rc<dyn Fn()> = Rc::new(move || writes.set(writes.get() + 1));
            launcher.watch_probe(callback);
        }

        launcher.canvas.select_tab(StartTab::All);
        let context = gtk::glib::MainContext::default();
        let started = Instant::now();
        while writes.get() == 0 && started.elapsed() < Duration::from_secs(1) {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(writes.get() > 0, "a page switch must refresh the probe");
    }

    /// "Edit Entry…" selects and populates the app in the editor immediately,
    /// with no timer polling, and Done returns to the selected tab.
    #[gtk::test]
    fn edit_entry_opens_and_populates_the_editor() {
        let _gtk = crate::gtk_test_lock::lock();
        let (launcher, _store, apps) = build("edit-entry", || {});
        let canvas = &launcher.canvas;

        canvas.click_tab(StartTab::All);
        canvas.open_editor(&apps[1].id);
        assert_eq!(canvas.stack.visible_child_name().as_deref(), Some("edit"));
        assert_eq!(
            launcher.edit.selected.borrow().as_deref(),
            Some(apps[1].id.as_str())
        );
        assert_eq!(
            launcher.canvas.selected_tab(),
            StartTab::All,
            "opening the editor never overwrites the Start tab"
        );

        launcher.edit.done.emit_clicked();
        assert_eq!(
            canvas.stack.visible_child_name().as_deref(),
            Some("all"),
            "Done returns to the previously selected Start tab"
        );
    }
}
