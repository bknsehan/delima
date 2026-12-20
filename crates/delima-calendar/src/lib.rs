//! Pure model and GTK4 interface for `delima-calendar`.
//!
//! [`date`] holds civil Gregorian math, ISO weeks and clock formatting;
//! [`event`] the event model; [`store`] atomic local persistence; [`ics`]
//! pure-Rust `.ics` import/export; and [`ui`] the Tupai GTK4 interface.

#![forbid(unsafe_code)]

pub mod date;
pub mod event;
pub mod ics;
pub mod store;
pub mod ui;

/// GApplication identifier used by the calendar.
pub const APP_ID: &str = "io.delima.DelimaCalendar";
/// Visible application name.
pub const APP_NAME: &str = "Calendar";
/// Icon name shared with the desktop entry.
pub const ICON_NAME: &str = "delima-calendar";

pub use date::{
    CivilDate, IsoWeek, MAX_YEAR, MIN_YEAR, TimeOfDay, Weekday, days_in_month, format_long_date,
    format_month_year, format_short_date, is_leap_year, month_grid, month_name, month_short_name,
};
pub use event::{
    CalendarEvent, EventError, events_between, events_on_day, merge_events, next_event_id,
    sort_events,
};
pub use ics::{IcsError, export_ics, import_ics};
pub use store::{EventStore, StoreError, default_store_path};
pub use ui::{
    CalendarConfig, CalendarWindow, ViewMode, ensure_ics_extension, parse_event_form,
};

#[cfg(test)]
mod tests {
    use super::{APP_ID, APP_NAME, ICON_NAME};

    /// Mirrors `delima_ipc::app_ids_match`: equal normalized alphanumerics or
    /// equal normalized final dotted segment.
    fn normalize_id(value: &str) -> String {
        value
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .map(|ch| ch.to_ascii_lowercase())
            .collect()
    }

    fn last_segment(value: &str) -> String {
        normalize_id(value.rsplit('.').next().unwrap_or(value))
    }

    fn app_ids_match(left: &str, right: &str) -> bool {
        normalize_id(left) == normalize_id(right) || last_segment(left) == last_segment(right)
    }

    #[test]
    fn app_constants_match_desktop_entry() {
        assert_eq!(APP_ID, "io.delima.DelimaCalendar");
        assert_eq!(APP_NAME, "Calendar");
        assert_eq!(ICON_NAME, "delima-calendar");

        let desktop = include_str!("../data/delima-calendar.desktop");
        assert!(desktop.contains("Name=Calendar"));
        assert!(desktop.contains("Icon=delima-calendar"));
        assert!(desktop.contains("Categories=Office;Calendar;GTK;"));
        assert!(desktop.contains("MimeType=text/calendar;"));
        assert!(desktop.contains("StartupWMClass=io.delima.DelimaCalendar"));
        let wm_class = desktop
            .lines()
            .find_map(|line| line.strip_prefix("StartupWMClass="))
            .expect("StartupWMClass in desktop entry");
        assert!(app_ids_match(APP_ID, wm_class));
    }
}
