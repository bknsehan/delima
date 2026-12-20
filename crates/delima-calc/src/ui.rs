//! Tupai GTK4 interface for `delima-calc`.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use crate::engine::{AngleMode, Calculator, CalculatorMode, HistoryEntry};
use gtk::gdk;
use gtk::gio;
use gtk::glib::{self, Propagation};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CssProvider, Entry, EventControllerKey, Grid, Label, ListBox,
    ListBoxRow, Orientation, PolicyType, PropagationPhase, Revealer, RevealerTransitionType,
    ScrolledWindow, ToggleButton,
};
use tupai::{TupaiCard, TupaiWindow};

use crate::APP_NAME;

/// Stylesheet scoped under `.calc-*` classes, using Tupai `@cr_*` tokens.
pub const APP_CSS: &str = include_str!("style.css");

/// Default Basic-mode window dimensions.
const BASIC_WIDTH: i32 = 340;
const BASIC_HEIGHT: i32 = 480;
/// User-resizable floor; keeps the keypad usable without a bloated minimum.
const MIN_WIDTH: i32 = 300;
const MIN_HEIGHT: i32 = 420;
/// Scientific keypad target width and the height needed for its extra rows.
const SCIENTIFIC_WIDTH: i32 = 540;
const SCIENTIFIC_EXTRA_HEIGHT: i32 = 60;
/// Width added by the History side pane.
const HISTORY_EXTRA_WIDTH: i32 = 240;

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// Installs the calculator stylesheet above Tupai's provider priority.
pub fn install_style() {
    STYLE_INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let provider = CssProvider::new();
        provider.load_from_string(APP_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 12,
        );
        installed.set(true);
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAction {
    Insert(&'static str),
    Clear,
    Backspace,
    Evaluate,
    Copy,
    Paste,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemoryAction {
    Clear,
    Recall,
    Add,
    Subtract,
}

fn format_history_time(timestamp: u64) -> String {
    glib::DateTime::from_unix_local(timestamp as i64)
        .ok()
        .and_then(|date_time| date_time.format("%H:%M").ok())
        .map(|text| text.to_string())
        .unwrap_or_default()
}

fn is_calc_input_char(ch: char) -> bool {
    ch.is_ascii_digit()
        || ch.is_ascii_alphabetic()
        || matches!(
            ch,
            '.' | '+' | '-' | '*' | '/' | '^' | '(' | ')' | '%' | '!' | ' ' | '×' | '÷' | '−' | 'π'
        )
}

fn key_button(label: &str) -> Button {
    let button = Button::with_label(label);
    button.add_css_class("calc-key");
    button.set_hexpand(true);
    button.set_vexpand(true);
    button
}

fn sci_button(label: &str) -> Button {
    let button = Button::with_label(label);
    button.add_css_class("calc-sci-key");
    button.set_hexpand(true);
    button.set_vexpand(true);
    button
}

fn memory_button(label: &str, tooltip: &str) -> Button {
    let button = Button::with_label(label);
    button.add_css_class("calc-memory-key");
    button.set_hexpand(true);
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn flat_header_button(label: &str, tooltip: &str) -> Button {
    let button = Button::with_label(label);
    button.add_css_class("calc-header-button");
    button.add_css_class(tupai::style::FLAT);
    button.set_valign(Align::Center);
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

fn header_toggle(label: &str, tooltip: &str) -> ToggleButton {
    let button = ToggleButton::with_label(label);
    button.add_css_class("calc-header-toggle");
    button.add_css_class(tupai::style::FLAT);
    button.set_valign(Align::Center);
    button.set_tooltip_text(Some(tooltip));
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button
}

/// The Calculator window and its widget/state wiring.
pub struct CalcWindow {
    window: TupaiWindow,
    state: RefCell<Calculator>,
    expression: Entry,
    result: Label,
    memory_indicator: Label,
    syncing: Cell<bool>,
    basic_button: ToggleButton,
    scientific_button: ToggleButton,
    scientific_revealer: Revealer,
    deg_button: ToggleButton,
    rad_button: ToggleButton,
    history_toggle: ToggleButton,
    history_revealer: Revealer,
    history_list: ListBox,
    history_empty: Label,
    base_width: Cell<i32>,
    base_height: Cell<i32>,
    applied_width: Cell<i32>,
    applied_height: Cell<i32>,
    applied_extra_width: Cell<i32>,
    applied_extra_height: Cell<i32>,
    programmatic_widths: RefCell<Vec<i32>>,
    programmatic_heights: RefCell<Vec<i32>>,
    initial_size_applied: Cell<bool>,
    self_weak: RefCell<Weak<CalcWindow>>,
}

impl CalcWindow {
    /// Builds the Calculator window inside `application`.
    pub fn new(application: &impl IsA<gtk::Application>) -> Rc<Self> {
        install_style();
        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_default_size(BASIC_WIDTH, BASIC_HEIGHT);
        window.window().set_size_request(MIN_WIDTH, MIN_HEIGHT);
        window.set_title(APP_NAME);

        // Header start: Basic / Scientific segmented toggle.
        let mode_box = GtkBox::new(Orientation::Horizontal, 4);
        mode_box.add_css_class("calc-segmented");
        let basic_button = header_toggle("Basic", "Basic keypad");
        let scientific_button = header_toggle("Scientific", "Scientific functions");
        basic_button.set_active(true);
        mode_box.append(&basic_button);
        mode_box.append(&scientific_button);
        window.header().pack_start(&mode_box);

        // Header end: DEG / RAD angle toggle and History pane toggle.
        let angle_box = GtkBox::new(Orientation::Horizontal, 4);
        angle_box.add_css_class("calc-segmented");
        let deg_button = header_toggle("DEG", "Use degrees for trigonometry");
        let rad_button = header_toggle("RAD", "Use radians for trigonometry");
        deg_button.set_active(true);
        angle_box.append(&deg_button);
        angle_box.append(&rad_button);
        window.header().pack_end(&angle_box);

        let history_toggle = header_toggle("History", "Show or hide calculation history");
        window.header().pack_end(&history_toggle);

        let root = GtkBox::new(Orientation::Horizontal, 8);
        root.add_css_class("calc-root");
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.set_margin_top(8);
        root.set_margin_bottom(8);
        root.set_margin_start(10);
        root.set_margin_end(10);
        window.content().append(&root);

        let main_column = GtkBox::new(Orientation::Vertical, 8);
        main_column.set_hexpand(true);
        main_column.set_vexpand(true);
        root.append(&main_column);

        let mut pending_keys: Vec<(Button, KeyAction)> = Vec::new();
        let mut pending_memory: Vec<(Button, MemoryAction)> = Vec::new();

        // --- Display card -------------------------------------------------
        let display_card = TupaiCard::new();
        display_card.widget().add_css_class("calc-display-card");
        display_card.widget().set_hexpand(true);
        display_card.widget().set_spacing(3);
        main_column.append(display_card.widget());

        let top_row = GtkBox::new(Orientation::Horizontal, 6);
        top_row.add_css_class("calc-display-top");
        let memory_indicator = Label::new(Some("M"));
        memory_indicator.add_css_class("calc-memory-indicator");
        memory_indicator.set_valign(Align::Center);
        memory_indicator.set_visible(false);
        let top_spacer = GtkBox::new(Orientation::Horizontal, 0);
        top_spacer.set_hexpand(true);
        let copy_button = flat_header_button("Copy Result", "Copy result to clipboard (Ctrl+C)");
        let paste_button = flat_header_button("Paste", "Paste expression from clipboard (Ctrl+V)");
        top_row.append(&memory_indicator);
        top_row.append(&top_spacer);
        top_row.append(&copy_button);
        top_row.append(&paste_button);
        display_card.add(&top_row);
        pending_keys.push((copy_button, KeyAction::Copy));
        pending_keys.push((paste_button, KeyAction::Paste));

        let expression = Entry::new();
        expression.add_css_class("calc-expression");
        expression.set_placeholder_text(Some("0"));
        expression.set_hexpand(true);
        gtk::prelude::EditableExt::set_alignment(&expression, 1.0);
        expression.set_tooltip_text(Some(
            "Type an expression or use the keypad. Enter evaluates, Esc clears.",
        ));
        expression.update_property(&[gtk::accessible::Property::Label("Expression")]);
        display_card.add(&expression);

        let result = Label::new(Some("0"));
        result.add_css_class("calc-result");
        result.set_halign(Align::End);
        result.set_xalign(1.0);
        result.set_hexpand(true);
        result.set_ellipsize(gtk::pango::EllipsizeMode::End);
        result.set_selectable(false);
        result.set_wrap(false);
        result.update_property(&[gtk::accessible::Property::Label("Result")]);
        display_card.add(&result);

        let memory_row = GtkBox::new(Orientation::Horizontal, 6);
        for (label, tooltip, action) in [
            ("MC", "Memory clear", MemoryAction::Clear),
            ("MR", "Memory recall", MemoryAction::Recall),
            ("M+", "Memory add", MemoryAction::Add),
            ("M-", "Memory subtract", MemoryAction::Subtract),
        ] {
            let button = memory_button(label, tooltip);
            pending_memory.push((button.clone(), action));
            memory_row.append(&button);
        }
        display_card.add(&memory_row);

        // --- Keypad card --------------------------------------------------
        let keypad_card = TupaiCard::new();
        keypad_card.widget().add_css_class("calc-keypad-card");
        keypad_card.widget().set_hexpand(true);
        keypad_card.widget().set_vexpand(true);
        main_column.append(keypad_card.widget());

        let keypad_box = GtkBox::new(Orientation::Vertical, 6);
        keypad_box.set_hexpand(true);
        keypad_box.set_vexpand(true);
        keypad_card.add(&keypad_box);

        // Scientific panel (revealed in Scientific mode).
        let scientific_revealer = Revealer::new();
        scientific_revealer.set_transition_type(RevealerTransitionType::SlideDown);
        scientific_revealer.set_reveal_child(false);
        let sci_grid = Grid::new();
        sci_grid.set_column_homogeneous(true);
        sci_grid.set_row_homogeneous(true);
        sci_grid.set_column_spacing(4);
        sci_grid.set_row_spacing(4);
        let sci_keys: [[(&str, &str); 6]; 3] = [
            [
                ("sin", "sin("),
                ("cos", "cos("),
                ("tan", "tan("),
                ("asin", "asin("),
                ("acos", "acos("),
                ("atan", "atan("),
            ],
            [
                ("√", "sqrt("),
                ("∛", "cbrt("),
                ("abs", "abs("),
                ("ln", "ln("),
                ("log", "log10("),
                ("floor", "floor("),
            ],
            [
                ("ceil", "ceil("),
                ("π", "π"),
                ("e", "e"),
                ("^", "^"),
                ("!", "!"),
                ("mod", " mod "),
            ],
        ];
        for (row, keys) in sci_keys.iter().enumerate() {
            for (column, (label, snippet)) in keys.iter().enumerate() {
                let button = sci_button(label);
                button.update_property(&[gtk::accessible::Property::Label(label)]);
                pending_keys.push((button.clone(), KeyAction::Insert(snippet)));
                sci_grid.attach(&button, column as i32, row as i32, 1, 1);
            }
        }
        scientific_revealer.set_child(Some(&sci_grid));
        keypad_box.append(&scientific_revealer);

        // Basic keypad.
        let basic_grid = Grid::new();
        basic_grid.set_column_homogeneous(true);
        basic_grid.set_row_homogeneous(true);
        basic_grid.set_column_spacing(4);
        basic_grid.set_row_spacing(4);
        basic_grid.set_hexpand(true);
        basic_grid.set_vexpand(true);
        let basic_keys: [[(&str, KeyAction); 4]; 5] = [
            [
                ("C", KeyAction::Clear),
                ("⌫", KeyAction::Backspace),
                ("(", KeyAction::Insert("(")),
                (")", KeyAction::Insert(")")),
            ],
            [
                ("7", KeyAction::Insert("7")),
                ("8", KeyAction::Insert("8")),
                ("9", KeyAction::Insert("9")),
                ("÷", KeyAction::Insert("÷")),
            ],
            [
                ("4", KeyAction::Insert("4")),
                ("5", KeyAction::Insert("5")),
                ("6", KeyAction::Insert("6")),
                ("×", KeyAction::Insert("×")),
            ],
            [
                ("1", KeyAction::Insert("1")),
                ("2", KeyAction::Insert("2")),
                ("3", KeyAction::Insert("3")),
                ("−", KeyAction::Insert("−")),
            ],
            [
                ("0", KeyAction::Insert("0")),
                (".", KeyAction::Insert(".")),
                ("%", KeyAction::Insert("%")),
                ("+", KeyAction::Insert("+")),
            ],
        ];
        for (row, keys) in basic_keys.iter().enumerate() {
            for (column, (label, action)) in keys.iter().enumerate() {
                let button = key_button(label);
                if matches!(action, KeyAction::Insert("÷" | "×" | "−" | "+" | "%")) {
                    button.add_css_class("calc-key-operator");
                }
                pending_keys.push((button.clone(), *action));
                basic_grid.attach(&button, column as i32, row as i32, 1, 1);
            }
        }
        let equals_button = Button::with_label("=");
        equals_button.add_css_class("calc-key");
        equals_button.add_css_class("calc-key-equals");
        equals_button.add_css_class("tupai-suggested-action");
        equals_button.add_css_class(tupai::style::PRIMARY);
        equals_button.set_hexpand(true);
        equals_button.set_vexpand(true);
        equals_button.set_tooltip_text(Some("Evaluate expression (Enter)"));
        equals_button.update_property(&[gtk::accessible::Property::Label("Equals")]);
        pending_keys.push((equals_button.clone(), KeyAction::Evaluate));
        basic_grid.attach(&equals_button, 0, 5, 4, 1);
        keypad_box.append(&basic_grid);

        // --- History pane -------------------------------------------------
        let history_revealer = Revealer::new();
        history_revealer.set_transition_type(RevealerTransitionType::SlideLeft);
        history_revealer.set_reveal_child(false);
        history_revealer.set_hexpand(false);
        history_revealer.set_vexpand(true);
        let history_pane = GtkBox::new(Orientation::Vertical, 6);
        history_pane.add_css_class("tupai-surface");
        history_pane.add_css_class("calc-history-pane");
        history_pane.set_size_request(230, -1);
        history_pane.set_vexpand(true);

        let history_header = GtkBox::new(Orientation::Horizontal, 6);
        let history_title = Label::new(Some("History"));
        history_title.add_css_class("calc-history-title");
        history_title.set_halign(Align::Start);
        history_title.set_hexpand(true);
        let clear_history_button = flat_header_button("Clear", "Clear calculation history");
        history_header.append(&history_title);
        history_header.append(&clear_history_button);
        history_pane.append(&history_header);

        let history_empty = Label::new(Some("No calculations yet"));
        history_empty.add_css_class("calc-history-empty");
        history_empty.set_halign(Align::Start);
        history_empty.set_xalign(0.0);
        history_pane.append(&history_empty);

        let history_list = ListBox::new();
        history_list.add_css_class("calc-history-list");
        history_list.set_selection_mode(gtk::SelectionMode::None);
        let history_scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .hexpand(true)
            .vexpand(true)
            .child(&history_list)
            .build();
        history_pane.append(&history_scroll);
        history_revealer.set_child(Some(&history_pane));
        root.append(&history_revealer);

        let window_rc = Rc::new(Self {
            window,
            state: RefCell::new(Calculator::new()),
            expression,
            result,
            memory_indicator,
            syncing: Cell::new(false),
            basic_button,
            scientific_button,
            scientific_revealer,
            deg_button,
            rad_button,
            history_toggle,
            history_revealer,
            history_list,
            history_empty,
            base_width: Cell::new(BASIC_WIDTH),
            base_height: Cell::new(BASIC_HEIGHT),
            applied_width: Cell::new(BASIC_WIDTH),
            applied_height: Cell::new(BASIC_HEIGHT),
            applied_extra_width: Cell::new(0),
            applied_extra_height: Cell::new(0),
            programmatic_widths: RefCell::new(vec![BASIC_WIDTH]),
            programmatic_heights: RefCell::new(vec![BASIC_HEIGHT]),
            initial_size_applied: Cell::new(false),
            self_weak: RefCell::new(Weak::new()),
        });
        *window_rc.self_weak.borrow_mut() = Rc::downgrade(&window_rc);

        // The compositor may hand a new toplevel a generic placement size
        // before the client maps. Re-assert the compact Basic size once after
        // the first map so the calculator opens at 340x480 instead of the
        // desktop's 3/5 placement default.
        {
            let weak = window_rc.self_weak.borrow().clone();
            window_rc.window.window().connect_map(move |_| {
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(this) = weak.upgrade() {
                        this.enforce_initial_size();
                    }
                });
            });
        }
        // Shrinking a window while a revealer is still collapsing clamps it to
        // the still-visible panel's minimum height. Wait until both revealers
        // have settled, then apply the compact target once.
        for revealer in [
            window_rc.scientific_revealer.clone(),
            window_rc.history_revealer.clone(),
        ] {
            let weak = window_rc.self_weak.borrow().clone();
            revealer.connect_child_revealed_notify(move |revealer| {
                if revealer.reveals_child() || revealer.is_child_revealed() {
                    return;
                }
                if let Some(this) = weak.upgrade()
                    && this.panels_settled()
                {
                    this.sync_window_size();
                }
            });
        }

        window_rc.wire_controls(pending_keys, pending_memory, clear_history_button);
        window_rc.rebuild_history();
        window_rc.refresh_display();
        window_rc
    }

    /// The enclosing Tupai window.
    #[must_use]
    pub fn window(&self) -> &TupaiWindow {
        &self.window
    }

    /// Presents the window and gives the expression entry keyboard focus.
    pub fn present(&self) {
        self.window.present();
        self.expression.grab_focus();
    }

    fn wire_controls(
        self: &Rc<Self>,
        pending_keys: Vec<(Button, KeyAction)>,
        pending_memory: Vec<(Button, MemoryAction)>,
        clear_history_button: Button,
    ) {
        let weak = self.self_weak.borrow().clone();
        for (button, action) in pending_keys {
            let weak = weak.clone();
            button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.run_key_action(action);
                }
            });
        }
        for (button, action) in pending_memory {
            let weak = weak.clone();
            button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.run_memory_action(action);
                }
            });
        }
        {
            let weak = weak.clone();
            clear_history_button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.state.borrow_mut().clear_history();
                    this.rebuild_history();
                }
            });
        }

        // Mode segmented toggle.
        {
            let weak = weak.clone();
            self.basic_button.connect_toggled(move |button| {
                if let Some(this) = weak.upgrade() {
                    this.on_mode_toggled(CalculatorMode::Basic, button.is_active());
                }
            });
        }
        {
            let weak = weak.clone();
            self.scientific_button.connect_toggled(move |button| {
                if let Some(this) = weak.upgrade() {
                    this.on_mode_toggled(CalculatorMode::Scientific, button.is_active());
                }
            });
        }

        // Angle segmented toggle.
        {
            let weak = weak.clone();
            self.deg_button.connect_toggled(move |button| {
                if let Some(this) = weak.upgrade() {
                    this.on_angle_toggled(AngleMode::Degrees, button.is_active());
                }
            });
        }
        {
            let weak = weak.clone();
            self.rad_button.connect_toggled(move |button| {
                if let Some(this) = weak.upgrade() {
                    this.on_angle_toggled(AngleMode::Radians, button.is_active());
                }
            });
        }

        // History pane toggle.
        {
            let weak = weak.clone();
            self.history_toggle.connect_toggled(move |button| {
                if let Some(this) = weak.upgrade() {
                    let open = button.is_active();
                    this.state.borrow_mut().set_history_open(open);
                    this.history_revealer.set_reveal_child(open);
                    if open {
                        this.sync_window_size();
                    }
                }
            });
        }

        // Typed expression updates the live preview.
        {
            let weak = weak.clone();
            self.expression.connect_changed(move |entry| {
                if let Some(this) = weak.upgrade()
                    && !this.syncing.get()
                {
                    let text = entry.text().to_string();
                    this.state.borrow_mut().set_expression(text);
                    this.refresh_display();
                }
            });
        }

        // Window-wide keyboard handling.
        let key_controller = EventControllerKey::new();
        key_controller.set_propagation_phase(PropagationPhase::Capture);
        {
            let weak = weak.clone();
            key_controller.connect_key_pressed(move |_, keyval, _, modifiers| {
                let Some(this) = weak.upgrade() else {
                    return Propagation::Proceed;
                };
                this.on_key_pressed(keyval, modifiers)
            });
        }
        self.window.window().add_controller(key_controller);
    }

    fn on_mode_toggled(&self, mode: CalculatorMode, active: bool) {
        if active {
            let other = match mode {
                CalculatorMode::Basic => &self.scientific_button,
                CalculatorMode::Scientific => &self.basic_button,
            };
            if other.is_active() {
                other.set_active(false);
            }
            self.state.borrow_mut().set_mode(mode);
            self.scientific_revealer
                .set_reveal_child(mode == CalculatorMode::Scientific);
            if mode == CalculatorMode::Scientific || !self.scientific_revealer.is_child_revealed()
            {
                self.sync_window_size();
            }
        } else if !self.basic_button.is_active() && !self.scientific_button.is_active() {
            match self.state.borrow().mode() {
                CalculatorMode::Basic => self.basic_button.set_active(true),
                CalculatorMode::Scientific => self.scientific_button.set_active(true),
            }
        }
    }

    fn extra_width(&self) -> i32 {
        let mut extra = 0;
        if self.scientific_button.is_active() {
            extra += SCIENTIFIC_WIDTH - BASIC_WIDTH;
        }
        if self.history_toggle.is_active() {
            extra += HISTORY_EXTRA_WIDTH;
        }
        extra
    }

    fn panels_settled(&self) -> bool {
        [&self.scientific_revealer, &self.history_revealer]
            .iter()
            .all(|revealer| revealer.reveals_child() == revealer.is_child_revealed())
    }

    fn extra_height(&self) -> i32 {
        if self.scientific_button.is_active() {
            SCIENTIFIC_EXTRA_HEIGHT
        } else {
            0
        }
    }

    fn enforce_initial_size(&self) {
        if self.initial_size_applied.replace(true) {
            return;
        }
        self.base_width.set(BASIC_WIDTH);
        self.base_height.set(BASIC_HEIGHT);
        self.apply_window_size();
    }

    fn apply_window_size(&self) {
        let extra_width = self.extra_width();
        let extra_height = self.extra_height();
        let target_width = (self.base_width.get() + extra_width).max(MIN_WIDTH);
        let target_height = (self.base_height.get() + extra_height).max(MIN_HEIGHT);
        let window = self.window.window();
        window.set_default_size(target_width, target_height);
        self.applied_width.set(target_width);
        self.applied_height.set(target_height);
        self.applied_extra_width.set(extra_width);
        self.applied_extra_height.set(extra_height);
        {
            let mut widths = self.programmatic_widths.borrow_mut();
            if !widths.contains(&target_width) {
                widths.push(target_width);
            }
            if widths.len() > 12 {
                widths.remove(0);
            }
        }
        {
            let mut heights = self.programmatic_heights.borrow_mut();
            if !heights.contains(&target_height) {
                heights.push(target_height);
            }
            if heights.len() > 12 {
                heights.remove(0);
            }
        }
    }

    /// Resizes the toplevel for the active panels while preserving a size the
    /// user dragged larger, and shrinking back once a panel is dismissed.
    fn sync_window_size(&self) {
        let window = self.window.window();
        if window.is_mapped() && window.width() > 0 {
            let actual_width = window.width();
            if actual_width != self.applied_width.get()
                && !self.programmatic_widths.borrow().contains(&actual_width)
            {
                let inferred = actual_width - self.applied_extra_width.get();
                if inferred >= MIN_WIDTH {
                    self.base_width.set(inferred);
                }
            }
            let actual_height = window.height();
            if actual_height > 0
                && actual_height != self.applied_height.get()
                && !self.programmatic_heights.borrow().contains(&actual_height)
            {
                let inferred = actual_height - self.applied_extra_height.get();
                if inferred >= MIN_HEIGHT {
                    self.base_height.set(inferred);
                }
            }
        }
        self.apply_window_size();
    }

    fn on_angle_toggled(&self, mode: AngleMode, active: bool) {
        if active {
            let other = match mode {
                AngleMode::Degrees => &self.rad_button,
                AngleMode::Radians => &self.deg_button,
            };
            if other.is_active() {
                other.set_active(false);
            }
            self.state.borrow_mut().set_angle_mode(mode);
            self.refresh_display();
        } else if !self.deg_button.is_active() && !self.rad_button.is_active() {
            match self.state.borrow().angle_mode() {
                AngleMode::Degrees => self.deg_button.set_active(true),
                AngleMode::Radians => self.rad_button.set_active(true),
            }
        }
    }

    fn run_key_action(&self, action: KeyAction) {
        match action {
            KeyAction::Insert(snippet) => self.insert_text(snippet),
            KeyAction::Clear => self.clear_entry(),
            KeyAction::Backspace => self.backspace(),
            KeyAction::Evaluate => self.evaluate(),
            KeyAction::Copy => self.copy_result(),
            KeyAction::Paste => self.paste_clipboard(),
        }
    }

    fn run_memory_action(&self, action: MemoryAction) {
        match action {
            MemoryAction::Clear => {
                self.state.borrow_mut().memory_clear();
                self.refresh_display();
            }
            MemoryAction::Recall => {
                let text = self.state.borrow().memory_recall_text();
                self.insert_text(&text);
            }
            MemoryAction::Add => {
                let outcome = self.state.borrow_mut().memory_add_current();
                if let Err(error) = outcome {
                    self.state.borrow_mut().set_error(error);
                }
                self.refresh_display();
            }
            MemoryAction::Subtract => {
                let outcome = self.state.borrow_mut().memory_subtract_current();
                if let Err(error) = outcome {
                    self.state.borrow_mut().set_error(error);
                }
                self.refresh_display();
            }
        }
    }

    fn insert_text(&self, snippet: &str) {
        self.syncing.set(true);
        let mut position = self.expression.position();
        self.expression.insert_text(snippet, &mut position);
        self.expression.set_position(position);
        let text = self.expression.text().to_string();
        self.syncing.set(false);
        self.state.borrow_mut().set_expression(text);
        self.refresh_display();
        self.expression.grab_focus();
    }

    fn backspace(&self) {
        self.syncing.set(true);
        let position = self.expression.position();
        if position > 0 {
            self.expression.delete_text(position - 1, position);
            self.expression.set_position(position - 1);
        }
        let text = self.expression.text().to_string();
        self.syncing.set(false);
        self.state.borrow_mut().set_expression(text);
        self.refresh_display();
        self.expression.grab_focus();
    }

    fn clear_entry(&self) {
        self.syncing.set(true);
        self.expression.set_text("");
        self.syncing.set(false);
        self.state.borrow_mut().clear();
        self.refresh_display();
        self.expression.grab_focus();
    }

    fn evaluate(&self) {
        let outcome = {
            let mut state = self.state.borrow_mut();
            state.evaluate()
        };
        self.refresh_display();
        if outcome.is_ok() {
            self.rebuild_history();
        }
        self.expression.grab_focus();
    }

    fn copy_result(&self) {
        let text = self.state.borrow().result_text().to_string();
        if let Some(display) = gdk::Display::default() {
            display.clipboard().set_text(&text);
        }
    }

    fn paste_clipboard(&self) {
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let weak = self.self_weak.borrow().clone();
        display
            .clipboard()
            .read_text_async(None::<&gio::Cancellable>, move |result| {
                let Ok(Some(text)) = result else {
                    return;
                };
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    this.insert_text(trimmed);
                }
            });
    }

    fn on_key_pressed(&self, keyval: gdk::Key, modifiers: gdk::ModifierType) -> Propagation {
        if modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
            return match keyval.to_lower() {
                gdk::Key::c => {
                    self.copy_result();
                    Propagation::Stop
                }
                gdk::Key::v => {
                    self.paste_clipboard();
                    Propagation::Stop
                }
                gdk::Key::h => {
                    self.history_toggle
                        .set_active(!self.history_toggle.is_active());
                    Propagation::Stop
                }
                _ => Propagation::Proceed,
            };
        }
        match keyval {
            gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::equal => {
                self.evaluate();
                Propagation::Stop
            }
            gdk::Key::Escape => {
                self.clear_entry();
                Propagation::Stop
            }
            gdk::Key::BackSpace => {
                self.backspace();
                Propagation::Stop
            }
            gdk::Key::KP_Add => {
                self.insert_text("+");
                Propagation::Stop
            }
            gdk::Key::KP_Subtract => {
                self.insert_text("−");
                Propagation::Stop
            }
            gdk::Key::KP_Multiply => {
                self.insert_text("×");
                Propagation::Stop
            }
            gdk::Key::KP_Divide => {
                self.insert_text("÷");
                Propagation::Stop
            }
            gdk::Key::KP_Decimal => {
                self.insert_text(".");
                Propagation::Stop
            }
            _ => {
                if let Some(ch) = keyval.to_unicode() {
                    if ch == '=' {
                        self.evaluate();
                        return Propagation::Stop;
                    }
                    if is_calc_input_char(ch) {
                        let mut buffer = [0u8; 4];
                        self.insert_text(ch.encode_utf8(&mut buffer));
                        return Propagation::Stop;
                    }
                }
                Propagation::Proceed
            }
        }
    }

    fn sync_entry(&self, text: &str) {
        self.syncing.set(true);
        if self.expression.text().as_str() != text {
            self.expression.set_text(text);
        }
        self.expression.set_position(-1);
        self.syncing.set(false);
    }

    fn load_expression_from_history(&self, index: usize) {
        let loaded: Option<String> = {
            let mut state = self.state.borrow_mut();
            if state.reuse_expression(index) {
                Some(String::from(state.expression()))
            } else {
                None
            }
        };
        if let Some(expression) = loaded {
            self.sync_entry(&expression);
            self.refresh_display();
            self.expression.grab_focus();
        }
    }

    fn insert_result_from_history(&self, index: usize) {
        let result: Option<String> = self
            .state
            .borrow()
            .history()
            .result_at(index)
            .map(String::from);
        if let Some(result) = result {
            self.insert_text(&result);
        }
    }

    fn refresh_display(&self) {
        let (result_text, is_error, memory_display, memory_empty) = {
            let state = self.state.borrow();
            (
                state.result_text().to_string(),
                state.result_is_error(),
                state.memory().display(),
                state.memory().is_empty(),
            )
        };
        self.result.set_label(&result_text);
        if is_error {
            self.result.add_css_class("calc-result-error");
        } else {
            self.result.remove_css_class("calc-result-error");
        }
        self.memory_indicator.set_visible(!memory_empty);
        self.memory_indicator
            .set_tooltip_text(Some(&format!("Memory: {memory_display}")));
    }

    fn rebuild_history(&self) {
        while let Some(child) = self.history_list.first_child() {
            self.history_list.remove(&child);
        }
        let entries: Vec<HistoryEntry> = self.state.borrow().history().entries().to_vec();
        let has_entries = !entries.is_empty();
        self.history_list.set_visible(has_entries);
        self.history_empty.set_visible(!has_entries);
        let weak = self.self_weak.borrow().clone();

        for (index, entry) in entries.into_iter().enumerate() {
            let row = ListBoxRow::new();
            row.add_css_class("calc-history-row");
            row.set_selectable(false);
            row.set_activatable(false);

            let content = GtkBox::new(Orientation::Vertical, 2);
            let top = GtkBox::new(Orientation::Horizontal, 6);

            let expression_button = Button::with_label(&entry.expression);
            expression_button.add_css_class("calc-history-expr");
            expression_button.add_css_class(tupai::style::FLAT);
            expression_button.set_halign(Align::Start);
            expression_button.set_hexpand(true);
            expression_button.set_tooltip_text(Some("Reuse expression"));
            {
                let weak = weak.clone();
                expression_button.connect_clicked(move |_| {
                    if let Some(this) = weak.upgrade() {
                        this.load_expression_from_history(index);
                    }
                });
            }

            let time_label = Label::new(Some(&format_history_time(entry.timestamp)));
            time_label.add_css_class("calc-history-time");
            time_label.set_halign(Align::End);
            time_label.set_valign(Align::Center);

            top.append(&expression_button);
            top.append(&time_label);

            let result_button = Button::with_label(&format!("= {}", entry.result));
            result_button.add_css_class("calc-history-result");
            result_button.add_css_class(tupai::style::FLAT);
            result_button.set_halign(Align::End);
            result_button.set_hexpand(true);
            result_button.set_tooltip_text(Some("Insert result"));
            {
                let weak = weak.clone();
                result_button.connect_clicked(move |_| {
                    if let Some(this) = weak.upgrade() {
                        this.insert_result_from_history(index);
                    }
                });
            }

            content.append(&top);
            content.append(&result_button);
            row.set_child(Some(&content));
            self.history_list.append(&row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use tupai::ThemeManager;

    fn test_window(name: &str) -> Option<(Rc<CalcWindow>, PathBuf)> {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return None;
        }
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "delima-calc-test-{name}-{}-{unique}.conf",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _theme = ThemeManager::install_with_path(path.clone());
        let app = gtk::Application::builder()
            .application_id("io.delima.DelimaCalcTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let slot: Rc<RefCell<Option<Rc<CalcWindow>>>> = Rc::new(RefCell::new(None));
        let slot_for_activate = Rc::clone(&slot);
        app.connect_activate(move |app| {
            let window = CalcWindow::new(app);
            *slot_for_activate.borrow_mut() = Some(window);
            app.quit();
        });
        app.run_with_args(&["delima-calc-test"]);
        let window = slot.borrow().clone()?;
        Some((window, path))
    }

    fn pump() {
        let context = glib::MainContext::default();
        while context.pending() {
            let _ = context.iteration(false);
        }
    }

    fn collect_buttons(widget: &gtk::Widget, out: &mut Vec<(String, Button)>) {
        if let Some(button) = widget.downcast_ref::<Button>()
            && let Some(label) = button.label()
        {
            out.push((label.to_string(), button.clone()));
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_buttons(&current, out);
            child = current.next_sibling();
        }
    }

    fn all_buttons(window: &CalcWindow) -> Vec<(String, Button)> {
        let mut buttons = Vec::new();
        collect_buttons(window.window.window().upcast_ref(), &mut buttons);
        buttons
    }

    fn result_text(window: &CalcWindow) -> String {
        window.result.label().to_string()
    }

    fn click(buttons: &[(String, Button)], label: &str) {
        let (_, button) = buttons
            .iter()
            .find(|(name, _)| name == label)
            .unwrap_or_else(|| panic!("button '{label}' not found"));
        button.emit_clicked();
    }

    #[gtk::test]
    fn stylesheet_parses_without_errors() {
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let provider = CssProvider::new();
        let errors: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&errors);
        provider.connect_parsing_error(move |_, _section, error| {
            sink.borrow_mut().push(error.to_string());
        });
        provider.load_from_string(APP_CSS);
        assert!(
            errors.borrow().is_empty(),
            "CSS parse errors: {:?}",
            errors.borrow()
        );
    }

    #[gtk::test]
    fn window_builds_with_calculator_chrome_and_accent_equals() {
        let Some((window, theme_path)) = test_window("chrome") else {
            return;
        };
        assert_eq!(
            window.window.window().title().as_deref(),
            Some("Calculator")
        );
        assert_eq!(result_text(&window), "0");
        assert!(window.expression.placeholder_text().is_some());
        assert!(!window.memory_indicator.get_visible());
        assert!(!window.history_revealer.reveals_child());
        assert!(!window.scientific_revealer.reveals_child());

        let buttons = all_buttons(&window);
        let labels: Vec<&str> = buttons.iter().map(|(label, _)| label.as_str()).collect();
        for expected in [
            "Basic",
            "Scientific",
            "History",
            "DEG",
            "RAD",
            "MC",
            "MR",
            "M+",
            "M-",
            "Copy Result",
            "Paste",
            "7",
            "+",
            "C",
            "⌫",
            "=",
        ] {
            assert!(
                labels.contains(&expected),
                "missing button '{expected}' in {labels:?}"
            );
        }
        let (_, equals) = buttons
            .iter()
            .find(|(label, _)| label == "=")
            .expect("equals button");
        assert!(equals.has_css_class("tupai-suggested-action"));
        assert!(equals.has_css_class("tupai-primary"));
        assert!(equals.has_css_class("calc-key-equals"));

        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn keypad_clicks_evaluate_and_record_history() {
        let Some((window, theme_path)) = test_window("keypad") else {
            return;
        };
        let buttons = all_buttons(&window);
        click(&buttons, "7");
        click(&buttons, "+");
        click(&buttons, "2");
        assert_eq!(window.expression.text().as_str(), "7+2");
        assert_eq!(result_text(&window), "9");

        click(&buttons, "=");
        assert_eq!(window.state.borrow().history().len(), 1);
        assert_eq!(window.state.borrow().history().entries()[0].expression, "7+2");
        assert_eq!(window.history_list.observe_children().n_items(), 1);
        assert!(window.history_list.get_visible());
        assert!(!window.history_empty.get_visible());

        click(&buttons, "C");
        assert_eq!(window.expression.text().as_str(), "");
        assert_eq!(result_text(&window), "0");
        assert_eq!(window.state.borrow().history().len(), 1);

        // Division by zero shows a clear error and does not record history.
        window.expression.set_text("1/0");
        pump();
        assert_eq!(result_text(&window), "Division by zero");
        assert!(window.result.has_css_class("calc-result-error"));
        click(&buttons, "=");
        assert_eq!(window.state.borrow().history().len(), 1);

        window.expression.set_text("5+5");
        pump();
        click(&buttons, "=");
        assert_eq!(result_text(&window), "10");
        assert!(!window.result.has_css_class("calc-result-error"));
        assert_eq!(window.state.borrow().history().len(), 2);

        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn memory_buttons_update_register_and_insert_value() {
        let Some((window, theme_path)) = test_window("memory") else {
            return;
        };
        let buttons = all_buttons(&window);
        click(&buttons, "7");
        click(&buttons, "M+");
        assert_eq!(window.state.borrow().memory().value(), 7.0);
        assert!(window.memory_indicator.get_visible());

        click(&buttons, "C");
        click(&buttons, "MR");
        assert_eq!(window.expression.text().as_str(), "7");

        click(&buttons, "2");
        click(&buttons, "−");
        assert_eq!(window.expression.text().as_str(), "72−");

        click(&buttons, "C");
        window.expression.set_text("3");
        pump();
        click(&buttons, "M-");
        assert_eq!(window.state.borrow().memory().value(), 4.0);

        click(&buttons, "MC");
        assert!(window.state.borrow().memory().is_empty());
        assert!(!window.memory_indicator.get_visible());

        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn mode_angle_and_history_toggles_update_ui() {
        let Some((window, theme_path)) = test_window("toggles") else {
            return;
        };
        let buttons = all_buttons(&window);
        assert_eq!(window.state.borrow().mode(), CalculatorMode::Basic);
        click(&buttons, "Scientific");
        assert_eq!(window.state.borrow().mode(), CalculatorMode::Scientific);
        assert!(window.scientific_revealer.reveals_child());
        click(&buttons, "Basic");
        assert_eq!(window.state.borrow().mode(), CalculatorMode::Basic);
        assert!(!window.scientific_revealer.reveals_child());

        window.expression.set_text("sin(90)");
        pump();
        assert_eq!(result_text(&window), "1");
        click(&buttons, "RAD");
        assert_eq!(window.state.borrow().angle_mode(), AngleMode::Radians);
        assert_ne!(result_text(&window), "1");
        click(&buttons, "DEG");
        assert_eq!(window.state.borrow().angle_mode(), AngleMode::Degrees);
        assert_eq!(result_text(&window), "1");

        assert!(!window.state.borrow().history_open());
        click(&buttons, "History");
        assert!(window.state.borrow().history_open());
        assert!(window.history_revealer.reveals_child());
        click(&buttons, "History");
        assert!(!window.state.borrow().history_open());
        assert!(!window.history_revealer.reveals_child());

        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn history_buttons_reuse_expression_and_result() {
        let Some((window, theme_path)) = test_window("history") else {
            return;
        };
        let buttons = all_buttons(&window);
        click(&buttons, "7");
        click(&buttons, "+");
        click(&buttons, "2");
        click(&buttons, "=");
        assert_eq!(window.history_list.observe_children().n_items(), 1);

        let mut history_buttons = Vec::new();
        collect_buttons(window.history_list.upcast_ref(), &mut history_buttons);
        let history_labels: Vec<&str> = history_buttons
            .iter()
            .map(|(label, _)| label.as_str())
            .collect();
        assert!(history_labels.contains(&"7+2"), "{history_labels:?}");
        assert!(history_labels.contains(&"= 9"), "{history_labels:?}");

        window.clear_entry();
        click(&history_buttons, "7+2");
        assert_eq!(window.expression.text().as_str(), "7+2");
        assert_eq!(result_text(&window), "9");

        window.clear_entry();
        click(&history_buttons, "= 9");
        assert_eq!(window.expression.text().as_str(), "9");
        assert_eq!(result_text(&window), "9");

        // Clear history via the pane button.
        let clear_button = all_buttons(&window)
            .into_iter()
            .find(|(label, _)| label == "Clear")
            .map(|(_, button)| button)
            .expect("clear history button");
        clear_button.emit_clicked();
        assert!(window.state.borrow().history().is_empty());
        assert_eq!(window.history_list.observe_children().n_items(), 0);
        assert!(window.history_empty.get_visible());

        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn keyboard_shortcuts_build_and_evaluate_expression() {
        let Some((window, theme_path)) = test_window("keyboard") else {
            return;
        };
        let none = gdk::ModifierType::empty();
        assert_eq!(
            window.on_key_pressed(gdk::Key::_7, none),
            Propagation::Stop
        );
        window.on_key_pressed(gdk::Key::plus, none);
        window.on_key_pressed(gdk::Key::_2, none);
        assert_eq!(window.expression.text().as_str(), "7+2");
        assert_eq!(result_text(&window), "9");

        window.on_key_pressed(gdk::Key::Return, none);
        assert_eq!(window.state.borrow().history().len(), 1);
        assert_eq!(window.history_list.observe_children().n_items(), 1);

        window.on_key_pressed(gdk::Key::Escape, none);
        assert_eq!(window.expression.text().as_str(), "");
        assert_eq!(result_text(&window), "0");

        window.on_key_pressed(gdk::Key::_1, none);
        window.on_key_pressed(gdk::Key::_2, none);
        window.on_key_pressed(gdk::Key::_3, none);
        window.on_key_pressed(gdk::Key::BackSpace, none);
        assert_eq!(window.expression.text().as_str(), "12");

        window.on_key_pressed(gdk::Key::equal, none);
        assert_eq!(result_text(&window), "12");
        assert_eq!(window.state.borrow().history().len(), 2);

        window.on_key_pressed(gdk::Key::KP_Add, none);
        window.on_key_pressed(gdk::Key::KP_Subtract, none);
        assert_eq!(window.expression.text().as_str(), "12+−");

        let control = gdk::ModifierType::CONTROL_MASK;
        window.on_key_pressed(gdk::Key::h, control);
        assert!(window.state.borrow().history_open());
        window.on_key_pressed(gdk::Key::h, control);
        assert!(!window.state.borrow().history_open());

        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn window_size_is_compact_and_tracks_panel_toggles() {
        let Some((window, theme_path)) = test_window("sizing") else {
            return;
        };
        let gtk_window = window.window.window();
        assert_eq!(gtk_window.default_width(), BASIC_WIDTH);
        assert_eq!(gtk_window.default_height(), BASIC_HEIGHT);
        assert_eq!(gtk_window.size_request(), (MIN_WIDTH, MIN_HEIGHT));

        let buttons = all_buttons(&window);
        click(&buttons, "Scientific");
        assert_eq!(gtk_window.default_width(), SCIENTIFIC_WIDTH);
        assert_eq!(gtk_window.default_height(), BASIC_HEIGHT + SCIENTIFIC_EXTRA_HEIGHT);

        click(&buttons, "History");
        assert_eq!(
            gtk_window.default_width(),
            SCIENTIFIC_WIDTH + HISTORY_EXTRA_WIDTH
        );
        click(&buttons, "History");
        assert_eq!(gtk_window.default_width(), SCIENTIFIC_WIDTH);

        click(&buttons, "Basic");
        assert_eq!(gtk_window.default_width(), BASIC_WIDTH);
        assert_eq!(gtk_window.default_height(), BASIC_HEIGHT);

        let _ = std::fs::remove_file(theme_path);
    }

    #[test]
    fn calc_input_filter_accepts_operators_and_functions() {
        for ch in ['7', '+', '-', '*', '/', '^', '(', ')', '.', '%', '!', 's', 'π', '×', '÷', '−'] {
            assert!(is_calc_input_char(ch), "expected {ch:?} to be accepted");
        }
        assert!(!is_calc_input_char('@'));
        assert!(!is_calc_input_char('\n'));
    }

}
