//! The virtualized file view: a `ListView` for details and a `GridView` for
//! icons, both over one `gio::ListStore`.
//!
//! Rows are created by a `SignalListItemFactory` and bound on demand, so only the
//! widgets actually on screen exist. A folder with 50 000 entries therefore costs
//! the same as one with 50 — the model holds the entries, GTK holds the visible
//! rows.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use crate::entry::{
    Entry, Filter, Kind, SortOrder, compare, format_modified, format_size, format_timestamp_exact,
};
use crate::thumbs::{ThumbnailService, is_thumbnailable};
use gtk::glib::{self, BoxedAnyObject};
use gtk::prelude::*;
use gtk::{
    Box as GtkBox, CustomFilter, CustomSorter, FilterListModel, GridView, Image, Label, ListItem,
    ListView, MultiSelection, Orientation, ScrolledWindow, SignalListItemFactory, SortListModel,
    Stack,
};

/// Called with dropped paths, the destination folder (`None` = the current
/// one) and whether the drop should move rather than copy.
pub type DropHandler = Rc<dyn Fn(Vec<PathBuf>, Option<PathBuf>, bool)>;

/// Shared slot so factories created before the window exists can reach it.
type DropSlot = Rc<RefCell<Option<DropHandler>>>;

/// Called for a right-click on a folder row with its entry, row widget and
/// pointer position in that widget.
pub type ContextHandler = Rc<dyn Fn(Entry, gtk::Widget, f64, f64)>;

/// Shared slot so factories created before the window exists can reach it.
type ContextSlot = Rc<RefCell<Option<ContextHandler>>>;

/// Widget operations the rubberband gate needs.
trait RubberbandControl: IsA<gtk::Widget> {
    fn set_rubberband_enabled(&self, enabled: bool);
    fn rubberband_enabled(&self) -> bool;
}

impl RubberbandControl for ListView {
    fn set_rubberband_enabled(&self, enabled: bool) {
        self.set_enable_rubberband(enabled);
    }

    fn rubberband_enabled(&self) -> bool {
        self.enables_rubberband()
    }
}

impl RubberbandControl for GridView {
    fn set_rubberband_enabled(&self, enabled: bool) {
        self.set_enable_rubberband(enabled);
    }

    fn rubberband_enabled(&self) -> bool {
        self.enables_rubberband()
    }
}

/// Gates container rubberband selection so it only starts from empty view
/// space and never competes with item DnD.
#[derive(Clone)]
struct RubberbandGate {
    inner: Rc<RubberbandGateInner>,
}

struct RubberbandGateInner {
    /// A primary press landed on a row/cell widget.
    item_pressed: Cell<bool>,
    /// A row `DragSource` drag is in progress.
    drag_active: Cell<bool>,
    /// Last value pushed to the view.
    enabled: Cell<bool>,
    /// Whether an idle callback is already queued to apply the latest state.
    apply_pending: Cell<bool>,
    apply: Rc<dyn Fn(bool)>,
}

impl RubberbandGate {
    fn new<T: RubberbandControl + 'static>(target: &T) -> Self {
        let weak = target.downgrade();
        let enabled = target.rubberband_enabled();
        Self {
            inner: Rc::new(RubberbandGateInner {
                item_pressed: Cell::new(false),
                drag_active: Cell::new(false),
                enabled: Cell::new(enabled),
                apply_pending: Cell::new(false),
                apply: Rc::new(move |enabled| {
                    if let Some(target) = weak.upgrade() {
                        target.set_rubberband_enabled(enabled);
                    }
                }),
            }),
        }
    }

    /// Recomputes whether rubberband selection may be active.
    ///
    /// The widget property is never mutated synchronously: GTK4 dispatches
    /// capture-phase presses and drag signals while iterating a widget's
    /// controller list, so removing/updating its rubberband controller there
    /// can crash. The latest desired state is coalesced and applied on idle.
    fn sync(&self) {
        if self.inner.apply_pending.get() {
            return;
        }
        let want = !self.inner.item_pressed.get() && !self.inner.drag_active.get();
        if self.inner.enabled.get() == want {
            return;
        }
        self.inner.apply_pending.set(true);
        let inner = Rc::clone(&self.inner);
        glib::idle_add_local_once(move || {
            inner.apply_pending.set(false);
            let want = !inner.item_pressed.get() && !inner.drag_active.get();
            if inner.enabled.replace(want) == want {
                return;
            }
            (inner.apply)(want);
        });
    }

    /// A primary press started on an item widget, so suppress rubberband.
    fn item_pressed(&self) {
        self.inner.item_pressed.set(true);
        self.sync();
    }

    /// The primary press that started on an item ended.
    fn item_released(&self) {
        self.inner.item_pressed.set(false);
        self.sync();
    }

    /// A row `DragSource` drag started.
    fn drag_started(&self) {
        self.inner.drag_active.set(true);
        self.sync();
    }

    /// A row `DragSource` drag ended or was cancelled.
    fn drag_finished(&self) {
        self.inner.drag_active.set(false);
        // Ending the drag ends the pointer sequence that initiated it; clear
        // the press flag so a swallowed click release cannot strand rubberband
        // disabled.
        self.inner.item_pressed.set(false);
        self.sync();
    }
}

/// How the entries are presented.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    #[default]
    List,
    Grid,
}

/// Icon pixel size for each zoom step, list view.
///
/// The ladder is deliberately distinct from the grid's: a details row has text
/// beside the icon, so it stays compact while the icon still grows.
pub const LIST_ICON_SIZES: [i32; 5] = [16, 22, 28, 36, 44];

/// Icon pixel size for each zoom step, grid view.
pub const GRID_ICON_SIZES: [i32; 5] = [24, 32, 48, 64, 80];

/// Vertical padding applied to a list row for each zoom step.
const LIST_ROW_PADDING: [i32; 5] = [1, 2, 3, 4, 6];

/// A single entry in the model.
///
/// `BoxedAnyObject` is how a plain Rust value enters a `gio::ListStore`; the
/// model owns it, so no reference counting is needed on our side.
pub type Row = BoxedAnyObject;

/// The shared model behind both views.
#[derive(Clone)]
pub struct FileModel {
    store: gtk::gio::ListStore,
    /// Kept alive on purpose: `filtered` holds a weak reference to its source
    /// model, so dropping this would empty the view.
    sorted: SortListModel,
    filtered: FilterListModel,
    selection: MultiSelection,
    sorter: CustomSorter,
    filter: CustomFilter,
    state: Rc<RefCell<ModelState>>,
}

/// Sorting and filtering inputs, shared with the sorter/filter closures.
#[derive(Default)]
struct ModelState {
    order: SortOrder,
    filter: Filter,
    /// Entries as loaded, before sorting.
    entries: Vec<Entry>,
}

impl Default for FileModel {
    fn default() -> Self {
        Self::new()
    }
}

