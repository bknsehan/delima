//! `delima-calendar`: the DELIMA Calendar application entry point.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use delima_calendar::{
    APP_ID, CalendarConfig, CalendarWindow, CivilDate, ICON_NAME, default_store_path,
};
use gtk::gio::prelude::ApplicationExtManual;
use tupai::{ThemeManager, TupaiApplication};

thread_local! {
    static WINDOW: RefCell<Option<Rc<CalendarWindow>>> = const { RefCell::new(None) };
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    date: Option<CivilDate>,
    open: Option<PathBuf>,
    help: bool,
}

impl Options {
    fn parse<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut options = Self::default();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            let text = arg.to_string_lossy().into_owned();
            if text == "-h" || text == "--help" {
                options.help = true;
            } else if text == "--date" {
                let value = iter
                    .next()
                    .ok_or_else(|| "--date needs a YYYY-MM-DD value".to_string())?;
                let value = value.to_string_lossy();
                options.date = Some(CivilDate::parse(&value).ok_or_else(|| {
                    format!("Invalid date '{value}'; expected YYYY-MM-DD")
                })?);
            } else if let Some(value) = text.strip_prefix("--date=") {
                options.date = Some(CivilDate::parse(value).ok_or_else(|| {
                    format!("Invalid date '{value}'; expected YYYY-MM-DD")
                })?);
            } else if text == "--open" {
                let value = iter
                    .next()
                    .ok_or_else(|| "--open needs an .ics file path".to_string())?;
                options.open = Some(PathBuf::from(value));
            } else if let Some(value) = text.strip_prefix("--open=") {
                if value.is_empty() {
                    return Err("--open needs an .ics file path".to_string());
                }
                options.open = Some(PathBuf::from(value));
            } else if text.starts_with('-') && text != "-" {
                return Err(format!("Unknown option '{text}'"));
            } else {
                return Err(format!("Unexpected argument '{text}'"));
            }
        }
        Ok(options)
    }
}

fn usage() -> &'static str {
    "Usage: delima-calendar [OPTIONS]\n\nCalendar for the DELIMA desktop.\n\nOptions:\n  --date YYYY-MM-DD   Open with the given date selected\n  --open <file.ics>   Import events from an iCalendar file\n  -h, --help          Show this help\n"
}

fn activate(application: &gtk::Application, config: CalendarConfig) {
    let existing = WINDOW.with(|slot| slot.borrow().clone());
    if let Some(window) = existing {
        if let Some(date) = config.initial_date {
            window.select_date(date);
        }
        if let Some(path) = config.open_ics.as_deref() {
            let _ = window.import_ics_path(path);
        }
        window.present();
        return;
    }
    let window = CalendarWindow::new(application, config);
    WINDOW.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&window)));
    window.present();
}

fn build_config(options: &Options, theme: &ThemeManager) -> CalendarConfig {
    CalendarConfig {
        store_path: default_store_path(),
        initial_date: options.date,
        today: None,
        clock_24h: theme.clock_24h(),
        open_ics: options.open.clone(),
    }
}

fn main() -> gtk::glib::ExitCode {
    let options = match Options::parse(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("delima-calendar: {message}");
            eprint!("{}", usage());
            return gtk::glib::ExitCode::FAILURE;
        }
    };
    if options.help {
        print!("{}", usage());
        return gtk::glib::ExitCode::SUCCESS;
    }

    let app = TupaiApplication::new(APP_ID);
    gtk::Window::set_default_icon_name(ICON_NAME);
    let pending = RefCell::new(Some(options));
    app.connect_activate(move |application, theme| {
        let options = pending.borrow_mut().take().unwrap_or_default();
        let config = build_config(&options, theme);
        activate(application, config);
    });

    // Do not hand application-specific flags to GApplication.
    let program = std::env::args_os()
        .next()
        .map(|arg| arg.to_string_lossy().into_owned())
        .unwrap_or_else(|| "delima-calendar".to_string());
    app.application().run_with_args(&[program])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn options_parse_date_open_and_help() {
        assert_eq!(
            Options::parse(args(&["--help"])),
            Ok(Options {
                date: None,
                open: None,
                help: true,
            })
        );
        assert_eq!(
            Options::parse(args(&["-h"])),
            Ok(Options {
                date: None,
                open: None,
                help: true,
            })
        );
        let date = CivilDate::new(2026, 12, 18).expect("date");
        assert_eq!(
            Options::parse(args(&["--date", "2026-12-18"])),
            Ok(Options {
                date: Some(date),
                open: None,
                help: false,
            })
        );
        assert_eq!(
            Options::parse(args(&["--date=2026-12-18", "--open=/tmp/cal.ics"])),
            Ok(Options {
                date: Some(date),
                open: Some(PathBuf::from("/tmp/cal.ics")),
                help: false,
            })
        );
        assert_eq!(
            Options::parse(args(&["--open", "/tmp/cal.ics", "--date", "2026-12-18"])),
            Ok(Options {
                date: Some(date),
                open: Some(PathBuf::from("/tmp/cal.ics")),
                help: false,
            })
        );
    }

    #[test]
    fn options_reject_invalid_values_and_unknown_flags() {
        assert!(Options::parse(args(&["--date"])).is_err());
        assert!(Options::parse(args(&["--date", "2026-13-40"])).is_err());
        assert!(Options::parse(args(&["--date=bad"])).is_err());
        assert!(Options::parse(args(&["--open"])).is_err());
        assert!(Options::parse(args(&["--open="])).is_err());
        assert!(Options::parse(args(&["--bogus"])).is_err());
        assert!(Options::parse(args(&["positional"])).is_err());
    }

    #[test]
    fn usage_documents_all_supported_flags() {
        let text = usage();
        assert!(text.contains("--date YYYY-MM-DD"));
        assert!(text.contains("--open <file.ics>"));
        assert!(text.contains("-h, --help"));
    }
}
