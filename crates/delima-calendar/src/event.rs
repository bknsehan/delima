//! Calendar event model, sorting, querying and validation.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::date::{CivilDate, TimeOfDay};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Generates a process-unique event identifier without external crates.
#[must_use]
pub fn next_event_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("evt-{nanos:x}-{sequence:x}")
}

/// Why an event cannot be stored or displayed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventError {
    /// Identifier missing.
    EmptyId,
    /// Title missing or whitespace-only.
    EmptyTitle,
    /// A timed event has no start time.
    MissingStart,
    /// End time precedes start time.
    EndBeforeStart,
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyId => f.write_str("The event has no identifier."),
            Self::EmptyTitle => f.write_str("Enter a title."),
            Self::MissingStart => f.write_str("Enter a start time or mark the event all day."),
            Self::EndBeforeStart => {
                f.write_str("End time must be at or after the start time.")
            }
        }
    }
}

impl std::error::Error for EventError {}

/// One calendar entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarEvent {
    /// Stable identifier (also used as the iCalendar `UID`).
    pub id: String,
    /// Visible title; never empty after validation.
    pub title: String,
    /// Date the event belongs to.
    pub date: CivilDate,
    /// Optional start time (`HH:MM`); `None` for all-day events.
    pub start: Option<TimeOfDay>,
    /// Optional end time (`HH:MM`).
    pub end: Option<TimeOfDay>,
    /// True for date-only events without clock times.
    pub all_day: bool,
    /// Optional place.
    pub location: String,
    /// Optional free-form notes.
    pub notes: String,
}

impl CalendarEvent {
    /// Builds a timed placeholder event with a fresh identifier.
    #[must_use]
    pub fn new(title: impl Into<String>, date: CivilDate) -> Self {
        Self {
            id: next_event_id(),
            title: title.into(),
            date,
            start: None,
            end: None,
            all_day: false,
            location: String::new(),
            notes: String::new(),
        }
    }

    /// Builds an all-day event with a fresh identifier.
    #[must_use]
    pub fn all_day(title: impl Into<String>, date: CivilDate) -> Self {
        Self {
            all_day: true,
            ..Self::new(title, date)
        }
    }

    /// Replaces the identifier (useful for deterministic tests and imports).
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    /// Sets the start time.
    #[must_use]
    pub fn starting_at(mut self, start: TimeOfDay) -> Self {
        self.start = Some(start);
        self.end = None;
        self.all_day = false;
        self
    }

    /// Sets the end time.
    #[must_use]
    pub fn ending_at(mut self, end: TimeOfDay) -> Self {
        self.end = Some(end);
        self
    }

    /// Sets the location.
    #[must_use]
    pub fn at_location(mut self, location: impl Into<String>) -> Self {
        self.location = location.into();
        self
    }

    /// Sets the notes.
    #[must_use]
    pub fn with_notes(mut self, notes: impl Into<String>) -> Self {
        self.notes = notes.into();
        self
    }

    /// Trims text fields and drops clock times from all-day events so the
    /// invariant `all_day || start.is_some()` holds for valid events.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.title = self.title.trim().to_string();
        self.location = self.location.trim().to_string();
        self.notes = self.notes.trim().to_string();
        if self.all_day {
            self.start = None;
            self.end = None;
        }
        self
    }

    /// Checks the event invariants.
    pub fn validate(&self) -> Result<(), EventError> {
        if self.id.trim().is_empty() {
            return Err(EventError::EmptyId);
        }
        if self.title.trim().is_empty() {
            return Err(EventError::EmptyTitle);
        }
        if self.all_day {
            return Ok(());
        }
        let Some(start) = self.start else {
            return Err(EventError::MissingStart);
        };
        if let Some(end) = self.end
            && end < start
        {
            return Err(EventError::EndBeforeStart);
        }
        Ok(())
    }

    /// Time label respecting the user's 12h/24h preference.
    #[must_use]
    pub fn time_label(&self, clock_24h: bool) -> String {
        if self.all_day {
            return "All day".to_string();
        }
        match (self.start, self.end) {
            (Some(start), Some(end)) => format!(
                "{} – {}",
                start.format_clock(clock_24h),
                end.format_clock(clock_24h)
            ),
            (Some(start), None) => start.format_clock(clock_24h),
            (None, Some(end)) => format!("Until {}", end.format_clock(clock_24h)),
            (None, None) => "No time".to_string(),
        }
    }
}

