//! Tupai + GtkSourceView 5 UI for `delima-text-editor`.

use std::path::Path;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{Label, Orientation, ScrolledWindow};
use sourceview5::prelude::*;
use tupai::{ThemeManager, TupaiWindow};

use crate::{APP_NAME, ICON_NAME};

/// Main editor window placeholder (full UI implemented in Track 4).
pub struct EditorWindow {
    window: TupaiWindow,
    view: sourceview5::View,
}

impl EditorWindow {
    /// Constructs a new editor window wired to the shared Tupai theme.
    pub fn new(application: &gtk::Application, _theme: &ThemeManager) -> Rc<Self> {
        let window = TupaiWindow::new(application, APP_NAME);
        window.window().set_default_size(1100, 720);
        window.window().set_icon_name(Some(ICON_NAME));

        let buffer = sourceview5::Buffer::new(None);
        let view = sourceview5::View::with_buffer(&buffer);
        view.set_show_line_numbers(true);
        view.set_highlight_current_line(true);
        view.set_monospace(true);
        view.set_tab_width(4);
        view.set_insert_spaces_instead_of_tabs(true);
        view.set_auto_indent(true);

        let scroller = ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&view)
            .build();

        let status = Label::new(Some("Ready"));
        status.set_halign(gtk::Align::Start);
        status.add_css_class("tupai-caption");
        status.set_margin_start(10);
        status.set_margin_end(10);
        status.set_margin_top(4);
        status.set_margin_bottom(4);

        let body = gtk::Box::new(Orientation::Vertical, 0);
        body.append(&scroller);
        body.append(&status);
        window.content().append(&body);

        Rc::new(Self { window, view })
    }

    /// Presents the editor window.
    pub fn present(&self) {
        self.window.present();
    }

    /// Opens a path (file or folder) into the editor.
    pub fn open_path(&self, path: &Path) {
        if let Ok(loaded) = crate::document::load_file(path) {
            self.view.buffer().set_text(&loaded.text);
        }
    }
}
