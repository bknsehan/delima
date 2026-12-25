//! `delima-text-editor` application entry point.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use delima_text_editor::ui::EditorWindow;
use delima_text_editor::{APP_ID, ICON_NAME};
use gtk::gio;
use gtk::prelude::*;
use tupai::{ThemeManager, TupaiApplication};

thread_local! {
    static WINDOW: RefCell<Option<Rc<EditorWindow>>> = const { RefCell::new(None) };
}

fn ensure_window(application: &gtk::Application, theme: &ThemeManager) -> Rc<EditorWindow> {
    if let Some(window) = WINDOW.with(|slot| slot.borrow().clone()) {
        return window;
    }
    let window = EditorWindow::new(application, theme);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window
}

fn main() -> gtk::glib::ExitCode {
    let app = TupaiApplication::new(APP_ID);
    gtk::Window::set_default_icon_name(ICON_NAME);
    app.application().set_flags(gio::ApplicationFlags::HANDLES_OPEN);

    let theme = app.theme().clone();
    app.connect_activate(|application, theme| {
        let already_open = WINDOW.with(|slot| slot.borrow().is_some());
        let window = ensure_window(application, theme);
        if !already_open {
            window.restore_session();
        }
        window.present();
    });
    app.application().connect_open(move |application, files, _| {
        let window = ensure_window(application, &theme);
        for file in files {
            if let Some(path) = file.path() {
                let path: PathBuf = path;
                window.open_path(&path);
            }
        }
        window.present();
    });
    app.run()
}
