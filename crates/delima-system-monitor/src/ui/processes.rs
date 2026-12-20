//! Processes tab: searchable/sortable virtualized list with safe actions.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::glib::{self, BoxedAnyObject};
use gtk::prelude::*;
use gtk::{
    Box as GtkBox, Button, GestureClick, Label, ListItem, ListView, Orientation, Popover,
    ScrolledWindow, SearchEntry, SignalListItemFactory, SingleSelection, SizeGroup, SizeGroupMode,
};

use crate::procfs::{
    ProcessInfo, ProcessScope, ProcessSortKey, ProcessState, SortDirection, current_uid,
    filter_and_sort_processes_in_scope,
};
use crate::telemetry::{Snapshot, format_bytes};

pub const PID_WIDTH: i32 = 64;
pub const CPU_WIDTH: i32 = 72;
pub const MEMORY_WIDTH: i32 = 92;
pub const STATE_WIDTH: i32 = 82;

const ROW_INSET: i32 = 10;

/// Actions offered by the toolbar and the right-click menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessAction {
    Details,
    CopyPid,
    CopyCommand,
    End,
    ForceKill,
    TogglePause,
}

/// Callback the window installs to execute process actions.
pub type ProcessActionHandler = Rc<dyn Fn(ProcessAction, ProcessInfo)>;

type ContextHandler = Rc<dyn Fn(ProcessInfo, gtk::Widget, f64, f64)>;

struct ProcessListState {
    all: Vec<ProcessInfo>,
    visible_pids: Vec<u32>,
    query: String,
    scope: ProcessScope,
    current_uid: u32,
    sort_key: ProcessSortKey,
    sort_dir: SortDirection,
}

#[derive(Clone)]
struct ColumnGroups {
    pid: SizeGroup,
    cpu: SizeGroup,
    memory: SizeGroup,
    state: SizeGroup,
}

impl ColumnGroups {
    fn new() -> Self {
        Self {
            pid: SizeGroup::new(SizeGroupMode::Horizontal),
            cpu: SizeGroup::new(SizeGroupMode::Horizontal),
            memory: SizeGroup::new(SizeGroupMode::Horizontal),
            state: SizeGroup::new(SizeGroupMode::Horizontal),
        }
    }

    fn add(&self, key: ProcessSortKey, widget: &impl IsA<gtk::Widget>) {
        match key {
            ProcessSortKey::Pid => self.pid.add_widget(widget),
            ProcessSortKey::Cpu => self.cpu.add_widget(widget),
            ProcessSortKey::Memory => self.memory.add_widget(widget),
            ProcessSortKey::State => self.state.add_widget(widget),
            ProcessSortKey::Name => {}
        }
    }
}

struct ProcessViewInner {
    root: GtkBox,
    search: SearchEntry,
    count_label: Label,
    scope_my: gtk::ToggleButton,
    scope_all: gtk::ToggleButton,
    end_button: Button,
    kill_button: Button,
    pause_button: Button,
    store: gtk::gio::ListStore,
    selection: SingleSelection,
    scroller: ScrolledWindow,
    state: RefCell<ProcessListState>,
    action_handler: RefCell<Option<ProcessActionHandler>>,
    sort_headers: Vec<(ProcessSortKey, Button, Label)>,
    active_popover: RefCell<Option<Popover>>,
    menu_open: Cell<bool>,
}

/// The Processes tab widget.
#[derive(Clone)]
pub struct ProcessView {
    inner: Rc<ProcessViewInner>,
}

fn sort_key_label(key: ProcessSortKey) -> &'static str {
    match key {
        ProcessSortKey::Name => "Name",
        ProcessSortKey::Pid => "PID",
        ProcessSortKey::Cpu => "CPU %",
        ProcessSortKey::Memory => "Memory",
        ProcessSortKey::State => "State",
    }
}

fn default_direction(key: ProcessSortKey) -> SortDirection {
    match key {
        ProcessSortKey::Name | ProcessSortKey::Pid | ProcessSortKey::State => {
            SortDirection::Ascending
        }
        ProcessSortKey::Cpu | ProcessSortKey::Memory => SortDirection::Descending,
    }
}