impl FileModel {
    /// Builds an empty model with the default sort order.
    pub fn new() -> Self {
        let state = Rc::new(RefCell::new(ModelState {
            order: SortOrder::name_ascending(),
            filter: Filter::default(),
            entries: Vec::new(),
        }));

        let sorter = {
            let state = Rc::clone(&state);
            CustomSorter::new(move |left, right| {
                let (Some(a), Some(b)) = (row_entry(left), row_entry(right)) else {
                    return gtk::Ordering::Equal;
                };
                let order = state.borrow().order;
                match compare(&a, &b, order) {
                    std::cmp::Ordering::Less => gtk::Ordering::Smaller,
                    std::cmp::Ordering::Equal => gtk::Ordering::Equal,
                    std::cmp::Ordering::Greater => gtk::Ordering::Larger,
                }
            })
        };
        let filter = {
            let state = Rc::clone(&state);
            CustomFilter::new(move |object| {
                let Some(entry) = row_entry(object) else {
                    return true;
                };
                state.borrow().filter.matches(&entry)
            })
        };

        let store = gtk::gio::ListStore::new::<BoxedAnyObject>();
        let sorted = SortListModel::new(Some(store.clone()), Some(sorter.clone()));
        let filtered = FilterListModel::new(Some(sorted.clone()), Some(filter.clone()));
        let selection = MultiSelection::new(Some(filtered.clone()));

        Self {
            store,
            sorted,
            filtered,
            selection,
            sorter,
            filter,
            state,
        }
    }

    /// Replaces the model contents with a freshly loaded snapshot.
    ///
    /// Clears first so the view cannot show rows from the folder we just left.
    pub fn set_entries(&self, entries: Vec<Entry>) {
        self.selection.unselect_all();
        self.state.borrow_mut().entries = entries.clone();
        self.store.remove_all();
        for entry in entries {
            self.store.append(&Row::new(entry));
        }
    }

    /// Re-runs sorting and filtering after an order/filter change.
    pub fn refresh(&self) {
        // Both models re-query their closures when told the source changed.
        self.sorter.changed(gtk::SorterChange::Different);
        self.filter.changed(gtk::FilterChange::Different);
        self.filtered.set_incremental(false);
    }

    /// Applies a new sort order.
    pub fn set_order(&self, order: SortOrder) {
        self.state.borrow_mut().order = order;
        self.refresh();
    }

    /// Applies a new filter.
    pub fn set_filter(&self, filter: Filter) {
        self.state.borrow_mut().filter = filter;
        self.refresh();
    }

    /// The sort order in force.
    pub fn order(&self) -> SortOrder {
        self.state.borrow().order
    }

    /// The filter in force.
    pub fn filter(&self) -> Filter {
        self.state.borrow().filter.clone()
    }

    /// Entries the user can currently see, in model order.
    pub fn visible_entries(&self) -> Vec<Entry> {
        let mut entries: Vec<Entry> = self
            .state
            .borrow()
            .entries
            .iter()
            .filter(|entry| self.state.borrow().filter.matches(entry))
            .cloned()
            .collect();
        let order = self.state.borrow().order;
        entries.sort_by(|a, b| compare(a, b, order));
        entries
    }

    /// The first selected entry, if any.
    pub fn selected(&self) -> Option<Entry> {
        let entry = self.selected_entries().into_iter().next();
        entry
    }

    /// Every selected entry, in visible model order.
    pub fn selected_entries(&self) -> Vec<Entry> {
        let bits = self.selection.selection();
        let mut entries = Vec::new();
        if let Some((mut iter, first)) = gtk::BitsetIter::init_first(&bits) {
            if let Some(entry) = self.filtered.item(first).and_then(|row| row_entry(&row)) {
                entries.push(entry);
            }
            while let Some(position) = iter.next() {
                if let Some(entry) = self.filtered.item(position).and_then(|row| row_entry(&row)) {
                    entries.push(entry);
                }
            }
        }
        entries
    }

    /// Paths of every selected entry, in visible model order.
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_entries()
            .into_iter()
            .map(|entry| entry.path)
            .collect()
    }

    /// The visible position of `path`, if it is currently listed.
    pub fn visible_position_of_path(&self, path: &std::path::Path) -> Option<u32> {
        self.visible_entries()
            .iter()
            .position(|entry| entry.path == path)
            .map(|position| position as u32)
    }

    /// Whether `path` is part of the current multi-selection.
    pub fn is_selected_path(&self, path: &std::path::Path) -> bool {
        self.visible_position_of_path(path)
            .is_some_and(|position| self.selection.is_selected(position))
    }

    /// Selects only `path`, clearing the rest of the selection.
    pub fn select_only_path(&self, path: &std::path::Path) -> bool {
        let Some(position) = self.visible_position_of_path(path) else {
            return false;
        };
        self.selection.unselect_all();
        self.selection.select_item(position, true);
        true
    }

    /// Restores a set of selection paths after a model refresh.
    pub fn select_paths(&self, paths: &[PathBuf]) {
        self.selection.unselect_all();
        if paths.is_empty() {
            return;
        }
        let visible = self.visible_entries();
        for path in paths {
            if let Some(position) = visible.iter().position(|entry| &entry.path == path) {
                self.selection.select_item(position as u32, false);
            }
        }
    }

    /// Paths packed into a drag operation for `path`.
    ///
    /// Dragging a selected item drags the whole selection; dragging an
    /// unselected item selects only it first, so the drag set always matches
    /// what the user sees.
    pub fn drag_paths_for(&self, path: &std::path::Path) -> Vec<PathBuf> {
        if self.is_selected_path(path) {
            let selected = self.selected_paths();
            if !selected.is_empty() {
                return selected;
            }
        } else {
            self.select_only_path(path);
        }
        vec![path.to_path_buf()]
    }

    /// Total entry count before filtering.
    pub fn total(&self) -> u32 {
        self.store.n_items()
    }

    /// Number of entries passing the filter.
    pub fn visible_count(&self) -> u32 {
        self.filtered.n_items()
    }

    /// Selects `name` if present, returning whether it was found.
    ///
    /// Used by `--select` and `ShowItems`: the item must be selected *and*
    /// scrolled into view, which is why this drives the selection model rather
    /// than the widget.
    pub fn select_name(&self, name: &str) -> bool {
        let visible = self.visible_entries();
        let Some(position) = visible.iter().position(|entry| entry.name == name) else {
            return false;
        };
        self.selection.unselect_all();
        self.selection.select_item(position as u32, true);
        true
    }

    /// The selection model, for the views and the status bar.
    pub fn selection_model(&self) -> &MultiSelection {
        &self.selection
    }

    /// The filtered model the views render.
    pub fn filtered_model(&self) -> &FilterListModel {
        &self.filtered
    }

    /// The sorted model, the source of the filtered one.
    pub fn sorted_model(&self) -> &SortListModel {
        &self.sorted
    }
}

/// Extracts the entry out of a list-model object.
pub fn row_entry(object: &glib::Object) -> Option<Entry> {
    object
        .downcast_ref::<BoxedAnyObject>()
        .map(|row| row.borrow::<Entry>().clone())
}

