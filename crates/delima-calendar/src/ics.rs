//! Pure-Rust iCalendar (`.ics`) `VEVENT` export and import.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::date::{CivilDate, TimeOfDay};
use crate::event::{CalendarEvent, next_event_id};

/// Errors reported while importing an iCalendar stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IcsError {
    /// The text contains neither `BEGIN:VCALENDAR` nor `BEGIN:VEVENT`.
    NoCalendar,
    /// A `BEGIN:VEVENT` block was never closed by `END:VEVENT`.
    UnterminatedEvent,
    /// An event block had no `DTSTART` property.
    MissingStart { line: usize },
    /// A `DTSTART` value could not be interpreted.
    InvalidStart(String),
    /// A `DTEND` value could not be interpreted.
    InvalidEnd(String),
}

impl fmt::Display for IcsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCalendar => f.write_str("The file is not an iCalendar (.ics) document."),
            Self::UnterminatedEvent => f.write_str("An event block is missing END:VEVENT."),
            Self::MissingStart { line } => {
                write!(f, "The event at line {line} has no DTSTART.")
            }
            Self::InvalidStart(value) => write!(f, "Invalid DTSTART value: {value}"),
            Self::InvalidEnd(value) => write!(f, "Invalid DTEND value: {value}"),
        }
    }
}

impl std::error::Error for IcsError {}

fn compact_date(date: CivilDate) -> String {
    format!("{:04}{:02}{:02}", date.year(), date.month(), date.day())
}

fn compact_time(time: TimeOfDay) -> String {
    format!("{:02}{:02}00", time.hour(), time.minute())
}

fn utc_stamp_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let time_seconds = seconds.rem_euclid(86_400);
    let Some(date) = CivilDate::from_days_since_epoch(days) else {
        return "19700101T000000Z".to_string();
    };
    let hour = time_seconds / 3600;
    let minute = (time_seconds % 3600) / 60;
    let second = time_seconds % 60;
    format!(
        "{}T{:02}{:02}{:02}Z",
        compact_date(date),
        hour,
        minute,
        second
    )
}

/// Escapes text for an iCalendar property value.
fn escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

/// Reverses [`escape_text`].
fn unescape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') | Some('N') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(';') => out.push(';'),
            Some(',') => out.push(','),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Folds one logical iCalendar content line at 75 octets, splitting only on
/// UTF-8 character boundaries and prefixing continuation lines with a space.
fn fold_line(line: &str) -> String {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in line.chars() {
        let limit = if chunks.is_empty() { 75 } else { 74 };
        if current.len() + ch.len_utf8() > limit && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    let Some(first) = chunks.first() else {
        return String::new();
    };
    let mut out = first.clone();
    for chunk in &chunks[1..] {
        out.push_str("\r\n ");
        out.push_str(chunk);
    }
    out
}

/// Exports `events` as an RFC 5545 `VCALENDAR` document using CRLF line
/// endings, 75-octet folding and deterministic event ordering as supplied.
#[must_use]
pub fn export_ics(events: &[CalendarEvent]) -> String {
    let mut lines: Vec<String> = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".to_string(),
        "PRODID:-//DELIMA//Calendar//EN".to_string(),
        "CALSCALE:GREGORIAN".to_string(),
    ];

    for event in events {
        let event = event.clone().normalized();
        let mut block = vec!["BEGIN:VEVENT".to_string()];
        block.push(format!("UID:{}", escape_text(&event.id)));
        block.push(format!("DTSTAMP:{}", utc_stamp_now()));
        if event.all_day {
            block.push(format!(
                "DTSTART;VALUE=DATE:{}",
                compact_date(event.date)
            ));
            if let Some(next) = event.date.next_day() {
                block.push(format!("DTEND;VALUE=DATE:{}", compact_date(next)));
            }
        } else if let Some(start) = event.start {
            block.push(format!(
                "DTSTART:{}T{}",
                compact_date(event.date),
                compact_time(start)
            ));
            if let Some(end) = event.end {
                block.push(format!(
                    "DTEND:{}T{}",
                    compact_date(event.date),
                    compact_time(end)
                ));
            }
        }
        block.push(format!("SUMMARY:{}", escape_text(&event.title)));
        if !event.location.is_empty() {
            block.push(format!("LOCATION:{}", escape_text(&event.location)));
        }
        if !event.notes.is_empty() {
            block.push(format!("DESCRIPTION:{}", escape_text(&event.notes)));
        }
        block.push("END:VEVENT".to_string());
        lines.extend(block);
    }

    lines.push("END:VCALENDAR".to_string());
    let mut out = String::new();
    for line in lines {
        out.push_str(&fold_line(&line));
        out.push_str("\r\n");
    }
    out
}