fn row_process(object: &glib::Object) -> Option<ProcessInfo> {
    object
        .downcast_ref::<BoxedAnyObject>()
        .map(|row| row.borrow::<ProcessInfo>().clone())
}

fn sort_header_button(key: ProcessSortKey) -> (Button, Label) {
    let button = Button::new();
    button.add_css_class("sysmon-sort-button");
    button.set_focus_on_click(false);
    button.add_css_class("tupai-flat");
    let label = Label::new(Some(sort_key_label(key)));
    label.add_css_class("sysmon-sort-label");
    label.set_halign(gtk::Align::Start);
    label.set_hexpand(true);
    match key {
        ProcessSortKey::Pid | ProcessSortKey::Cpu | ProcessSortKey::Memory => {
            button.set_size_request(
                match key {
                    ProcessSortKey::Pid => PID_WIDTH,
                    ProcessSortKey::Cpu => CPU_WIDTH,
                    ProcessSortKey::Memory => MEMORY_WIDTH,
                    _ => 0,
                },
                -1,
            );
            label.set_halign(gtk::Align::End);
        }
        ProcessSortKey::State => {
            button.set_size_request(STATE_WIDTH, -1);
        }
        ProcessSortKey::Name => {
            button.set_hexpand(true);
        }
    }
    button.set_child(Some(&label));
    (button, label)
}

fn build_factory(
    context: &Rc<RefCell<Option<ContextHandler>>>,
    groups: &ColumnGroups,
) -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    let context_setup = Rc::clone(context);
    let pid_group = groups.pid.clone();
    let cpu_group = groups.cpu.clone();
    let memory_group = groups.memory.clone();
    let state_group = groups.state.clone();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else {
            return;
        };
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.add_css_class("sysmon-process-row");
        row.set_margin_start(ROW_INSET);
        row.set_margin_end(ROW_INSET);
        row.set_margin_top(3);
        row.set_margin_bottom(3);

        let name = Label::new(None);
        name.add_css_class("sysmon-process-name");
        name.set_hexpand(true);
        name.set_halign(gtk::Align::Start);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let pid = Label::new(None);
        pid.add_css_class("tupai-value");
        pid.set_size_request(PID_WIDTH, -1);
        pid.set_halign(gtk::Align::End);
        pid_group.add_widget(&pid);

        let cpu = Label::new(None);
        cpu.add_css_class("tupai-value");
        cpu.set_size_request(CPU_WIDTH, -1);
        cpu.set_halign(gtk::Align::End);
        cpu_group.add_widget(&cpu);

        let memory = Label::new(None);
        memory.add_css_class("tupai-value");
        memory.set_size_request(MEMORY_WIDTH, -1);
        memory.set_halign(gtk::Align::End);
        memory_group.add_widget(&memory);

        let state = Label::new(None);
        state.add_css_class("tupai-caption");
        state.set_size_request(STATE_WIDTH, -1);
        state.set_halign(gtk::Align::Start);
        state_group.add_widget(&state);

        row.append(&name);
        row.append(&pid);
        row.append(&cpu);
        row.append(&memory);
        row.append(&state);

        let weak_item = item.downgrade();
        let weak_row = row.downgrade();
        let context_slot = Rc::clone(&context_setup);
        let gesture = GestureClick::new();
        gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
        gesture.connect_pressed(move |gesture, _, x, y| {
            let Some(process) = weak_item
                .upgrade()
                .and_then(|item| item.item())
                .and_then(|object| row_process(&object))
            else {
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(handler) = context_slot.borrow().clone() else {
                return;
            };
            if let Some(row) = weak_row.upgrade() {
                handler(process, row.upcast(), x, y);
            }
        });
        row.add_controller(gesture);

        item.set_child(Some(&row));
    });

    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<ListItem>() else {
            return;
        };
        let Some(process) = item.item().and_then(|object| row_process(&object)) else {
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
            if let Some(label) = widget.downcast_ref::<Label>() {
                match index {
                    0 => {
                        label.set_label(&process.name);
                        label.set_tooltip_text(Some(&format!(
                            "{} · {} (uid {})",
                            process.command, process.user, process.uid
                        )));
                    }
                    1 => label.set_label(&process.pid.to_string()),
                    2 => label.set_label(&format!("{:.1}%", process.cpu_percent)),
                    3 => label.set_label(&format_bytes(process.memory_bytes)),
                    4 => label.set_label(process.state.label()),
                    _ => {}
                }
            }
            child = widget.next_sibling();
            index += 1;
        }
    });
    factory
}