/// The two views plus the stack that swaps between them.
#[derive(Clone)]
pub struct FileView {
    stack: Stack,
    list: ListView,
    grid: GridView,
    mode: Rc<std::cell::Cell<ViewMode>>,
    icon_size: Rc<std::cell::Cell<i32>>,
    zoom_step: Rc<std::cell::Cell<i32>>,
    /// Every realized list row, so a zoom change repaints bound widgets
    /// immediately instead of waiting for the next rebind.
    realized: Rc<RefCell<Vec<RealizedRow>>>,
    drop_handler: DropSlot,
    context_handler: ContextSlot,
    list_scroller: ScrolledWindow,
    grid_scroller: ScrolledWindow,
}

/// A bound row or cell whose icon size follows the zoom slider.
struct RealizedRow {
    image: glib::WeakRef<gtk::Image>,
    row: glib::WeakRef<GtkBox>,
    grid: bool,
}

impl FileView {
    /// Builds both views over `model`.
    pub fn new(model: &FileModel) -> Self {
        let icon_size = Rc::new(std::cell::Cell::new(LIST_ICON_SIZES[2]));
        let realized: Rc<RefCell<Vec<RealizedRow>>> = Rc::new(RefCell::new(Vec::new()));
        let mode = Rc::new(std::cell::Cell::new(ViewMode::List));
        let drop_handler: DropSlot = Rc::new(RefCell::new(None));
        let context_handler: ContextSlot = Rc::new(RefCell::new(None));
        let thumbnails = ThumbnailService::new();

        let list = ListView::new(
            Some(model.selection_model().clone()),
            None::<SignalListItemFactory>,
        );
        list.add_css_class("tupai-file-list");
        list.set_enable_rubberband(true);
        let list_gate = RubberbandGate::new(&list);
        list.set_factory(Some(&list_factory(
            &icon_size,
            &realized,
            &drop_handler,
            &context_handler,
            &list_gate,
            model,
            &thumbnails,
        )));
        list.set_single_click_activate(false);
        attach_view_click(&list, model, &list_gate);

        let grid = GridView::new(
            Some(model.selection_model().clone()),
            None::<SignalListItemFactory>,
        );
        grid.add_css_class("tupai-file-grid");
        grid.set_enable_rubberband(true);
        let grid_gate = RubberbandGate::new(&grid);
        grid.set_factory(Some(&grid_factory(
            &icon_size,
            &realized,
            &drop_handler,
            &context_handler,
            &grid_gate,
            model,
            &thumbnails,
        )));
        grid.set_single_click_activate(false);
        grid.set_max_columns(12);
        grid.set_min_columns(2);
        attach_view_click(&grid, model, &grid_gate);

        let list_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .hexpand(true)
            .child(&list)
            .build();
        let grid_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .hexpand(true)
            .child(&grid)
            .build();

        let stack = Stack::new();
        stack.set_vexpand(true);
        stack.set_hexpand(true);
        stack.add_named(&list_scroller, Some("list"));
        stack.add_named(&grid_scroller, Some("grid"));
        stack.set_visible_child_name("list");
        // Dropping on empty space lands in the current folder.
        stack.add_controller(drop_target(None, &drop_handler));
        stack.add_controller(uri_list_drop_target(None, &drop_handler));

        Self {
            stack,
            list,
            grid,
            mode,
            icon_size,
            zoom_step: Rc::new(std::cell::Cell::new(2)),
            realized,
            drop_handler,
            context_handler,
            list_scroller,
            grid_scroller,
        }
    }

    /// Installs the handler for files dropped onto the view or a folder row.
    pub fn connect_drop(&self, handler: DropHandler) {
        *self.drop_handler.borrow_mut() = Some(handler);
    }

    /// Installs the handler for a right-click on a folder row.
    pub fn connect_context_menu(&self, handler: impl Fn(Entry, gtk::Widget, f64, f64) + 'static) {
        *self.context_handler.borrow_mut() = Some(Rc::new(handler));
    }

    /// The widget to place in the window.
    pub fn widget(&self) -> &Stack {
        &self.stack
    }

    /// The list widget, for scrolling to a selection.
    pub fn list(&self) -> &ListView {
        &self.list
    }

    /// The grid widget.
    pub fn grid(&self) -> &GridView {
        &self.grid
    }

    /// Switches between list and grid.
    pub fn set_mode(&self, mode: ViewMode) {
        if self.mode.get() == mode {
            return;
        }
        self.mode.set(mode);
        self.stack.set_visible_child_name(match mode {
            ViewMode::List => "list",
            ViewMode::Grid => "grid",
        });
        // Each view has its own ladder, so the newly shown one has to be
        // repainted at the current step.
        self.apply_zoom();
    }

    /// The current mode.
    pub fn mode(&self) -> ViewMode {
        self.mode.get()
    }

    /// Sets the icon size from a zoom slider position (`0..=4`).
    ///
    /// Both views share one model, so the ladder has to be chosen for the mode
    /// currently on screen; the other view picks up its own ladder the next time
    /// it is shown. Realized rows are repainted in place, which is what makes
    /// dragging the slider feel immediate instead of waiting for a rebind.
    pub fn set_zoom_step(&self, step: i32) {
        let step = step.clamp(0, LIST_ICON_SIZES.len() as i32 - 1);
        self.zoom_step.set(step);
        self.apply_zoom();
    }

    /// Repaints every realized row for the current step and mode.
    fn apply_zoom(&self) {
        let step = self
            .zoom_step
            .get()
            .clamp(0, LIST_ICON_SIZES.len() as i32 - 1) as usize;
        let grid_mode = self.mode.get() == ViewMode::Grid;
        let size = if grid_mode {
            GRID_ICON_SIZES[step]
        } else {
            LIST_ICON_SIZES[step]
        };
        self.icon_size.set(size);

        let mut live = self.realized.borrow_mut();
        live.retain(|row| row.row.upgrade().is_some());
        for row in live.iter() {
            let Some(image) = row.image.upgrade() else {
                continue;
            };
            if let Some(container) = row.row.upgrade() {
                image.set_pixel_size(size);
                image.set_size_request(size, size);
                if !row.grid {
                    let pad = LIST_ROW_PADDING[step];
                    container.set_margin_top(pad);
                    container.set_margin_bottom(pad);
                }
            }
        }
    }

    /// The current zoom step.
    #[must_use]
    pub fn zoom_step(&self) -> i32 {
        self.zoom_step.get()
    }

    /// Current vertical scroll offset of the visible view.
    #[must_use]
    pub fn scroll_value(&self) -> f64 {
        match self.mode.get() {
            ViewMode::List => self.list_scroller.vadjustment().value(),
            ViewMode::Grid => self.grid_scroller.vadjustment().value(),
        }
    }

