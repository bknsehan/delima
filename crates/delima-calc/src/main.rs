//! `delima-calc`: the DELIMA Calculator application entry point.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;

use delima_calc::ui::CalcWindow;
use delima_calc::{APP_ID, ICON_NAME};
use tupai::TupaiApplication;

thread_local! {
    static WINDOW: RefCell<Option<Rc<CalcWindow>>> = const { RefCell::new(None) };
}

fn activate(application: &gtk::Application) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        window.present();
        return;
    }
    let window = CalcWindow::new(application);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.present();
}

fn main() -> gtk::glib::ExitCode {
    let app = TupaiApplication::new(APP_ID);
    gtk::Window::set_default_icon_name(ICON_NAME);
    app.connect_activate(|application, _theme| activate(application));
    app.run()
}
