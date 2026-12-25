//! Bottom status bar for `delima-text-editor` with interactive popovers.

use std::rc::Rc;

use gtk::prelude::*;
use gtk::{Align, Button, Label, MenuButton, Orientation, Popover, ScrolledWindow};
use sourceview5::LanguageManager;

use crate::document::{IndentStyle, LineEnding};

/// Callback hooks emitted when the user changes document settings from the status bar.
pub struct StatusCallbacks {
    pub on_language: Rc<dyn Fn(Option<String>)>,
    pub on_toggle_eol: Rc<dyn Fn()>,
    pub on_indent: Rc<dyn Fn(IndentStyle)>,
}

/// Status bar showing cursor position, language, encoding, line ending, and indentation.
pub struct StatusBar {
    root: gtk::Box,
    cursor_label: Label,
    lang_button: MenuButton,
    encoding_label: Label,
    eol_button: Button,
    indent_button: MenuButton,
}

impl StatusBar {
    /// Builds the compact bottom status strip.
    pub fn new(callbacks: StatusCallbacks) -> Rc<Self> {
        let root = gtk::Box::new(Orientation::Horizontal, 8);
        root.add_css_class("delima-editor-status");

        let cursor_label = Label::new(Some("Ln 1, Col 1"));
        cursor_label.set_halign(Align::Start);

        let spacer = gtk::Box::new(Orientation::Horizontal, 0);
        spacer.set_hexpand(true);

        let lang_button = MenuButton::new();
        lang_button.set_label("Plain Text");
        lang_button.add_css_class("delima-editor-status-btn");
        lang_button.set_tooltip_text(Some("Select syntax highlighting language"));
        lang_button.set_popover(Some(&build_language_popover(
            &lang_button,
            callbacks.on_language,
        )));

        let encoding_label = Label::new(Some("UTF-8"));
        encoding_label.set_margin_start(4);
        encoding_label.set_margin_end(4);

        let eol_button = Button::with_label("LF");
        eol_button.add_css_class("delima-editor-status-btn");
        eol_button.set_tooltip_text(Some("Toggle line ending (LF / CRLF)"));
        {
            let on_toggle_eol = callbacks.on_toggle_eol;
            eol_button.connect_clicked(move |_| on_toggle_eol());
        }

        let indent_button = MenuButton::new();
        indent_button.set_label("Spaces: 4");
        indent_button.add_css_class("delima-editor-status-btn");
        indent_button.set_tooltip_text(Some("Select indentation style"));
        indent_button.set_popover(Some(&build_indent_popover(
            &indent_button,
            callbacks.on_indent,
        )));

        root.append(&cursor_label);
        root.append(&spacer);
        root.append(&lang_button);
        root.append(&encoding_label);
        root.append(&eol_button);
        root.append(&indent_button);

        Rc::new(Self {
            root,
            cursor_label,
            lang_button,
            encoding_label,
            eol_button,
            indent_button,
        })
    }

    /// Root GTK widget.
    #[must_use]
    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Updates cursor line/column and optional selected character count.
    pub fn set_cursor(&self, line: i32, col: i32, selection_len: Option<usize>) {
        match selection_len.filter(|n| *n > 0) {
            Some(sel) => self
                .cursor_label
                .set_label(&format!("Ln {}, Col {} ({sel} sel)", line + 1, col + 1)),
            None => self
                .cursor_label
                .set_label(&format!("Ln {}, Col {}", line + 1, col + 1)),
        }
    }

    /// Updates the language display name.
    pub fn set_language(&self, lang_name: Option<&str>) {
        self.lang_button.set_label(lang_name.unwrap_or("Plain Text"));
    }

    /// Updates encoding label (`UTF-8` or `UTF-8 BOM`).
    pub fn set_encoding(&self, has_bom: bool) {
        self.encoding_label
            .set_label(if has_bom { "UTF-8 BOM" } else { "UTF-8" });
    }

    /// Updates line-ending label (`LF` or `CRLF`).
    pub fn set_line_ending(&self, eol: LineEnding) {
        self.eol_button.set_label(eol.label());
    }