/// Unfolds RFC 5545 continuation lines (CRLF/LF/CR plus leading space/tab).
fn unfold_lines(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = Vec::new();
    for raw in normalized.split('\n') {
        if let Some(rest) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t')) {
            if let Some(last) = lines.last_mut() {
                last.push_str(rest);
                continue;
            }
        }
        if raw.is_empty() {
            continue;
        }
        lines.push(raw.to_string());
    }
    lines
}

#[derive(Debug)]
struct ContentLine {
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

impl ContentLine {
    fn param(&self, key: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }
}

fn parse_content_line(line: &str) -> Option<ContentLine> {
    let mut in_quotes = false;
    let mut colon = None;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon = Some(index);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let head = &line[..colon];
    let value = line[colon + 1..].to_string();
    let mut parts = head.split(';');
    let name = parts.next()?.trim().to_ascii_uppercase();
    if name.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    for part in parts {
        if let Some((key, raw_value)) = part.split_once('=') {
            params.push((
                key.trim().to_ascii_uppercase(),
                raw_value.trim().trim_matches('"').to_string(),
            ));
        }
    }
    Some(ContentLine {
        name,
        params,
        value,
    })
}

fn parse_compact_date(value: &str) -> Option<CivilDate> {
    if value.len() != 8 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let numeric = |slice: &str| slice.parse::<i32>().ok();
    let year = numeric(&value[0..4])?;
    let month = numeric(&value[4..6])?;
    let day = numeric(&value[6..8])?;
    CivilDate::new(year, month, day)
}

fn parse_compact_time(value: &str) -> Option<TimeOfDay> {
    let trimmed = value.trim_end_matches('Z');
    if trimmed.len() != 6 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: u32 = trimmed[0..2].parse().ok()?;
    let minute: u32 = trimmed[2..4].parse().ok()?;
    let second: u32 = trimmed[4..6].parse().ok()?;
    if second >= 60 {
        return None;
    }
    TimeOfDay::new(hour, minute)
}

/// Parses a `DTSTART`/`DTEND` value into `(date, optional time)`.
fn parse_instant(
    value: &str,
    declared_date_only: bool,
) -> Result<(CivilDate, Option<TimeOfDay>), String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("empty value".to_string());
    }
    let (date_part, time_part, has_t) = match value.split_once('T') {
        Some((date, time)) => (date, Some(time), true),
        None => (value, None, false),
    };
    let date = parse_compact_date(date_part)
        .ok_or_else(|| format!("invalid date in '{value}'"))?;
    if declared_date_only || !has_t {
        return Ok((date, None));
    }
    let time_value = time_part.unwrap_or_default();
    let time = parse_compact_time(time_value)
        .ok_or_else(|| format!("invalid time in '{value}'"))?;
    Ok((date, Some(time)))
}

#[derive(Default)]
struct RawEvent {
    line: usize,
    uid: Option<String>,
    dtstart: Option<(String, bool)>,
    dtend: Option<String>,
    summary: Option<String>,
    location: Option<String>,
    description: Option<String>,
}

impl RawEvent {
    fn into_event(self) -> Result<CalendarEvent, IcsError> {
        let Some((start_value, date_only_param)) = self.dtstart else {
            return Err(IcsError::MissingStart { line: self.line });
        };
        let (date, start) = parse_instant(&start_value, date_only_param)
            .map_err(IcsError::InvalidStart)?;
        let all_day = start.is_none();
        let mut end = None;
        if !all_day
            && let Some(end_value) = self.dtend
        {
            let (end_date, end_time) =
                parse_instant(&end_value, false).map_err(IcsError::InvalidEnd)?;
            if end_date == date {
                end = end_time;
            }
        }
        let title = self
            .summary
            .map(|value| unescape_text(value.trim()))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "(Untitled)".to_string());
        let id = self
            .uid
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(next_event_id);
        let mut event = CalendarEvent {
            id,
            title,
            date,
            start,
            end,
            all_day,
            location: self
                .location
                .map(|value| unescape_text(value.trim()))
                .unwrap_or_default(),
            notes: self
                .description
                .map(|value| unescape_text(&value))
                .unwrap_or_default(),
        }
        .normalized();
        if let (Some(begin), Some(finish)) = (event.start, event.end)
            && finish < begin
        {
            event.end = None;
        }
        event
            .validate()
            .map_err(|_| IcsError::InvalidStart(start_value))?;
        Ok(event)
    }
}