    /// Restores a vertical scroll offset after a model refresh. The idle pass
    /// reapplies the offset once the new rows have been laid out.
    pub fn restore_scroll(&self, value: f64) {
        let adjustment = match self.mode.get() {
            ViewMode::List => self.list_scroller.vadjustment(),
            ViewMode::Grid => self.grid_scroller.vadjustment(),
        };
        adjustment.set_value(value);
        glib::idle_add_local_once(move || adjustment.set_value(value));
    }

    /// Scrolls `position` into view in whichever view is showing.
    pub fn scroll_to(&self, position: u32) {
        match self.mode.get() {
            ViewMode::List => self
                .list
                .scroll_to(position, gtk::ListScrollFlags::FOCUS, None),
            ViewMode::Grid => self
                .grid
                .scroll_to(position, gtk::ListScrollFlags::FOCUS, None),
        }
    }
}

/// Builds the details-row factory.
fn list_factory(
    icon_size: &Rc<std::cell::Cell<i32>>,
    realized: &Rc<RefCell<Vec<RealizedRow>>>,
    drop_handler: &DropSlot,
    context_handler: &ContextSlot,
    rubberband_gate: &RubberbandGate,
    model: &FileModel,
    thumbnails: &ThumbnailService,
) -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    let realized = Rc::clone(realized);
    let drop_handler = Rc::clone(drop_handler);
    let context_handler = Rc::clone(context_handler);
    let rubberband_gate = rubberband_gate.clone();
    let setup_model = model.clone();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else {
            return;
        };
        let row = GtkBox::new(Orientation::Horizontal, 10);
        row.add_css_class("tupai-file-row");
        row.set_margin_start(8);
        row.set_margin_end(8);
        row.set_margin_top(2);
        row.set_margin_bottom(2);

        let icon = Image::new();
        icon.add_css_class("tupai-file-icon");
        icon.add_css_class("tupai-file-thumb");
        icon.set_halign(gtk::Align::Start);
        icon.set_valign(gtk::Align::Center);
        icon.set_overflow(gtk::Overflow::Hidden);
        let name = Label::new(None);
        name.add_css_class("tupai-file-name");
        name.set_halign(gtk::Align::Start);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let file_type = Label::new(None);
        file_type.add_css_class("tupai-type-badge");
        file_type.set_halign(gtk::Align::Center);
        file_type.set_valign(gtk::Align::Center);
        file_type.set_width_chars(10);
        file_type.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let size = Label::new(None);
        size.add_css_class("tupai-caption");
        size.add_css_class("tupai-file-size");
        size.set_halign(gtk::Align::End);
        size.set_width_chars(9);
        let modified = Label::new(None);
        modified.add_css_class("tupai-caption");
        modified.add_css_class("tupai-file-modified");
        modified.set_halign(gtk::Align::End);
        modified.set_width_chars(17);

        row.append(&icon);
        row.append(&name);
        row.append(&file_type);
        row.append(&size);
        row.append(&modified);
        attach_dnd(&row, item, &drop_handler, &rubberband_gate, &setup_model);
        attach_row_context(&row, item, &context_handler);
        item.set_child(Some(&row));
        let mut live = realized.borrow_mut();
        live.retain(|entry| entry.row.upgrade().is_some());
        live.push(RealizedRow {
            image: icon.downgrade(),
            row: row.downgrade(),
            grid: false,
        });
    });
    let icon_size = Rc::clone(icon_size);
    let bind_thumbnails = thumbnails.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else {
            return;
        };
        let Some(entry) = item.item().and_then(|object| row_entry(&object)) else {
            return;
        };
        let Some(row) = item
            .child()
            .and_then(|child| child.downcast::<GtkBox>().ok())
        else {
            return;
        };
        let mut child = row.first_child();
        let mut index = 0;
        while let Some(widget) = child {
            match index {
                0 => {
                    if let Some(image) = widget.downcast_ref::<Image>() {
                        bind_thumb(image, &entry, item, &icon_size, &bind_thumbnails);
                    }
                }
                1 => {
                    if let Some(label) = widget.downcast_ref::<Label>() {
                        label.set_label(&entry.name);
                        label.set_tooltip_text(Some(&entry.name));
                    }
                }
                2 => {
                    if let Some(label) = widget.downcast_ref::<Label>() {
                        label.set_label(&entry.type_badge());
                        label.set_tooltip_text(Some(&entry.type_label()));
                    }
                }
                3 => {
                    if let Some(label) = widget.downcast_ref::<Label>() {
                        label.set_label(&if entry.kind.is_dir() {
                            String::new()
                        } else {
                            format_size(entry.size)
                        });
                    }
                }
                4 => {
                    if let Some(label) = widget.downcast_ref::<Label>() {
                        label.set_label(&format_modified(entry.modified));
                        let exact = format_timestamp_exact(entry.modified);
                        label.set_tooltip_text((!exact.is_empty()).then_some(exact.as_str()));
                    }
                }
                _ => {}
            }
            child = widget.next_sibling();
            index += 1;
        }
    });
    factory
}

/// Builds the icon-grid factory.
fn grid_factory(
    icon_size: &Rc<std::cell::Cell<i32>>,
    realized: &Rc<RefCell<Vec<RealizedRow>>>,
    drop_handler: &DropSlot,
    context_handler: &ContextSlot,
    rubberband_gate: &RubberbandGate,
    model: &FileModel,
    thumbnails: &ThumbnailService,
) -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    let realized = Rc::clone(realized);
    let drop_handler = Rc::clone(drop_handler);
    let context_handler = Rc::clone(context_handler);
    let rubberband_gate = rubberband_gate.clone();
    let setup_model = model.clone();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else {
            return;
        };
        let cell = GtkBox::new(Orientation::Vertical, 4);
        cell.add_css_class("tupai-file-cell");
        cell.set_margin_top(6);
        cell.set_margin_bottom(6);
        cell.set_margin_start(6);
        cell.set_margin_end(6);
        let icon = Image::new();
        icon.add_css_class("tupai-file-icon");
        icon.add_css_class("tupai-file-thumb");
        icon.set_halign(gtk::Align::Center);
        icon.set_overflow(gtk::Overflow::Hidden);
        let name = Label::new(None);
        name.add_css_class("tupai-file-name");
        name.set_halign(gtk::Align::Center);
        name.set_justify(gtk::Justification::Center);
        name.set_wrap(true);
        name.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        name.set_max_width_chars(14);
        name.set_lines(2);
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        cell.append(&icon);
        cell.append(&name);
        attach_dnd(&cell, item, &drop_handler, &rubberband_gate, &setup_model);
        attach_row_context(&cell, item, &context_handler);
        item.set_child(Some(&cell));
        let mut live = realized.borrow_mut();
        live.retain(|entry| entry.row.upgrade().is_some());
        live.push(RealizedRow {
            image: icon.downgrade(),
            row: cell.downgrade(),
            grid: true,
        });
    });
    let icon_size = Rc::clone(icon_size);
    let bind_thumbnails = thumbnails.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else {
            return;
        };
        let Some(entry) = item.item().and_then(|object| row_entry(&object)) else {
            return;
        };
        let Some(cell) = item
            .child()
            .and_then(|child| child.downcast::<GtkBox>().ok())
        else {
            return;
        };
        let mut child = cell.first_child();
        let mut index = 0;
        while let Some(widget) = child {
            match index {
                0 => {
                    if let Some(image) = widget.downcast_ref::<Image>() {
                        bind_thumb(image, &entry, item, &icon_size, &bind_thumbnails);
                    }
                }
                1 => {
                    if let Some(label) = widget.downcast_ref::<Label>() {
                        label.set_label(&entry.name);
                        label.set_tooltip_text(Some(&entry.name));
                    }
                }
                _ => {}
            }
            child = widget.next_sibling();
            index += 1;
        }
    });
    factory
}

