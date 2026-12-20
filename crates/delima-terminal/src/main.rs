//! DELIMA terminal entry point.

use gtk::glib;

fn main() -> glib::ExitCode {
    delima_terminal::app::run()
}