impl ProcessViewInner {
    fn selected_process(&self) -> Option<ProcessInfo> {
        let index = self.selection.selected();
        if index == gtk::INVALID_LIST_POSITION {
            return None;
        }
        let object = self.store.item(index)?;
        row_process(&object)
    }

    fn update_actions(&self) {
        let selected = self.selected_process();
        let has_selection = selected.is_some();
        self.end_button.set_sensitive(has_selection);
        self.kill_button.set_sensitive(has_selection);
        self.pause_button.set_sensitive(has_selection);
        self.pause_button.set_label(&match selected {
            Some(process) if process.state == ProcessState::Stopped => "Resume",
            _ => "Pause",
        });
    }

    fn update_sort_labels(&self) {
        let state = self.state.borrow();
        for (key, _button, label) in &self.sort_headers {
            let sorted = *key == state.sort_key;
            let arrow = match state.sort_dir {
                SortDirection::Ascending => "▲",
                SortDirection::Descending => "▼",
            };
            let text = match (*key, sorted) {
                (_, false) => sort_key_label(*key).to_string(),
                (ProcessSortKey::Pid | ProcessSortKey::Cpu | ProcessSortKey::Memory, true) => {
                    format!("{arrow} {}", sort_key_label(*key))
                }
                (_, true) => format!("{} {arrow}", sort_key_label(*key)),
            };
            label.set_label(&text);
        }
    }