/// Builds a drop target; `fixed` overrides the destination folder.
fn drop_target(fixed: Option<glib::WeakRef<ListItem>>, slot: &DropSlot) -> gtk::DropTarget {
    let target = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE,
    );
    let slot = Rc::clone(slot);
    target.connect_drop(move |target, value, _, _| {
        let Ok(list) = value.get::<gtk::gdk::FileList>() else {
            return false;
        };
        let paths: Vec<PathBuf> = list
            .files()
            .iter()
            .filter_map(gtk::gio::prelude::FileExt::path)
            .collect();
        dispatch_drop(&fixed, &slot, target, paths)
    });
    target
}

/// Accepts `text/uri-list` dragged from external applications.
fn uri_list_drop_target(
    fixed: Option<glib::WeakRef<ListItem>>,
    slot: &DropSlot,
) -> gtk::DropTarget {
    let formats = gtk::gdk::ContentFormats::new(&["text/uri-list"]);
    let target = gtk::DropTarget::builder()
        .formats(&formats)
        .actions(gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE)
        .build();
    let slot = Rc::clone(slot);
    target.connect_drop(move |target, value, _, _| {
        let paths = if let Ok(text) = value.get::<glib::GString>() {
            crate::ops::parse_uri_list(&text)
        } else if let Ok(list) = value.get::<gtk::gdk::FileList>() {
            list.files()
                .iter()
                .filter_map(gtk::gio::prelude::FileExt::path)
                .collect()
        } else {
            Vec::new()
        };
        dispatch_drop(&fixed, &slot, target, paths)
    });
    target
}

/// Whether a drop should move rather than copy.
///
/// Ctrl forces a copy. A source that only offers COPY (the image viewer's
/// drag handle, for example) is always copied even though the Files target
/// also accepts MOVE; everything else keeps the move default.
fn drop_moves(actions: gtk::gdk::DragAction, ctrl: bool) -> bool {
    !ctrl && actions != gtk::gdk::DragAction::COPY
}

/// Resolves a drop's destination and effective action, then invokes the slot.
fn dispatch_drop(
    fixed: &Option<glib::WeakRef<ListItem>>,
    slot: &DropSlot,
    target: &gtk::DropTarget,
    paths: Vec<PathBuf>,
) -> bool {
    if paths.is_empty() {
        return false;
    }
    // Only folder rows are destinations; other rows fall through to the
    // current folder.
    let destination = fixed
        .as_ref()
        .and_then(glib::WeakRef::upgrade)
        .and_then(|item| item.item())
        .and_then(|object| row_entry(&object))
        .filter(|entry| entry.kind == Kind::Directory)
        .map(|entry| entry.path);
    let (ctrl, actions) = target
        .current_drop()
        .map(|drop| {
            (
                drop.device()
                    .modifier_state()
                    .contains(gtk::gdk::ModifierType::CONTROL_MASK),
                drop.actions(),
            )
        })
        .unwrap_or((false, gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE));
    let Some(handler) = slot.borrow().clone() else {
        return false;
    };
    handler(paths, destination, drop_moves(actions, ctrl));
    true
}

/// Attaches the context-menu hook to every row.
fn attach_row_context(row: &GtkBox, item: &ListItem, slot: &ContextSlot) {
    let weak_item = item.downgrade();
    let weak_row = row.downgrade();
    let slot = Rc::clone(slot);
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
    gesture.connect_pressed(move |gesture, _, x, y| {
        let Some(entry) = weak_item
            .upgrade()
            .and_then(|item| item.item())
            .and_then(|object| row_entry(&object))
        else {
            return;
        };
        let Some(handler) = slot.borrow().clone() else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let Some(row) = weak_row.upgrade() {
            handler(entry, row.upcast(), x, y);
        }
    });
    row.add_controller(gesture);
}

/// Makes a row draggable (as a multi-file `GdkFileList`) and a drop
/// destination.
fn attach_dnd(
    row: &GtkBox,
    item: &ListItem,
    slot: &DropSlot,
    rubberband_gate: &RubberbandGate,
    model: &FileModel,
) {
    let weak = item.downgrade();
    let drag_count = Rc::new(std::cell::Cell::new(1usize));
    let source = gtk::DragSource::new();
    source.set_actions(gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE);
    {
        let weak = weak.clone();
        let model = model.clone();
        let drag_count = Rc::clone(&drag_count);
        source.connect_prepare(move |_, _, _| {
            let entry = weak
                .upgrade()
                .and_then(|item| item.item())
                .and_then(|object| row_entry(&object))?;
            let paths = model.drag_paths_for(&entry.path);
            drag_count.set(paths.len().max(1));
            let files: Vec<gtk::gio::File> = paths.iter().map(gtk::gio::File::for_path).collect();
            let list = gtk::gdk::FileList::from_array(&files);
            Some(gtk::gdk::ContentProvider::for_value(&list.to_value()))
        });
    }
    {
        let weak = weak.clone();
        let drag_count = Rc::clone(&drag_count);
        let gate = rubberband_gate.clone();
        source.connect_drag_begin(move |_, drag| {
            gate.drag_started();
            let entry = weak
                .upgrade()
                .and_then(|item| item.item())
                .and_then(|object| row_entry(&object));
            let Some(entry) = entry else {
                return;
            };
            let preview = drag_preview(&entry, drag_count.get().max(1));
            let icon = gtk::DragIcon::for_drag(drag);
            icon.set_child(Some(&preview));
        });
    }
    {
        let gate = rubberband_gate.clone();
        source.connect_drag_end(move |_, _, _| gate.drag_finished());
    }
    {
        let gate = rubberband_gate.clone();
        source.connect_drag_cancel(move |_, _, _| {
            gate.drag_finished();
            false
        });
    }
    row.add_controller(source);
    row.add_controller(drop_target(Some(weak.clone()), slot));
    row.add_controller(uri_list_drop_target(Some(weak), slot));
}