    /// Updates indentation label (`Spaces: 4`, `Tabs: 4`, etc.).
    pub fn set_indent(&self, indent: IndentStyle) {
        let text = match indent {
            IndentStyle::Spaces(n) => format!("Spaces: {n}"),
            IndentStyle::Tabs(n) => format!("Tabs: {n}"),
        };
        self.indent_button.set_label(&text);
    }
}

fn build_language_popover(
    anchor: &MenuButton,
    on_language: Rc<dyn Fn(Option<String>)>,
) -> Popover {
    let popover = Popover::new();
    let list = gtk::Box::new(Orientation::Vertical, 2);
    list.set_margin_top(6);
    list.set_margin_bottom(6);
    list.set_margin_start(6);
    list.set_margin_end(6);

    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Filter languages…"));
    search.set_margin_bottom(4);

    let rows_box = gtk::Box::new(Orientation::Vertical, 1);
    let mut rows: Vec<(String, Button)> = Vec::new();

    let plain_btn = Button::with_label("Plain Text");
    plain_btn.add_css_class("delima-editor-sidebar-row");
    plain_btn.set_halign(Align::Fill);
    {
        let pop = popover.clone();
        let cb = Rc::clone(&on_language);
        plain_btn.connect_clicked(move |_| {
            cb(None);
            pop.popdown();
        });
    }
    rows_box.append(&plain_btn);
    rows.push(("plain text".to_string(), plain_btn));

    let mgr = LanguageManager::default();
    let mut langs: Vec<(String, String)> = mgr
        .language_ids()
        .into_iter()
        .filter_map(|id| {
            let lang = mgr.language(&id)?;
            Some((id.to_string(), lang.name().to_string()))
        })
        .collect();
    langs.sort_by(|a, b| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()));

    for (id, name) in langs {
        let btn = Button::with_label(&name);
        btn.add_css_class("delima-editor-sidebar-row");
        btn.set_halign(Align::Fill);
        let pop = popover.clone();
        let cb = Rc::clone(&on_language);
        let id_owned = id.clone();
        btn.connect_clicked(move |_| {
            cb(Some(id_owned.clone()));
            pop.popdown();
        });
        rows_box.append(&btn);
        rows.push((format!("{} {}", name.to_ascii_lowercase(), id.to_ascii_lowercase()), btn));
    }

    search.connect_search_changed(move |entry| {
        let q = entry.text().trim().to_ascii_lowercase();
        for (haystack, btn) in &rows {
            btn.set_visible(q.is_empty() || haystack.contains(&q));
        }
    });

    let scroller = ScrolledWindow::builder()
        .min_content_width(210)
        .min_content_height(240)
        .max_content_height(320)
        .child(&rows_box)
        .build();

    list.append(&search);
    list.append(&scroller);
    popover.set_child(Some(&list));
    let _ = anchor;
    popover
}

fn build_indent_popover(anchor: &MenuButton, on_indent: Rc<dyn Fn(IndentStyle)>) -> Popover {
    let popover = Popover::new();
    let list = gtk::Box::new(Orientation::Vertical, 2);
    list.set_margin_top(6);
    list.set_margin_bottom(6);
    list.set_margin_start(6);
    list.set_margin_end(6);

    let options = [
        ("Spaces: 2", IndentStyle::Spaces(2)),
        ("Spaces: 4", IndentStyle::Spaces(4)),
        ("Spaces: 8", IndentStyle::Spaces(8)),
        ("Tabs: 2", IndentStyle::Tabs(2)),
        ("Tabs: 4", IndentStyle::Tabs(4)),
        ("Tabs: 8", IndentStyle::Tabs(8)),
    ];
    for (label, style) in options {
        let btn = Button::with_label(label);
        btn.add_css_class("delima-editor-sidebar-row");
        let pop = popover.clone();
        let cb = Rc::clone(&on_indent);
        btn.connect_clicked(move |_| {
            cb(style);
            pop.popdown();
        });
        list.append(&btn);
    }

    popover.set_child(Some(&list));
    let _ = anchor;
    popover
}