    fn refresh_visible(&self) {
        if self.menu_open.get() {
            return;
        }
        let selected_pid = self.selected_process().map(|process| process.pid);
        let scroll_value = self.scroller.vadjustment().value();
        let (query, scope, current_uid, sort_key, sort_dir, old_pids, all) = {
            let state = self.state.borrow();
            (
                state.query.clone(),
                state.scope,
                state.current_uid,
                state.sort_key,
                state.sort_dir,
                state.visible_pids.clone(),
                state.all.clone(),
            )
        };
        let visible = filter_and_sort_processes_in_scope(
            &all,
            &query,
            sort_key,
            sort_dir,
            scope,
            current_uid,
        );
        let new_pids: Vec<u32> = visible.iter().map(|process| process.pid).collect();
        {
            let mut state = self.state.borrow_mut();
            state.visible_pids = new_pids.clone();
        }
        if visible.len() == all.len() {
            self.count_label
                .set_label(&format!("{} processes", all.len()));
        } else {
            self.count_label
                .set_label(&format!("{} of {} processes", visible.len(), all.len()));
        }

        let same_order = new_pids.as_slice() == old_pids.as_slice()
            && self.store.n_items() as usize == visible.len();
        if same_order {
            for (index, process) in visible.iter().enumerate() {
                let index = index as u32;
                let Some(object) = self.store.item(index) else {
                    continue;
                };
                let Some(row) = object.downcast_ref::<BoxedAnyObject>() else {
                    continue;
                };
                let changed = {
                    let current = row.borrow::<ProcessInfo>();
                    &*current != process
                };
                if changed {
                    *row.borrow_mut::<ProcessInfo>() = process.clone();
                    self.store.items_changed(index, 1, 1);
                }
            }
        } else {
            let objects: Vec<BoxedAnyObject> =
                visible.iter().cloned().map(BoxedAnyObject::new).collect();
            let old_len = self.store.n_items();
            self.store.splice(0, old_len, &objects);
            if let Some(pid) = selected_pid
                && let Some(index) = visible.iter().position(|process| process.pid == pid)
            {
                self.selection.set_selected(index as u32);
            } else if self.selection.selected() != gtk::INVALID_LIST_POSITION {
                self.selection.set_selected(gtk::INVALID_LIST_POSITION);
            }
            let adjustment = self.scroller.vadjustment();
            let weak = adjustment.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(adjustment) = weak.upgrade() {
                    let lower = adjustment.lower();
                    let max = (adjustment.upper() - adjustment.page_size()).max(lower);
                    adjustment.set_value(scroll_value.clamp(lower, max));
                }
            });
        }
        self.update_actions();
    }

    fn set_query(&self, query: String) {
        self.state.borrow_mut().query = query;
        self.refresh_visible();
    }

    fn set_scope(&self, scope: ProcessScope) {
        if self.state.borrow().scope == scope {
            return;
        }
        self.state.borrow_mut().scope = scope;
        let (my, all) = (self.scope_my.clone(), self.scope_all.clone());
        if scope == ProcessScope::My {
            if !my.is_active() {
                my.set_active(true);
            }
            if all.is_active() {
                all.set_active(false);
            }
        } else {
            if !all.is_active() {
                all.set_active(true);
            }
            if my.is_active() {
                my.set_active(false);
            }
        }
        self.refresh_visible();
    }

    fn set_sort(&self, key: ProcessSortKey) {
        {
            let mut state = self.state.borrow_mut();
            if state.sort_key == key {
                state.sort_dir = state.sort_dir.toggled();
            } else {
                state.sort_key = key;
                state.sort_dir = default_direction(key);
            }
        }
        self.update_sort_labels();
        self.refresh_visible();
    }

    fn trigger_action(&self, action: ProcessAction, process: ProcessInfo) {
        let handler = self.action_handler.borrow().clone();
        if let Some(handler) = handler {
            handler(action, process);
        }
    }

    fn build_context_popover(&self, process: &ProcessInfo) -> Popover {
        let popover = Popover::new();
        popover.set_has_arrow(false);
        popover.set_focusable(false);
        popover.set_can_focus(false);
        popover.set_focus_on_click(false);
        let body = tupai::context_menu::body();
        body.add_css_class("sysmon-context-body");

        let pause_label = if process.state == ProcessState::Stopped {
            "Resume (SIGCONT)"
        } else {
            "Pause (SIGSTOP)"
        };
        let entries: [(&str, ProcessAction); 6] = [
            ("Details…", ProcessAction::Details),
            ("Copy PID", ProcessAction::CopyPid),
            ("Copy Command", ProcessAction::CopyCommand),
            ("End Process (SIGTERM)", ProcessAction::End),
            ("Force Kill (SIGKILL)", ProcessAction::ForceKill),
            (pause_label, ProcessAction::TogglePause),
        ];
        for (label, action) in entries {
            let text = Label::new(Some(label));
            text.set_halign(gtk::Align::Start);
            text.set_hexpand(true);
            let button = tupai::context_menu::item(&text);
            button.add_css_class("tupai-flat");
            button.add_css_class("sysmon-context-item");
            let popover = popover.clone();
            let process = process.clone();
            let handler = self.action_handler.borrow().clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                if let Some(handler) = &handler {
                    handler(action, process.clone());
                }
            });
            body.append(&button);
        }
        tupai::context_menu::install(&popover, &body);
        popover.set_child(Some(&body));
        popover
    }

    fn handle_popover_closed(&self, popover: &Popover) {
        let was_current = {
            let mut active = self.active_popover.borrow_mut();
            if active.as_ref().is_some_and(|current| current == popover) {
                active.take();
                true
            } else {
                false
            }
        };
        if was_current {
            self.menu_open.set(false);
            self.refresh_visible();
        }
    }

    fn context_handler(inner: &Rc<Self>) -> ContextHandler {
        let weak = Rc::downgrade(inner);
        Rc::new(move |process, widget, x, y| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if let Some(position) = inner
                .state
                .borrow()
                .visible_pids
                .iter()
                .position(|pid| *pid == process.pid)
            {
                inner.selection.set_selected(position as u32);
            }
            // Close any previous menu; its `closed` handler will see that it is
            // no longer the active popover and will not clobber this one.
            if let Some(existing) = inner.active_popover.borrow_mut().take() {
                inner.menu_open.set(false);
                existing.popdown();
            }
            let point = widget
                .compute_point(&inner.root, &gtk::graphene::Point::new(x as f32, y as f32))
                .unwrap_or_else(|| gtk::graphene::Point::new(x as f32, y as f32));
            let popover = inner.build_context_popover(&process);
            let body = popover
                .child()
                .and_then(|child| child.downcast::<GtkBox>().ok());
            let weak_inner = Rc::downgrade(&inner);
            popover.connect_closed(move |popover| {
                popover.unparent();
                if let Some(inner) = weak_inner.upgrade() {
                    inner.handle_popover_closed(popover);
                }
            });
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
                point.x().round() as i32,
                point.y().round() as i32,
                1,
                1,
            )));
            popover.set_parent(&inner.root);
            inner.menu_open.set(true);
            *inner.active_popover.borrow_mut() = Some(popover.clone());
            if let Some(body) = body {
                tupai::context_menu::present(&popover, &body);
            } else {
                popover.popup();
            }
        })
    }
}