fn sort_key(event: &CalendarEvent) -> (CivilDate, u8, u16, u16, String, String) {
    let rank = if event.all_day { 0 } else { 1 };
    let start = event.start.map_or(0, TimeOfDay::minutes);
    let end = event.end.map_or(u16::MAX, TimeOfDay::minutes);
    (
        event.date,
        rank,
        start,
        end,
        event.title.to_lowercase(),
        event.id.clone(),
    )
}

/// Sorts events chronologically: date, all-day first, start time, end time,
/// then title and id as deterministic tie-breakers.
pub fn sort_events(events: &mut [CalendarEvent]) {
    events.sort_by_key(sort_key);
}

/// Returns references to events on `date`, sorted chronologically.
#[must_use]
pub fn events_on_day<'a>(events: &'a [CalendarEvent], date: CivilDate) -> Vec<&'a CalendarEvent> {
    let mut found: Vec<&CalendarEvent> = events.iter().filter(|event| event.date == date).collect();
    found.sort_by_key(|event| sort_key(event));
    found
}

/// Returns references to events between `start` and `end` inclusive, sorted
/// chronologically.
#[must_use]
pub fn events_between<'a>(
    events: &'a [CalendarEvent],
    start: CivilDate,
    end: CivilDate,
) -> Vec<&'a CalendarEvent> {
    let mut found: Vec<&CalendarEvent> = events
        .iter()
        .filter(|event| event.date >= start && event.date <= end)
        .collect();
    found.sort_by_key(|event| sort_key(event));
    found
}

