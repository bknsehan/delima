//! Incremental Find & Replace bar backed by GtkSourceView 5 `SearchContext`.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{Align, Button, Entry, Label, Orientation, ToggleButton};
use sourceview5::prelude::*;
use sourceview5::{Buffer, SearchContext, SearchSettings, View};

/// Collapsible Find & Replace bar attached to the bottom of the editor area.
pub struct FindBar {
    root: gtk::Box,
    replace_row: gtk::Box,
    find_entry: Entry,
    replace_entry: Entry,
    case_btn: ToggleButton,
    word_btn: ToggleButton,
    regex_btn: ToggleButton,
    count_label: Label,
    settings: SearchSettings,
    context: RefCell<Option<SearchContext>>,
    target_view: RefCell<Option<View>>,
}

impl FindBar {
    /// Builds the Find & Replace bar (initially hidden).
    pub fn new() -> Rc<Self> {
        let root = gtk::Box::new(Orientation::Vertical, 4);
        root.add_css_class("delima-editor-findbar");
        root.set_visible(false);

        let settings = SearchSettings::new();
        settings.set_wrap_around(true);

        // --- Find row ---
        let find_row = gtk::Box::new(Orientation::Horizontal, 6);

        let find_entry = Entry::new();
        find_entry.set_placeholder_text(Some("Find…"));
        find_entry.set_hexpand(true);

        let case_btn = ToggleButton::with_label("Aa");
        case_btn.set_tooltip_text(Some("Match case"));
        let word_btn = ToggleButton::with_label("ab");
        word_btn.set_tooltip_text(Some("Whole word"));
        let regex_btn = ToggleButton::with_label(".*");
        regex_btn.set_tooltip_text(Some("Regular expression"));

        let count_label = Label::new(Some(""));
        count_label.add_css_class("delima-editor-find-count");
        count_label.set_halign(Align::End);

        let prev_btn = Button::from_icon_name("go-up-symbolic");
        prev_btn.set_tooltip_text(Some("Previous match (Shift+Enter)"));
        let next_btn = Button::from_icon_name("go-down-symbolic");
        next_btn.set_tooltip_text(Some("Next match (Enter)"));
        let close_btn = Button::from_icon_name("window-close-symbolic");
        close_btn.set_tooltip_text(Some("Close (Esc)"));

        find_row.append(&find_entry);
        find_row.append(&case_btn);
        find_row.append(&word_btn);
        find_row.append(&regex_btn);
        find_row.append(&count_label);
        find_row.append(&prev_btn);
        find_row.append(&next_btn);
        find_row.append(&close_btn);

        // --- Replace row ---
        let replace_row = gtk::Box::new(Orientation::Horizontal, 6);
        replace_row.set_visible(false);

        let replace_entry = Entry::new();
        replace_entry.set_placeholder_text(Some("Replace with…"));
        replace_entry.set_hexpand(true);

        let replace_btn = Button::with_label("Replace");
        let replace_all_btn = Button::with_label("Replace All");

        replace_row.append(&replace_entry);
        replace_row.append(&replace_btn);
        replace_row.append(&replace_all_btn);

        root.append(&find_row);
        root.append(&replace_row);

        let bar = Rc::new(Self {
            root,
            replace_row,
            find_entry,
            replace_entry,
            case_btn,
            word_btn,
            regex_btn,
            count_label,
            settings,
            context: RefCell::new(None),
            target_view: RefCell::new(None),
        });

        // Wire search text and flags.
        {
            let bar_ref = Rc::clone(&bar);
            bar.find_entry.connect_changed(move |entry| {
                let text = entry.text();
                if text.is_empty() {
                    bar_ref.settings.set_search_text(None);
                    bar_ref.count_label.set_label("");
                } else {
                    bar_ref.settings.set_search_text(Some(&text));
                    bar_ref.find_next(true);
                }
            });
        }
        {
            let bar_ref = Rc::clone(&bar);
            bar.case_btn.connect_toggled(move |btn| {
                bar_ref.settings.set_case_sensitive(btn.is_active());
                bar_ref.update_count();
            });
        }
        {
            let bar_ref = Rc::clone(&bar);
            bar.word_btn.connect_toggled(move |btn| {
                bar_ref.settings.set_at_word_boundaries(btn.is_active());
                bar_ref.update_count();
            });
        }
        {
            let bar_ref = Rc::clone(&bar);
            bar.regex_btn.connect_toggled(move |btn| {
                bar_ref.settings.set_regex_enabled(btn.is_active());
                bar_ref.update_count();
            });
        }
        {
            let bar_ref = Rc::clone(&bar);
            bar.find_entry.connect_activate(move |_| {
                bar_ref.find_next(false);
            });
        }
        {
            let bar_ref = Rc::clone(&bar);
            prev_btn.connect_clicked(move |_| bar_ref.find_prev());
        }
        {
            let bar_ref = Rc::clone(&bar);
            next_btn.connect_clicked(move |_| bar_ref.find_next(false));
        }
        {
            let bar_ref = Rc::clone(&bar);
            replace_btn.connect_clicked(move |_| bar_ref.replace_current());
        }
        {
            let bar_ref = Rc::clone(&bar);
            replace_all_btn.connect_clicked(move |_| bar_ref.replace_all());
        }
        {
            let bar_ref = Rc::clone(&bar);
            close_btn.connect_clicked(move |_| bar_ref.hide());
        }

        // Escape closes bar; Shift+Enter searches backward.
        let key_ctrl = gtk::EventControllerKey::new();
        {
            let bar_ref = Rc::clone(&bar);
            key_ctrl.connect_key_pressed(move |_, key, _, mods| {
                if key == gtk::gdk::Key::Escape {
                    bar_ref.hide();
                    return gtk::glib::Propagation::Stop;
                }
                if (key == gtk::gdk::Key::Return || key == gtk::gdk::Key::KP_Enter)
                    && mods.contains(gtk::gdk::ModifierType::SHIFT_MASK)
                {
                    bar_ref.find_prev();
                    return gtk::glib::Propagation::Stop;
                }
                gtk::glib::Propagation::Proceed
            });
        }
        bar.root.add_controller(key_ctrl);

        bar
    }