impl ProcessView {
    pub fn new() -> Self {
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("sysmon-processes");

        // Search row.
        let search = SearchEntry::new();
        search.set_placeholder_text(Some("Filter by name, command, or PID"));
        search.set_search_delay(0);
        search.set_hexpand(true);
        search.add_css_class("sysmon-process-search");
        let count_label = Label::new(Some("0 processes"));
        count_label.add_css_class("tupai-caption");
        let scope_my = gtk::ToggleButton::with_label("My Processes");
        let scope_all = gtk::ToggleButton::with_label("All Processes");
        scope_all.set_group(Some(&scope_my));
        scope_my.set_active(true);
        for button in [&scope_my, &scope_all] {
            button.add_css_class("sysmon-scope-button");
            button.set_focus_on_click(false);
        }
        let scope_switcher = GtkBox::new(Orientation::Horizontal, 0);
        scope_switcher.add_css_class("sysmon-scope-switcher");
        scope_switcher.set_valign(gtk::Align::Center);
        scope_switcher.append(&scope_my);
        scope_switcher.append(&scope_all);
        let search_row = GtkBox::new(Orientation::Horizontal, 10);
        search_row.add_css_class("sysmon-process-toolbar");
        search_row.set_margin_top(12);
        search_row.set_margin_bottom(8);
        search_row.set_margin_start(12);
        search_row.set_margin_end(12);
        search_row.append(&search);
        search_row.append(&scope_switcher);
        search_row.append(&count_label);

        // Column headers.
        let column_groups = ColumnGroups::new();
        let header_row = GtkBox::new(Orientation::Horizontal, 8);
        header_row.add_css_class("sysmon-process-headers");
        header_row.set_margin_start(ROW_INSET);
        header_row.set_margin_end(ROW_INSET);
        header_row.set_margin_bottom(4);
        let mut sort_headers = Vec::new();
        for key in [
            ProcessSortKey::Name,
            ProcessSortKey::Pid,
            ProcessSortKey::Cpu,
            ProcessSortKey::Memory,
            ProcessSortKey::State,
        ] {
            let (button, label) = sort_header_button(key);
            column_groups.add(key, &button);
            header_row.append(&button);
            sort_headers.push((key, button, label));
        }

        let store = gtk::gio::ListStore::new::<BoxedAnyObject>();
        let selection = SingleSelection::new(Some(store.clone()));
        selection.set_autoselect(false);
        selection.set_can_unselect(true);
        let context: Rc<RefCell<Option<ContextHandler>>> = Rc::new(RefCell::new(None));
        let list = ListView::new(Some(selection.clone()), None::<SignalListItemFactory>);
        list.add_css_class("sysmon-process-list");
        list.set_single_click_activate(false);
        list.set_factory(Some(&build_factory(&context, &column_groups)));
        let scroller = ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .hexpand(true)
            .child(&list)
            .build();
        scroller.add_css_class("sysmon-process-scroller");

        // Keep header columns aligned with the list viewport: when the vertical
        // scrollbar appears it consumes width from the rows but not from the
        // header row, so reserve the same gutter on the header's right edge.
        let vbar = scroller.vscrollbar();
        let vbar_for_sync = vbar.clone();
        let header_for_sync = header_row.downgrade();
        let sync_header_gutter = Rc::new(move || {
            let Some(header) = header_for_sync.upgrade() else {
                return;
            };
            let gutter = if vbar_for_sync.is_visible() {
                let (_minimum, natural, _, _) = vbar_for_sync.measure(Orientation::Horizontal, -1);
                natural
            } else {
                0
            };
            header.set_margin_end(ROW_INSET + gutter);
        });
        {
            let sync = Rc::clone(&sync_header_gutter);
            vbar.connect_visible_notify(move |_| sync());
        }
        sync_header_gutter();

        // Bottom action bar.
        let hint = Label::new(Some("Right-click a process for actions"));
        hint.add_css_class("tupai-caption");
        hint.set_hexpand(true);
        hint.set_halign(gtk::Align::Start);
        let end_button = Button::with_label("End Process");
        end_button.add_css_class("tupai-secondary");
        let kill_button = Button::with_label("Force Kill");
        kill_button.add_css_class("tupai-destructive");
        let pause_button = Button::with_label("Pause");
        pause_button.add_css_class("tupai-secondary");
        for button in [&end_button, &kill_button, &pause_button] {
            button.set_sensitive(false);
        }
        let action_bar = GtkBox::new(Orientation::Horizontal, 6);
        action_bar.add_css_class("sysmon-process-actions");
        action_bar.set_margin_top(8);
        action_bar.set_margin_bottom(10);
        action_bar.set_margin_start(12);
        action_bar.set_margin_end(12);
        action_bar.append(&hint);
        action_bar.append(&end_button);
        action_bar.append(&kill_button);
        action_bar.append(&pause_button);

        root.append(&search_row);
        root.append(&header_row);
        root.append(&scroller);
        root.append(&action_bar);

        let state = ProcessListState {
            all: Vec::new(),
            visible_pids: Vec::new(),
            query: String::new(),
            scope: ProcessScope::My,
            current_uid: current_uid().unwrap_or(0),
            sort_key: ProcessSortKey::Cpu,
            sort_dir: SortDirection::Descending,
        };
        let inner = Rc::new(ProcessViewInner {
            root,
            search: search.clone(),
            count_label: count_label.clone(),
            scope_my: scope_my.clone(),
            scope_all: scope_all.clone(),
            end_button,
            kill_button,
            pause_button,
            store,
            selection: selection.clone(),
            scroller,
            state: RefCell::new(state),
            action_handler: RefCell::new(None),
            sort_headers,
            active_popover: RefCell::new(None),
            menu_open: Cell::new(false),
        });
        *context.borrow_mut() = Some(ProcessViewInner::context_handler(&inner));

        // Activating a row (double-click or Enter) opens its Details dialog.
        {
            let weak = Rc::downgrade(&inner);
            list.connect_activate(move |_, position| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let Some(process) = inner
                    .store
                    .item(position)
                    .and_then(|object| row_process(&object))
                else {
                    return;
                };
                inner.trigger_action(ProcessAction::Details, process);
            });
        }