/// Builds the drag icon: an icon, a count pill when dragging several items,
/// and the effective action (`Ctrl` switches the default move to a copy).
fn drag_preview(entry: &Entry, count: usize) -> GtkBox {
    let preview = GtkBox::new(Orientation::Horizontal, 8);
    preview.add_css_class("tupai-drag-preview");
    preview.set_tooltip_text(Some("Move — hold Ctrl to copy"));
    let icon = Image::from_icon_name(icon_for(entry));
    icon.set_pixel_size(32);
    preview.append(&icon);
    if count > 1 {
        let badge = Label::new(Some(&format!("{count} items")));
        badge.add_css_class("tupai-drag-count");
        preview.append(&badge);
    } else {
        let name = Label::new(Some(&entry.name));
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        name.set_max_width_chars(28);
        preview.append(&name);
    }
    let action = Label::new(Some("Move · Ctrl = copy"));
    action.add_css_class("tupai-caption");
    preview.append(&action);
    preview
}

/// Keeps the symbolic fallback visible until a thumbnail arrives and checks
/// that the recycled row still shows the same path when it does.
fn bind_thumb(
    image: &Image,
    entry: &Entry,
    item: &ListItem,
    icon_size: &Rc<std::cell::Cell<i32>>,
    thumbnails: &ThumbnailService,
) {
    let size = icon_size.get();
    image.set_pixel_size(size);
    image.set_size_request(size, size);
    image.set_paintable(None::<&gtk::gdk::Texture>);
    image.set_icon_name(Some(icon_for(entry)));
    if !is_thumbnailable(entry) {
        return;
    }
    if let Some(texture) = thumbnails.cached(&entry.path) {
        image.set_icon_name(None);
        image.set_paintable(Some(&texture));
        image.set_pixel_size(size);
        image.set_size_request(size, size);
        return;
    }
    let weak_item = item.downgrade();
    let weak_image = image.downgrade();
    let expected = entry.path.clone();
    let icon_size = Rc::clone(icon_size);
    thumbnails.request(&entry.path, move |texture| {
        let Some(texture) = texture else {
            return;
        };
        let Some(image) = weak_image.upgrade() else {
            return;
        };
        let Some(item) = weak_item.upgrade() else {
            return;
        };
        let current = item.item().and_then(|object| row_entry(&object));
        if current.is_some_and(|entry| entry.path == expected) {
            image.set_icon_name(None);
            image.set_paintable(Some(&texture));
            let size = icon_size.get();
            image.set_pixel_size(size);
            image.set_size_request(size, size);
        }
    });
}

/// Handles primary clicks on the view: clears the selection on empty space and
/// suppresses rubberband selection whenever a press starts on an item widget.
fn attach_view_click<T: IsA<gtk::Widget> + 'static>(
    target: &T,
    model: &FileModel,
    rubberband_gate: &RubberbandGate,
) {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gtk::gdk::BUTTON_PRIMARY);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = target.downgrade();
    {
        let weak = weak.clone();
        let gate = rubberband_gate.clone();
        gesture.connect_pressed(move |_, _, x, y| {
            let Some(widget) = weak.upgrade() else {
                return;
            };
            let widget: gtk::Widget = widget.upcast();
            if click_is_row(&widget, x, y) {
                gate.item_pressed();
            }
        });
    }
    {
        let weak = weak.clone();
        let model = model.clone();
        let gate = rubberband_gate.clone();
        gesture.connect_released(move |_, _, x, y| {
            gate.item_released();
            let Some(widget) = weak.upgrade() else {
                return;
            };
            let widget: gtk::Widget = widget.upcast();
            if click_is_row(&widget, x, y) {
                return;
            }
            model.selection_model().unselect_all();
        });
    }
    {
        let gate = rubberband_gate.clone();
        gesture.connect_cancel(move |_, _| gate.item_released());
    }
    target.add_controller(gesture);
}

/// Whether the pointer at `(x, y)` in `view` landed on a row widget.
fn click_is_row(view: &gtk::Widget, x: f64, y: f64) -> bool {
    let Some(mut current) = view.pick(x, y, gtk::PickFlags::DEFAULT) else {
        return false;
    };
    loop {
        if current.has_css_class("tupai-file-row") || current.has_css_class("tupai-file-cell") {
            return true;
        }
        let Some(parent) = current.parent() else {
            return false;
        };
        current = parent;
    }
}

/// The symbolic icon name for an entry.
///
/// Symbolic names follow the theme; a folder always wins over an extension so a
/// directory named `foo.txt` still looks like a folder.
pub fn icon_for(entry: &Entry) -> &'static str {
    if entry.kind == Kind::Directory {
        return "folder-symbolic";
    }
    if entry.kind == Kind::Symlink {
        return "emblem-symbolic-link-symbolic";
    }
    if entry.is_windows_installer() {
        return "application-x-ms-dos-executable-symbolic";
    }
    if entry.executable {
        return "application-x-executable-symbolic";
    }
    match entry.extension.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "tiff" | "ico" => {
            "image-x-generic-symbolic"
        }
        "mp3" | "flac" | "ogg" | "wav" | "m4a" | "opus" => "audio-x-generic-symbolic",
        "mp4" | "mkv" | "webm" | "avi" | "mov" => "video-x-generic-symbolic",
        "pdf" => "application-pdf-symbolic",
        "txt" => "text-plain-symbolic",
        "log" => "text-x-log-symbolic",
        "md" | "markdown" => "text-markdown-symbolic",
        "rs" => "text-rust-symbolic",
        "c" => "text-x-csrc-symbolic",
        "h" => "text-x-chdr-symbolic",
        "cpp" | "cc" | "cxx" => "text-x-c++src-symbolic",
        "hpp" | "hh" => "text-x-c++hdr-symbolic",
        "py" => "text-x-python-symbolic",
        "js" | "mjs" => "application-javascript-symbolic",
        "ts" | "tsx" => "application-typescript-symbolic",
        "go" => "text-x-go-symbolic",
        "java" => "text-x-java-symbolic",
        "lua" => "text-x-lua-symbolic",
        "sh" | "bash" | "zsh" | "fish" => "application-x-shellscript-symbolic",
        "html" | "htm" => "text-html-symbolic",
        "css" => "text-css-symbolic",
        "xml" => "application-xml-symbolic",
        "json" => "application-json-symbolic",
        "toml" => "application-toml-symbolic",
        "yaml" | "yml" => "application-yaml-symbolic",
        "ini" | "conf" => "text-x-ini-symbolic",
        "sql" | "db" | "sqlite" => "application-sql-symbolic",
        "csv" => "text-csv-symbolic",
        "delimapaint" => "application-x-delimapaint-symbolic",
        "iso" | "img" => "application-x-cd-image-symbolic",
        "exe" | "msi" => "application-x-ms-dos-executable-symbolic",
        "patch" | "diff" => "text-x-patch-symbolic",
        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" | "rar" => {
            "application-x-archive-symbolic"
        }
        _ => "text-x-generic-symbolic",
    }
}