    /// Root GTK widget to pack below the editor panes.
    #[must_use]
    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Whether the bar is currently open.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.root.is_visible()
    }

    /// Rebinds the search context to the currently focused editor pane.
    pub fn attach(self: &Rc<Self>, view: &View, buffer: &Buffer) {
        let same_buffer = self
            .context
            .borrow()
            .as_ref()
            .is_some_and(|ctx| ctx.buffer().as_ptr() == buffer.as_ptr());
        *self.target_view.borrow_mut() = Some(view.clone());
        if same_buffer {
            return;
        }
        let ctx = SearchContext::new(buffer, Some(&self.settings));
        ctx.set_highlight(self.root.is_visible());
        {
            let bar_ref = Rc::clone(self);
            ctx.connect_occurrences_count_notify(move |_| {
                bar_ref.update_count();
            });
        }
        *self.context.borrow_mut() = Some(ctx);
        self.update_count();
    }

    /// Shows the find bar (and optionally the replace row) and focuses the query box.
    pub fn show(self: &Rc<Self>, with_replace: bool) {
        self.root.set_visible(true);
        self.replace_row.set_visible(with_replace);
        if let Some(ctx) = self.context.borrow().as_ref() {
            ctx.set_highlight(true);
        }
        // Seed the query from the current single-line selection if present.
        if let Some(view) = self.target_view.borrow().clone() {
            let buffer = view.buffer();
            if let Some((start, end)) = buffer.selection_bounds() {
                let selected = buffer.text(&start, &end, false);
                if !selected.is_empty() && !selected.contains('\n') {
                    self.find_entry.set_text(&selected);
                }
            }
        }
        self.find_entry.grab_focus();
        self.find_entry.select_region(0, -1);
        self.update_count();
    }

    /// Hides the bar, clears search highlighting, and returns focus to the editor.
    pub fn hide(&self) {
        self.root.set_visible(false);
        self.replace_row.set_visible(false);
        if let Some(ctx) = self.context.borrow().as_ref() {
            ctx.set_highlight(false);
        }
        if let Some(view) = self.target_view.borrow().clone() {
            view.grab_focus();
        }
    }

    /// Jumps to the next match. When `from_start` is true, keeps the current match under cursor.
    pub fn find_next(&self, from_start: bool) {
        let Some(ctx) = self.context.borrow().clone() else {
            return;
        };
        let Some(view) = self.target_view.borrow().clone() else {
            return;
        };
        let buffer = view.buffer();
        let mut iter = if from_start {
            buffer
                .selection_bounds()
                .map(|(s, _)| s)
                .unwrap_or_else(|| buffer.iter_at_offset(buffer.cursor_position()))
        } else {
            buffer
                .selection_bounds()
                .map(|(_, e)| e)
                .unwrap_or_else(|| buffer.iter_at_offset(buffer.cursor_position()))
        };
        if let Some((mut match_start, match_end, _wrapped)) = ctx.forward(&iter) {
            buffer.select_range(&match_start, &match_end);
            view.scroll_to_iter(&mut match_start, 0.2, false, 0.0, 0.5);
        } else {
            iter = buffer.start_iter();
            if let Some((mut match_start, match_end, _)) = ctx.forward(&iter) {
                buffer.select_range(&match_start, &match_end);
                view.scroll_to_iter(&mut match_start, 0.2, false, 0.0, 0.5);
            }
        }
        self.update_count();
    }

    /// Jumps to the previous match.
    pub fn find_prev(&self) {
        let Some(ctx) = self.context.borrow().clone() else {
            return;
        };
        let Some(view) = self.target_view.borrow().clone() else {
            return;
        };
        let buffer = view.buffer();
        let iter = buffer
            .selection_bounds()
            .map(|(s, _)| s)
            .unwrap_or_else(|| buffer.iter_at_offset(buffer.cursor_position()));
        if let Some((mut match_start, match_end, _)) = ctx.backward(&iter) {
            buffer.select_range(&match_start, &match_end);
            view.scroll_to_iter(&mut match_start, 0.2, false, 0.0, 0.5);
        }
        self.update_count();
    }

    fn replace_current(&self) {
        let Some(ctx) = self.context.borrow().clone() else {
            return;
        };
        let Some(view) = self.target_view.borrow().clone() else {
            return;
        };
        let buffer = view.buffer();
        if let Some((mut start, mut end)) = buffer.selection_bounds() {
            let replacement = self.replace_entry.text();
            let _ = ctx.replace(&mut start, &mut end, &replacement);
        }
        self.find_next(false);
    }

    fn replace_all(&self) {
        let Some(ctx) = self.context.borrow().clone() else {
            return;
        };
        let replacement = self.replace_entry.text();
        let _ = ctx.replace_all(&replacement);
        self.update_count();
    }

    fn update_count(&self) {
        if self.find_entry.text().is_empty() {
            self.count_label.set_label("");
            return;
        }
        let Some(ctx) = self.context.borrow().clone() else {
            self.count_label.set_label("");
            return;
        };
        let total = ctx.occurrences_count();
        if total < 0 {
            self.count_label.set_label("…");
            return;
        }
        if total == 0 {
            self.count_label.set_label("No matches");
            return;
        }
        let pos = self.target_view.borrow().as_ref().and_then(|view| {
            let buffer = view.buffer();
            let (start, end) = buffer.selection_bounds()?;
            let idx = ctx.occurrence_position(&start, &end);
            (idx > 0).then_some(idx)
        });
        match pos {
            Some(idx) => self.count_label.set_label(&format!("{idx} / {total}")),
            None => self.count_label.set_label(&format!("{total}")),
        }
    }
}