/// Merges imported events into an existing collection by identifier:
/// matching ids are replaced, new ids are appended, and the result is sorted.
#[must_use]
pub fn merge_events(
    existing: Vec<CalendarEvent>,
    incoming: Vec<CalendarEvent>,
) -> Vec<CalendarEvent> {
    let mut merged = existing;
    for event in incoming {
        if let Some(slot) = merged.iter_mut().find(|candidate| candidate.id == event.id) {
            *slot = event;
        } else {
            merged.push(event);
        }
    }
    sort_events(&mut merged);
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: i32, day: i32) -> CivilDate {
        CivilDate::new(year, month, day).expect("valid date")
    }

    fn time(hour: u32, minute: u32) -> TimeOfDay {
        TimeOfDay::new(hour, minute).expect("valid time")
    }

    fn event(id: &str, title: &str, date: CivilDate) -> CalendarEvent {
        CalendarEvent::new(title, date).with_id(id)
    }

    #[test]
    fn event_ids_are_unique_and_non_empty() {
        let first = next_event_id();
        let second = next_event_id();
        assert!(!first.is_empty());
        assert_ne!(first, second);
        assert!(first.starts_with("evt-"));
    }

    #[test]
    fn validation_rejects_empty_title_and_inconsistent_times() {
        let mut entry = event("e1", "   ", date(2026, 12, 18));
        assert_eq!(entry.validate(), Err(EventError::EmptyTitle));
        entry.title = "Standup".into();
        entry.all_day = false;
        entry.start = None;
        assert_eq!(entry.validate(), Err(EventError::MissingStart));
        entry.start = Some(time(11, 0));
        entry.end = Some(time(10, 0));
        assert_eq!(entry.validate(), Err(EventError::EndBeforeStart));
        entry.end = Some(time(11, 0));
        assert_eq!(entry.validate(), Ok(()));

        let mut missing_id = event(" ", "Standup", date(2026, 12, 18));
        missing_id.start = Some(time(9, 0));
        assert_eq!(missing_id.validate(), Err(EventError::EmptyId));

        let all_day = CalendarEvent::all_day("Holiday", date(2026, 12, 18));
        assert_eq!(all_day.validate(), Ok(()));
    }

    #[test]
    fn normalization_trims_text_and_clears_all_day_times() {
        let entry = CalendarEvent::new("  Standup  ", date(2026, 12, 18))
            .with_id("e1")
            .at_location("  Room 4  ")
            .with_notes("  Agenda\nline  ")
            .starting_at(time(9, 0))
            .ending_at(time(9, 30))
            .normalized();
        assert_eq!(entry.title, "Standup");
        assert_eq!(entry.location, "Room 4");
        assert_eq!(entry.notes, "Agenda\nline");
        assert_eq!(entry.start, Some(time(9, 0)));

        let mut all_day = CalendarEvent::all_day("Off", date(2026, 12, 18));
        all_day.start = Some(time(9, 0));
        all_day.end = Some(time(10, 0));
        let all_day = all_day.normalized();
        assert!(all_day.all_day);
        assert_eq!(all_day.start, None);
        assert_eq!(all_day.end, None);
    }

    #[test]
    fn time_labels_follow_clock_preference() {
        let entry = CalendarEvent::new("Meeting", date(2026, 12, 18))
            .with_id("e1")
            .starting_at(time(13, 5))
            .ending_at(time(14, 30));
        assert_eq!(entry.time_label(true), "13:05 – 14:30");
        assert_eq!(entry.time_label(false), "1:05 PM – 2:30 PM");

        let single = CalendarEvent::new("Call", date(2026, 12, 18))
            .with_id("e2")
            .starting_at(time(9, 0));
        assert_eq!(single.time_label(true), "09:00");
        assert_eq!(single.time_label(false), "9:00 AM");

        let all_day = CalendarEvent::all_day("Holiday", date(2026, 12, 18));
        assert_eq!(all_day.time_label(true), "All day");
        assert_eq!(all_day.time_label(false), "All day");
    }

    #[test]
    fn sorting_orders_by_date_all_day_then_start() {
        let mut events = vec![
            event("b", "Beta", date(2026, 12, 19)).starting_at(time(8, 0)),
            event("a", "Alpha", date(2026, 12, 18)).starting_at(time(14, 0)),
            CalendarEvent::all_day("Holiday", date(2026, 12, 18)).with_id("c"),
            event("d", "Early", date(2026, 12, 18)).starting_at(time(8, 0)),
            event("e", "Early", date(2026, 12, 18)).starting_at(time(8, 0)),
        ];
        sort_events(&mut events);
        let ids: Vec<&str> = events.iter().map(|event| event.id.as_str()).collect();
        assert_eq!(ids, vec!["c", "d", "e", "a", "b"]);
    }

    #[test]
    fn day_and_range_queries_return_sorted_matches() {
        let events = vec![
            event("late", "Late", date(2026, 12, 18)).starting_at(time(16, 0)),
            event("early", "Early", date(2026, 12, 18)).starting_at(time(9, 0)),
            event("prev", "Prev", date(2026, 12, 17)).starting_at(time(9, 0)),
            event("next", "Next", date(2026, 12, 19)).starting_at(time(9, 0)),
        ];
        let on_day: Vec<&str> = events_on_day(&events, date(2026, 12, 18))
            .into_iter()
            .map(|event| event.id.as_str())
            .collect();
        assert_eq!(on_day, vec!["early", "late"]);

        let range: Vec<&str> = events_between(
            &events,
            date(2026, 12, 18),
            date(2026, 12, 19),
        )
        .into_iter()
        .map(|event| event.id.as_str())
        .collect();
        assert_eq!(range, vec!["early", "late", "next"]);

        assert!(events_on_day(&events, date(2026, 12, 25)).is_empty());
    }

    #[test]
    fn merge_events_replaces_same_id_and_appends_new_ids() {
        let existing = vec![
            event("a", "Alpha", date(2026, 12, 18)).starting_at(time(9, 0)),
            event("b", "Beta", date(2026, 12, 19)).starting_at(time(10, 0)),
        ];
        let incoming = vec![
            event("b", "Beta updated", date(2026, 12, 19)).starting_at(time(11, 0)),
            event("c", "Gamma", date(2026, 12, 20)).starting_at(time(12, 0)),
        ];
        let merged = merge_events(existing, incoming);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].id, "a");
        assert_eq!(merged[1].id, "b");
        assert_eq!(merged[1].title, "Beta updated");
        assert_eq!(merged[2].id, "c");
    }
}