        // Wire search.
        {
            let weak = Rc::downgrade(&inner);
            search.connect_search_changed(move |entry| {
                if let Some(inner) = weak.upgrade() {
                    inner.set_query(entry.text().to_string());
                }
            });
        }
        // Wire scope toggle.
        {
            let weak = Rc::downgrade(&inner);
            scope_my.connect_toggled(move |button| {
                if button.is_active()
                    && let Some(inner) = weak.upgrade()
                {
                    inner.set_scope(ProcessScope::My);
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            scope_all.connect_toggled(move |button| {
                if button.is_active()
                    && let Some(inner) = weak.upgrade()
                {
                    inner.set_scope(ProcessScope::All);
                }
            });
        }
        // Wire sort headers.
        for (key, button, _label) in &inner.sort_headers {
            let weak = Rc::downgrade(&inner);
            let key = *key;
            button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.set_sort(key);
                }
            });
        }
        // Wire selection changes to action sensitivity/labels.
        {
            let weak = Rc::downgrade(&inner);
            selection.connect_selected_notify(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.update_actions();
                }
            });
        }
        // Wire action buttons.
        {
            let weak = Rc::downgrade(&inner);
            inner.end_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade()
                    && let Some(process) = inner.selected_process()
                {
                    inner.trigger_action(ProcessAction::End, process);
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            inner.kill_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade()
                    && let Some(process) = inner.selected_process()
                {
                    inner.trigger_action(ProcessAction::ForceKill, process);
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            inner.pause_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade()
                    && let Some(process) = inner.selected_process()
                {
                    inner.trigger_action(ProcessAction::TogglePause, process);
                }
            });
        }

        inner.update_sort_labels();
        Self { inner }
    }

    pub fn widget(&self) -> &GtkBox {
        &self.inner.root
    }

    pub fn connect_action_handler(&self, handler: impl Fn(ProcessAction, ProcessInfo) + 'static) {
        *self.inner.action_handler.borrow_mut() = Some(Rc::new(handler));
    }

    /// Selects a row by PID if it is currently visible (used by tests and
    /// keyboard-free automation).
    pub fn select_pid(&self, pid: u32) -> bool {
        let Some(position) = self
            .inner
            .state
            .borrow()
            .visible_pids
            .iter()
            .position(|candidate| *candidate == pid)
        else {
            return false;
        };
        self.inner.selection.set_selected(position as u32);
        true
    }

    pub fn selected_pid(&self) -> Option<u32> {
        self.inner.selected_process().map(|process| process.pid)
    }

    pub fn type_query(&self, query: &str) {
        self.inner.search.set_text(query);
        self.inner.set_query(query.to_string());
    }

    pub fn set_sort(&self, key: ProcessSortKey) {
        self.inner.set_sort(key);
    }

    /// Switches between the current user's processes and every process.
    pub fn set_scope(&self, scope: ProcessScope) {
        self.inner.set_scope(scope);
    }

    pub fn scope(&self) -> ProcessScope {
        self.inner.state.borrow().scope
    }

    pub fn visible_pids(&self) -> Vec<u32> {
        self.inner.state.borrow().visible_pids.clone()
    }

    /// Replaces the model contents from one telemetry frame.
    pub fn apply(&self, snapshot: &Snapshot) {
        {
            let mut state = self.inner.state.borrow_mut();
            state.all = snapshot.processes.clone();
        }
        self.inner.refresh_visible();
    }

    /// Re-runs the current filter/sort after a snapshot update.
    pub fn refresh(&self) {
        self.inner.refresh_visible();
    }
}