/// Path of an entry, for callers that need it without the widget.
pub fn entry_path(entry: &Entry) -> PathBuf {
    entry.path.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: Kind, extension: &str) -> Entry {
        let mut entry = Entry::new(
            name.to_string(),
            PathBuf::from("/tmp").join(name),
            kind,
            10,
            0,
            false,
        );
        entry.extension = extension.to_string();
        entry
    }

    #[test]
    fn folders_and_links_have_their_own_icons() {
        assert_eq!(
            icon_for(&entry("d", Kind::Directory, "")),
            "folder-symbolic"
        );
        assert_eq!(
            icon_for(&entry("l", Kind::Symlink, "")),
            "emblem-symbolic-link-symbolic"
        );
        // A folder named like a document still looks like a folder.
        assert_eq!(
            icon_for(&entry("docs.txt", Kind::Directory, "txt")),
            "folder-symbolic"
        );
    }

    /// Every extension the view distinguishes, with its expected Tupaicons
    /// glyph. Kept in one table so both mapping and asset-existence tests
    /// cover the full set.
    const EXTENSION_ICONS: &[(&str, &str)] = &[
        ("png", "image-x-generic-symbolic"),
        ("jpg", "image-x-generic-symbolic"),
        ("jpeg", "image-x-generic-symbolic"),
        ("gif", "image-x-generic-symbolic"),
        ("webp", "image-x-generic-symbolic"),
        ("svg", "image-x-generic-symbolic"),
        ("bmp", "image-x-generic-symbolic"),
        ("tiff", "image-x-generic-symbolic"),
        ("ico", "image-x-generic-symbolic"),
        ("mp3", "audio-x-generic-symbolic"),
        ("flac", "audio-x-generic-symbolic"),
        ("ogg", "audio-x-generic-symbolic"),
        ("wav", "audio-x-generic-symbolic"),
        ("m4a", "audio-x-generic-symbolic"),
        ("opus", "audio-x-generic-symbolic"),
        ("mp4", "video-x-generic-symbolic"),
        ("mkv", "video-x-generic-symbolic"),
        ("webm", "video-x-generic-symbolic"),
        ("avi", "video-x-generic-symbolic"),
        ("mov", "video-x-generic-symbolic"),
        ("pdf", "application-pdf-symbolic"),
        ("txt", "text-plain-symbolic"),
        ("log", "text-x-log-symbolic"),
        ("md", "text-markdown-symbolic"),
        ("markdown", "text-markdown-symbolic"),
        ("rs", "text-rust-symbolic"),
        ("c", "text-x-csrc-symbolic"),
        ("h", "text-x-chdr-symbolic"),
        ("cpp", "text-x-c++src-symbolic"),
        ("cc", "text-x-c++src-symbolic"),
        ("cxx", "text-x-c++src-symbolic"),
        ("hpp", "text-x-c++hdr-symbolic"),
        ("hh", "text-x-c++hdr-symbolic"),
        ("py", "text-x-python-symbolic"),
        ("js", "application-javascript-symbolic"),
        ("mjs", "application-javascript-symbolic"),
        ("ts", "application-typescript-symbolic"),
        ("tsx", "application-typescript-symbolic"),
        ("go", "text-x-go-symbolic"),
        ("java", "text-x-java-symbolic"),
        ("lua", "text-x-lua-symbolic"),
        ("sh", "application-x-shellscript-symbolic"),
        ("bash", "application-x-shellscript-symbolic"),
        ("zsh", "application-x-shellscript-symbolic"),
        ("fish", "application-x-shellscript-symbolic"),
        ("html", "text-html-symbolic"),
        ("htm", "text-html-symbolic"),
        ("css", "text-css-symbolic"),
        ("xml", "application-xml-symbolic"),
        ("json", "application-json-symbolic"),
        ("toml", "application-toml-symbolic"),
        ("yaml", "application-yaml-symbolic"),
        ("yml", "application-yaml-symbolic"),
        ("ini", "text-x-ini-symbolic"),
        ("conf", "text-x-ini-symbolic"),
        ("sql", "application-sql-symbolic"),
        ("db", "application-sql-symbolic"),
        ("sqlite", "application-sql-symbolic"),
        ("csv", "text-csv-symbolic"),
        ("delimapaint", "application-x-delimapaint-symbolic"),
        ("iso", "application-x-cd-image-symbolic"),
        ("img", "application-x-cd-image-symbolic"),
        ("exe", "application-x-ms-dos-executable-symbolic"),
        ("msi", "application-x-ms-dos-executable-symbolic"),
        ("patch", "text-x-patch-symbolic"),
        ("diff", "text-x-patch-symbolic"),
        ("zip", "application-x-archive-symbolic"),
        ("tar", "application-x-archive-symbolic"),
        ("gz", "application-x-archive-symbolic"),
        ("xz", "application-x-archive-symbolic"),
        ("zst", "application-x-archive-symbolic"),
        ("7z", "application-x-archive-symbolic"),
        ("rar", "application-x-archive-symbolic"),
        ("unknownext", "text-x-generic-symbolic"),
    ];

    #[test]
    fn extensions_map_to_distinct_tupaicons_glyphs() {
        for &(extension, expected) in EXTENSION_ICONS {
            let name = format!("file.{extension}");
            assert_eq!(
                icon_for(&entry(&name, Kind::File, extension)),
                expected,
                "wrong icon for .{extension}"
            );
        }
        assert_eq!(
            icon_for(&entry("script", Kind::File, "")),
            "text-x-generic-symbolic"
        );
    }

    #[test]
    fn windows_installers_use_the_windows_executable_icon() {
        for extension in ["exe", "msi"] {
            let installer = entry(&format!("setup.{extension}"), Kind::File, extension);
            assert_eq!(
                icon_for(&installer),
                "application-x-ms-dos-executable-symbolic"
            );
        }
        let mut binary = entry("run", Kind::File, "");
        binary.executable = true;
        assert_eq!(icon_for(&binary), "application-x-executable-symbolic");
    }

    /// Every icon name `icon_for` can return must ship in the vendored
    /// Tupaicons tree, otherwise GTK draws an empty slot.
    #[test]
    fn every_returned_icon_exists_in_tupaicons() {
        fn collect_svgs(dir: &std::path::Path, names: &mut std::collections::HashSet<String>) {
            let entries = std::fs::read_dir(dir).expect("read tupaicons directory");
            for entry in entries {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                if path.is_dir() {
                    collect_svgs(&path, names);
                } else if let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) {
                    names.insert(name.to_string());
                }
            }
        }

        let icons_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("icons")
            .join("tupaicons")
            .join("scalable");
        let mut available = std::collections::HashSet::new();
        collect_svgs(&icons_root, &mut available);

        let mut expected: Vec<&str> = vec![
            "folder-symbolic",
            "emblem-symbolic-link-symbolic",
            "application-x-executable-symbolic",
        ];
        expected.extend(EXTENSION_ICONS.iter().map(|&(_, icon)| icon));
        for icon in expected {
            assert!(
                available.contains(icon),
                "{icon} is missing from assets/icons/tupaicons/scalable"
            );
        }
    }

    #[gtk::test]
    fn multi_selection_tracks_all_selected_paths_and_drag_sets() {
        let model = FileModel::new();
        let a = entry("a.txt", Kind::File, "txt");
        let b = entry("b.txt", Kind::File, "txt");
        let c = entry("c.txt", Kind::File, "txt");
        model.set_entries(vec![a.clone(), b.clone(), c.clone()]);

        model.select_paths(&[a.path.clone(), c.path.clone()]);
        assert_eq!(model.selected_paths(), vec![a.path.clone(), c.path.clone()]);
        assert!(model.is_selected_path(&a.path));
        assert!(!model.is_selected_path(&b.path));

        // Dragging an unselected row selects only it and drags that one item.
        assert_eq!(model.drag_paths_for(&b.path), vec![b.path.clone()]);
        assert_eq!(model.selected_paths(), vec![b.path.clone()]);

        // Dragging a member of the selection packs every selected path.
        model.select_paths(&[a.path.clone(), c.path.clone()]);
        assert_eq!(
            model.drag_paths_for(&c.path),
            vec![a.path.clone(), c.path.clone()]
        );

        model.selection_model().select_all();
        assert_eq!(model.selected_entries().len(), 3);
        model.selection_model().unselect_all();
        assert!(model.selected_entries().is_empty());
    }

    fn pump_main_context_until(mut predicate: impl FnMut() -> bool) -> bool {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !predicate() {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if predicate() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        true
    }

    #[gtk::test]
    fn rubberband_gate_suppresses_item_presses_and_drags_without_in_dispatch_mutation() {
        fn check<T: RubberbandControl + 'static>(view: &T) {
            view.set_rubberband_enabled(true);
            let gate = RubberbandGate::new(view);
            assert!(view.rubberband_enabled());

            // Empty-space presses never touch the gate, so rubberband stays on.
            gate.item_released();
            assert!(view.rubberband_enabled());

            // Pressing an item records state immediately but never mutates the
            // view's controller list synchronously; the idle applies it.
            gate.item_pressed();
            assert!(
                view.rubberband_enabled(),
                "press handler must not mutate rubberband in-dispatch"
            );
            assert!(pump_main_context_until(|| !view.rubberband_enabled()));
            gate.drag_started();
            assert!(!view.rubberband_enabled());
            // A click release during the active drag must not re-enable it.
            gate.item_released();
            assert!(pump_main_context_until(|| !view.rubberband_enabled()));
            // Drag end restores it.
            gate.drag_finished();
            assert!(pump_main_context_until(|| view.rubberband_enabled()));

            // Cancelled drags also restore it.
            gate.drag_started();
            assert!(pump_main_context_until(|| !view.rubberband_enabled()));
            gate.drag_finished();
            assert!(pump_main_context_until(|| view.rubberband_enabled()));

            // A plain item press with a normal release restores it too.
            gate.item_pressed();
            assert!(pump_main_context_until(|| !view.rubberband_enabled()));
            gate.item_released();
            assert!(pump_main_context_until(|| view.rubberband_enabled()));

            // Ending a drag clears a press flag whose release was swallowed.
            gate.item_pressed();
            gate.drag_started();
            gate.drag_finished();
            assert!(pump_main_context_until(|| view.rubberband_enabled()));
        }

        check(&ListView::new(
            None::<MultiSelection>,
            None::<SignalListItemFactory>,
        ));
        check(&GridView::new(
            None::<MultiSelection>,
            None::<SignalListItemFactory>,
        ));
    }

    #[gtk::test]
    fn repeated_folder_reloads_and_zoom_are_crash_free() {
        let model = FileModel::new();
        let view = FileView::new(&model);
        let mut entries = Vec::new();
        for index in 0..120 {
            let name = format!("photo-{index:03}.png");
            let entry = Entry::new(
                name,
                PathBuf::from("/tmp").join(format!("photo-{index:03}.png")),
                Kind::File,
                1024,
                1_700_000_000 + index as i64,
                false,
            );
            entries.push(entry);
        }
        let mut folder = entries.clone();
        for round in 0..8 {
            if round % 2 == 0 {
                model.set_entries(folder.clone());
            } else {
                folder.rotate_left(7);
                model.set_entries(folder.clone());
            }
            for step in 0..5 {
                view.set_zoom_step(step);
                view.set_mode(if step % 2 == 0 {
                    ViewMode::List
                } else {
                    ViewMode::Grid
                });
            }
            let context = glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(20);
            while std::time::Instant::now() < deadline {
                while context.pending() {
                    let _ = context.iteration(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        model.select_paths(&[entries[0].path.clone(), entries[1].path.clone()]);
        assert_eq!(model.selected_entries().len(), 2);
        assert_eq!(view.mode(), ViewMode::List);
        assert_eq!(view.zoom_step(), 4);
    }

    #[test]
    fn copy_only_sources_copy_while_files_drags_still_move() {
        let both = gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE;
        assert!(drop_moves(both, false), "files drags keep moving");
        assert!(!drop_moves(both, true), "Ctrl forces a copy");
        assert!(
            !drop_moves(gtk::gdk::DragAction::COPY, false),
            "copy-only sources such as the viewer drag handle copy"
        );
        assert!(
            drop_moves(gtk::gdk::DragAction::MOVE, false),
            "move-only sources move"
        );
        assert!(
            !drop_moves(gtk::gdk::DragAction::COPY, true),
            "Ctrl keeps a copy-only drop a copy"
        );
    }

    #[test]
    fn zoom_steps_map_to_pixel_sizes() {
        // Both ladders cover the slider's five positions and grow strictly, so
        // dragging always produces a visible change.
        assert_eq!(LIST_ICON_SIZES.len(), 5);
        assert_eq!(GRID_ICON_SIZES.len(), 5);
        assert!(LIST_ICON_SIZES.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(GRID_ICON_SIZES.windows(2).all(|pair| pair[0] < pair[1]));
        // The grid is always at least as large as the list at the same step;
        // a details row is tighter than a tile.
        assert!(
            LIST_ICON_SIZES
                .iter()
                .zip(GRID_ICON_SIZES.iter())
                .all(|(list, grid)| grid >= list)
        );
        // The top of the list ladder must exceed the old 24px cap, otherwise
        // zooming past step 1 did nothing.
        assert!(LIST_ICON_SIZES[4] > 24);
        assert_eq!(LIST_ROW_PADDING.len(), 5);
    }

    #[test]
    fn list_rows_expose_badge_and_friendly_date_helpers() {
        let now = glib::DateTime::from_local(2026, 2, 16, 18, 0, 0.0)
            .expect("local time")
            .to_unix();
        let today = glib::DateTime::from_local(2026, 2, 16, 14, 4, 0.0)
            .expect("local time")
            .to_unix();
        let mut file = entry("report.pdf", Kind::File, "pdf");
        file.modified = today;
        assert_eq!(file.type_badge(), "PDF");
        assert_eq!(
            crate::entry::format_modified_at(file.modified, now),
            "Today, 2:04 PM"
        );
    }
}