/// Imports `VEVENT` blocks from an iCalendar stream. Unknown properties,
/// `VTIMEZONE` blocks and `VALARM` sub-components are ignored.
pub fn import_ics(text: &str) -> Result<Vec<CalendarEvent>, IcsError> {
    let lines = unfold_lines(text);
    let mut saw_calendar = false;
    let mut events = Vec::new();
    let mut current: Option<RawEvent> = None;
    let mut in_alarm = false;

    for (index, line) in lines.iter().enumerate() {
        let Some(parsed) = parse_content_line(line) else {
            continue;
        };
        match parsed.name.as_str() {
            "BEGIN" if parsed.value.trim().eq_ignore_ascii_case("VCALENDAR") => {
                saw_calendar = true;
            }
            "BEGIN" if parsed.value.trim().eq_ignore_ascii_case("VEVENT") => {
                if current.is_some() {
                    return Err(IcsError::UnterminatedEvent);
                }
                saw_calendar = true;
                current = Some(RawEvent {
                    line: index + 1,
                    ..RawEvent::default()
                });
            }
            "BEGIN" if parsed.value.trim().eq_ignore_ascii_case("VALARM") => {
                if current.is_some() {
                    in_alarm = true;
                }
            }
            "END" if parsed.value.trim().eq_ignore_ascii_case("VALARM") => {
                in_alarm = false;
            }
            "END" if parsed.value.trim().eq_ignore_ascii_case("VEVENT") => {
                let Some(raw) = current.take() else {
                    continue;
                };
                in_alarm = false;
                events.push(raw.into_event()?);
            }
            _ => {
                let Some(raw) = current.as_mut() else {
                    continue;
                };
                if in_alarm {
                    continue;
                }
                match parsed.name.as_str() {
                    "UID" => raw.uid = Some(parsed.value),
                    "DTSTART" => {
                        let date_only = parsed
                            .param("VALUE")
                            .is_some_and(|value| value.eq_ignore_ascii_case("DATE"));
                        raw.dtstart = Some((parsed.value, date_only));
                    }
                    "DTEND" => raw.dtend = Some(parsed.value),
                    "SUMMARY" => raw.summary = Some(parsed.value),
                    "LOCATION" => raw.location = Some(parsed.value),
                    "DESCRIPTION" => raw.description = Some(parsed.value),
                    _ => {}
                }
            }
        }
    }

    if current.is_some() {
        return Err(IcsError::UnterminatedEvent);
    }
    if !saw_calendar {
        return Err(IcsError::NoCalendar);
    }
    Ok(events)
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

    fn sample_events() -> Vec<CalendarEvent> {
        vec![
            CalendarEvent::new("Standup, sync; planning", date(2026, 12, 18))
                .with_id("evt-1")
                .starting_at(time(9, 0))
                .ending_at(time(9, 30))
                .at_location("Room 4; HQ")
                .with_notes("Line one\nLine two, with comma\\slash"),
            CalendarEvent::all_day("Company holiday", date(2026, 12, 25))
                .with_id("evt-2")
                .with_notes("Office closed"),
            CalendarEvent::new("Long title that should fold across multiple iCalendar lines because it exceeds seventy-five octets",
                date(2027, 1, 4))
                .with_id("evt-3")
                .starting_at(time(14, 15)),
        ]
    }

    #[test]
    fn export_produces_crlf_calendar_and_vevent_blocks() {
        let events = sample_events();
        let text = export_ics(&events);
        assert!(text.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(text.ends_with("END:VCALENDAR\r\n"));
        assert!(text.contains("VERSION:2.0\r\n"));
        assert!(text.contains("PRODID:-//DELIMA//Calendar//EN\r\n"));
        assert!(text.contains("BEGIN:VEVENT\r\n"));
        assert!(text.contains("UID:evt-1\r\n"));
        assert!(text.contains("DTSTART:20261218T090000\r\n"));
        assert!(text.contains("DTEND:20261218T093000\r\n"));
        assert!(text.contains("DTSTART;VALUE=DATE:20261225\r\n"));
        assert!(text.contains("DTEND;VALUE=DATE:20261226\r\n"));
        assert!(text.contains("LOCATION:Room 4\\; HQ\r\n"));
        assert!(text.contains("DESCRIPTION:Line one\\nLine two\\, with comma\\\\slash\r\n"));
        // Every physical line is at most 75 octets.
        for line in text.split("\r\n").filter(|line| !line.is_empty()) {
            assert!(line.len() <= 75, "line too long ({}): {line}", line.len());
        }
        // Folded continuation lines begin with a single space.
        assert!(text.contains("\r\n "));
        // No bare LF without CR.
        assert!(!text.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn import_export_roundtrip_preserves_events() {
        let events = sample_events();
        let text = export_ics(&events);
        let imported = import_ics(&text).expect("import exported calendar");
        assert_eq!(imported.len(), events.len());
        for (expected, actual) in events.iter().zip(imported.iter()) {
            let mut expected = expected.clone().normalized();
            expected.id = expected.id.trim().to_string();
            assert_eq!(
                actual.id, expected.id,
                "id differs for {}",
                expected.title
            );
            assert_eq!(actual.title, expected.title);
            assert_eq!(actual.date, expected.date);
            assert_eq!(actual.all_day, expected.all_day);
            assert_eq!(actual.start, expected.start);
            assert_eq!(actual.end, expected.end);
            assert_eq!(actual.location, expected.location);
            assert_eq!(actual.notes, expected.notes);
        }
    }

    #[test]
    fn import_handles_lf_only_tzid_alarms_and_unknown_properties() {
        let text = concat!(
            "BEGIN:VCALENDAR\n",
            "VERSION:2.0\n",
            "BEGIN:VTIMEZONE\n",
            "TZID:Europe/Berlin\n",
            "END:VTIMEZONE\n",
            "BEGIN:VEVENT\n",
            "UID:abc@example\n",
            "DTSTAMP:20261201T000000Z\n",
            "DTSTART;TZID=Europe/Berlin:20261218T090000\n",
            "DTEND;TZID=Europe/Berlin:20261218T103000\n",
            "SUMMARY\\: escaped? no: Plain summary\n",
            "SUMMARY:Plain\\, summary\n",
            "LOCATION:Berlin\n",
            "DESCRIPTION:First line\\nSecond line\n",
            "BEGIN:VALARM\n",
            "ACTION:DISPLAY\n",
            "TRIGGER:-PT15M\n",
            "SUMMARY:Alarm summary must not win\n",
            "END:VALARM\n",
            "END:VEVENT\n",
            "END:VCALENDAR\n",
        );
        let events = import_ics(text).expect("parse");
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.id, "abc@example");
        assert_eq!(event.title, "Plain, summary");
        assert_eq!(event.date, date(2026, 12, 18));
        assert_eq!(event.start, Some(time(9, 0)));
        assert_eq!(event.end, Some(time(10, 30)));
        assert!(!event.all_day);
        assert_eq!(event.location, "Berlin");
        assert_eq!(event.notes, "First line\nSecond line");
    }

    #[test]
    fn import_falls_back_for_missing_uid_and_summary() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20261218\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = import_ics(text).expect("parse");
        assert_eq!(events.len(), 1);
        assert!(!events[0].id.is_empty());
        assert_eq!(events[0].title, "(Untitled)");
        assert!(events[0].all_day);
        assert_eq!(events[0].start, None);
    }

    #[test]
    fn import_rejects_malformed_documents() {
        assert_eq!(import_ics("not a calendar"), Err(IcsError::NoCalendar));
        assert_eq!(
            import_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20261218T090000\r\n"),
            Err(IcsError::UnterminatedEvent)
        );
        let missing_start = import_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:No start\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
        assert_eq!(
            missing_start,
            Err(IcsError::MissingStart { line: 2 })
        );
        let bad_start = import_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20261340T090000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
        assert!(matches!(bad_start, Err(IcsError::InvalidStart(_))));
        let bad_time = import_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20261218T996000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
        assert!(matches!(bad_time, Err(IcsError::InvalidStart(_))));
    }

    #[test]
    fn import_ignores_cross_day_end_but_keeps_valid_same_day_end() {
        let cross_day = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20261218T230000\r\nDTEND:20261219T010000\r\nSUMMARY:Late\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = import_ics(cross_day).expect("parse");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start, Some(time(23, 0)));
        assert_eq!(events[0].end, None);
    }

    #[test]
    fn import_structural_unfolding_handles_folded_description() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20261218\r\nSUMMARY:Folded\r\n title\r\nDESCRIPTION:alpha\r\n beta\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let events = import_ics(text).expect("parse");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Foldedtitle");
        assert_eq!(events[0].notes, "alphabeta");
    }
}