impl Default for ProcessView {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_process(pid: u32, name: &str, cpu: f64, memory: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            name: name.to_string(),
            command: format!("/usr/bin/{name}"),
            user: "tester".to_string(),
            uid: current_uid().unwrap_or(1000),
            cpu_percent: cpu,
            memory_bytes: memory,
            state: ProcessState::Running,
            threads: 1,
        }
    }

    fn snapshot(processes: Vec<ProcessInfo>) -> Snapshot {
        Snapshot {
            processes,
            ..Snapshot::default()
        }
    }

    fn gtk_ready() -> bool {
        gtk::init().is_ok() && gtk::gdk::Display::default().is_some()
    }

    #[gtk::test]
    fn sorting_updates_visible_order_and_aligned_column_requests() {
        if !gtk_ready() {
            return;
        }
        let view = ProcessView::new();
        view.apply(&snapshot(vec![
            sample_process(200, "beta", 10.0, 200),
            sample_process(100, "alpha", 50.0, 300),
        ]));
        // Default sort: CPU descending.
        assert_eq!(view.visible_pids(), vec![100, 200]);

        view.set_sort(ProcessSortKey::Pid);
        assert_eq!(view.visible_pids(), vec![100, 200]);
        view.set_sort(ProcessSortKey::Pid);
        assert_eq!(view.visible_pids(), vec![200, 100]);

        for (key, button, label) in &view.inner.sort_headers {
            match key {
                ProcessSortKey::Name => assert!(button.hexpands()),
                ProcessSortKey::Pid => {
                    assert_eq!(button.size_request().0, PID_WIDTH);
                    assert_eq!(label.halign(), gtk::Align::End);
                }
                ProcessSortKey::Cpu => {
                    assert_eq!(button.size_request().0, CPU_WIDTH);
                    assert_eq!(label.halign(), gtk::Align::End);
                }
                ProcessSortKey::Memory => {
                    assert_eq!(button.size_request().0, MEMORY_WIDTH);
                    assert_eq!(label.halign(), gtk::Align::End);
                }
                ProcessSortKey::State => {
                    assert_eq!(button.size_request().0, STATE_WIDTH);
                    assert_eq!(label.halign(), gtk::Align::Start);
                }
            }
        }
        let pid_label = view
            .inner
            .sort_headers
            .iter()
            .find(|(key, _, _)| *key == ProcessSortKey::Pid)
            .map(|(_, _, label)| label.label());
        assert_eq!(pid_label.as_deref(), Some("▼ PID"));
    }

    #[gtk::test]
    fn context_menu_items_are_not_focusable() {
        if !gtk_ready() {
            return;
        }
        let view = ProcessView::new();
        let popover = view
            .inner
            .build_context_popover(&sample_process(123, "alpha", 1.0, 10));
        assert_eq!(popover.default_widget(), None);
        let body = popover
            .child()
            .and_then(|child| child.downcast::<GtkBox>().ok())
            .expect("context menu body");
        assert!(body.is_focusable());
        assert!(!body.gets_focus_on_click());
        let mut child = body.first_child();
        let mut count = 0;
        while let Some(widget) = child {
            let button = widget.downcast::<Button>().expect("context menu button");
            assert!(!button.is_focusable());
            assert!(!button.can_focus());
            assert!(!button.gets_focus_on_click());
            count += 1;
            child = button.next_sibling();
        }
        assert_eq!(count, 6);
    }

    #[gtk::test]
    fn scope_toggle_filters_between_my_processes_and_all() {
        if !gtk_ready() {
            return;
        }
        let view = ProcessView::new();
        let my_uid = current_uid().unwrap_or(1000);
        let other_uid = if my_uid == 0 { 1 } else { 0 };
        let mut mine = sample_process(100, "mine", 50.0, 300);
        mine.uid = my_uid;
        let mut other = sample_process(200, "root-worker", 10.0, 200);
        other.uid = other_uid;
        other.user = "root".to_string();
        view.apply(&snapshot(vec![other.clone(), mine.clone()]));
        assert_eq!(view.scope(), ProcessScope::My);
        assert_eq!(view.visible_pids(), vec![100]);
        view.set_scope(ProcessScope::All);
        assert_eq!(view.scope(), ProcessScope::All);
        assert_eq!(view.visible_pids(), vec![100, 200]);
        assert!(view.inner.scope_all.is_active());
        view.set_scope(ProcessScope::My);
        assert_eq!(view.visible_pids(), vec![100]);
        assert!(view.inner.scope_my.is_active());
    }

    #[gtk::test]
    fn menu_open_holds_store_stable_until_popover_closes() {
        if !gtk_ready() {
            return;
        }
        let view = ProcessView::new();
        view.apply(&snapshot(vec![
            sample_process(100, "alpha", 50.0, 300),
            sample_process(200, "beta", 10.0, 200),
        ]));
        let old_pids = view.visible_pids();
        let old_len = view.inner.store.n_items();
        let first_object = view.inner.store.item(0).expect("first row exists");

        let popover = Popover::new();
        *view.inner.active_popover.borrow_mut() = Some(popover.clone());
        view.inner.menu_open.set(true);

        // Incoming snapshots must not splice or recycle rows while the menu is
        // open, even when ordering and membership change.
        view.apply(&snapshot(vec![
            sample_process(300, "gamma", 90.0, 100),
            sample_process(100, "alpha", 5.0, 50),
            sample_process(200, "beta", 1.0, 20),
        ]));
        assert_eq!(view.inner.store.n_items(), old_len);
        assert_eq!(view.visible_pids(), old_pids);
        assert_eq!(view.inner.store.item(0).as_ref(), Some(&first_object));
        assert!(view.inner.menu_open.get());

        // A stale popover closing must not clear the active menu or flush.
        view.inner.handle_popover_closed(&Popover::new());
        assert!(view.inner.menu_open.get());
        assert_eq!(view.visible_pids(), old_pids);

        // Closing the active popover clears the menu and applies the latest
        // snapshot immediately.
        view.inner.handle_popover_closed(&popover);
        assert!(!view.inner.menu_open.get());
        assert!(view.inner.active_popover.borrow().is_none());
        assert_eq!(view.visible_pids(), vec![300, 100, 200]);
        assert_eq!(view.inner.store.n_items(), 3);
    }
}
