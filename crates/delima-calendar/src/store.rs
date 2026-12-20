//! Local event persistence at `$XDG_DATA_HOME/delima/calendar/events.conf`.
//!
//! The file format is a deterministic block text format:
//!
//! ```text
//! # delima-calendar events v1
//!
//! [event]
//! id=evt-...
//! title=Standup
//! date=2026-12-18
//! all_day=0
//! start=09:00
//! end=09:30
//! location=Room 4
//! notes=Agenda
//! ```
//!
//! Writes go to a temporary file in the same directory, are flushed with
//! `sync_all`, and are atomically renamed over the destination.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::date::{CivilDate, TimeOfDay};
use crate::event::{CalendarEvent, sort_events};

/// First line of every persisted events file.
pub const STORE_HEADER: &str = "# delima-calendar events v1";
/// Block marker that starts one event record.
pub const EVENT_MARKER: &str = "[event]";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Errors from loading or saving the event store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// Filesystem failure, with the contextual path.
    Io(String),
    /// Malformed `events.conf` content at a one-based line.
    Parse { line: usize, message: String },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => f.write_str(message),
            Self::Parse { line, message } => write!(f, "line {line}: {message}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Resolves the default events file:
/// `$XDG_DATA_HOME/delima/calendar/events.conf`, falling back to
/// `$HOME/.local/share/delima/calendar/events.conf`.
#[must_use]
pub fn default_store_path() -> PathBuf {
    default_store_path_from(
        std::env::var_os("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
    )
}

/// Pure resolution helper used by [`default_store_path`] and tests.
#[must_use]
pub fn default_store_path_from(xdg_data_home: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    let data_home = xdg_data_home
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| {
            home.filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local")
                .join("share")
        });
    data_home
        .join("delima")
        .join("calendar")
        .join("events.conf")
}

fn escape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Serializes events deterministically (sorted by date and time).
#[must_use]
pub fn serialize_events(events: &[CalendarEvent]) -> String {
    let mut sorted = events.to_vec();
    sort_events(&mut sorted);
    let mut out = String::from(STORE_HEADER);
    out.push('\n');
    for event in &sorted {
        let event = event.clone().normalized();
        out.push('\n');
        out.push_str(EVENT_MARKER);
        out.push('\n');
        out.push_str(&format!("id={}\n", escape_value(&event.id)));
        out.push_str(&format!("title={}\n", escape_value(&event.title)));
        out.push_str(&format!("date={}\n", event.date));
        out.push_str(&format!("all_day={}\n", u8::from(event.all_day)));
        out.push_str(&format!(
            "start={}\n",
            event.start.map_or_else(String::new, TimeOfDay::format_24h)
        ));
        out.push_str(&format!(
            "end={}\n",
            event.end.map_or_else(String::new, TimeOfDay::format_24h)
        ));
        out.push_str(&format!("location={}\n", escape_value(&event.location)));
        out.push_str(&format!("notes={}\n", escape_value(&event.notes)));
    }
    out
}

/// Parses the block text format back into events.
pub fn parse_events(text: &str) -> Result<Vec<CalendarEvent>, StoreError> {
    let mut events = Vec::new();
    let mut current: Option<PartialEvent> = None;

    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == EVENT_MARKER {
            if let Some(partial) = current.take() {
                events.push(partial.finish()?);
            }
            current = Some(PartialEvent {
                line: line_number,
                ..PartialEvent::default()
            });
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(StoreError::Parse {
                line: line_number,
                message: format!("expected key=value, found '{line}'"),
            });
        };
        let Some(partial) = current.as_mut() else {
            return Err(StoreError::Parse {
                line: line_number,
                message: "property outside [event] block".to_string(),
            });
        };
        let key = key.trim();
        match key {
            "id" => partial.id = Some(unescape_value(value)),
            "title" => partial.title = Some(unescape_value(value)),
            "date" => partial.date = Some((line_number, value.trim().to_string())),
            "all_day" => {
                partial.all_day = Some((line_number, value.trim().to_string()));
            }
            "start" => partial.start = Some((line_number, value.trim().to_string())),
            "end" => partial.end = Some((line_number, value.trim().to_string())),
            "location" => partial.location = Some(unescape_value(value)),
            "notes" => partial.notes = Some(unescape_value(value)),
            _ => {}
        }
    }
    if let Some(partial) = current {
        events.push(partial.finish()?);
    }
    sort_events(&mut events);
    Ok(events)
}

#[derive(Default)]
struct PartialEvent {
    line: usize,
    id: Option<String>,
    title: Option<String>,
    date: Option<(usize, String)>,
    all_day: Option<(usize, String)>,
    start: Option<(usize, String)>,
    end: Option<(usize, String)>,
    location: Option<String>,
    notes: Option<String>,
}

impl PartialEvent {
    fn finish(self) -> Result<CalendarEvent, StoreError> {
        let parse_err = |line: usize, message: String| StoreError::Parse { line, message };
        let block_line = self.line;
        let id = self
            .id
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| parse_err(block_line, "event is missing id".to_string()))?;
        let title = self
            .title
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| parse_err(block_line, "event is missing title".to_string()))?;
        let (date_line, date_text) = self
            .date
            .ok_or_else(|| parse_err(block_line, "event is missing date".to_string()))?;
        let date = CivilDate::parse(&date_text)
            .ok_or_else(|| parse_err(date_line, format!("invalid date '{date_text}'")))?;

        let all_day = match self.all_day {
            None => false,
            Some((line, value)) => match value.as_str() {
                "0" | "false" | "no" => false,
                "1" | "true" | "yes" => true,
                other => {
                    return Err(parse_err(line, format!("invalid all_day value '{other}'")));
                }
            },
        };
        let parse_time = |field: Option<(usize, String)>, name: &str| {
            match field {
                None => Ok(None),
                Some((_, value)) if value.is_empty() => Ok(None),
                Some((line, value)) => TimeOfDay::parse(&value)
                    .map(Some)
                    .ok_or_else(|| parse_err(line, format!("invalid {name} time '{value}'"))),
            }
        };
        let start = parse_time(self.start, "start")?;
        let end = parse_time(self.end, "end")?;

        let event = CalendarEvent {
            id,
            title,
            date,
            start,
            end,
            all_day,
            location: self.location.unwrap_or_default(),
            notes: self.notes.unwrap_or_default(),
        }
        .normalized();
        event
            .validate()
            .map_err(|error| parse_err(date_line, error.to_string()))?;
        Ok(event)
    }
}

/// File-backed event storage with atomic replacement.
#[derive(Clone, Debug)]
pub struct EventStore {
    path: PathBuf,
}

impl EventStore {
    /// Points a store at `path` without touching the filesystem.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Opens the default XDG store.
    #[must_use]
    pub fn default_store() -> Self {
        Self::new(default_store_path())
    }

    /// The file path backing this store.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads events; a missing file is an empty calendar.
    pub fn load(&self) -> Result<Vec<CalendarEvent>, StoreError> {
        match fs::read_to_string(&self.path) {
            Ok(text) => parse_events(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(StoreError::Io(format!(
                "could not read {}: {error}",
                self.path.display()
            ))),
        }
    }

    /// Atomically writes `events` to the store path.
    pub fn save(&self, events: &[CalendarEvent]) -> Result<(), StoreError> {
        let text = serialize_events(events);
        let parent = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            StoreError::Io(format!(
                "could not create {}: {error}",
                parent.display()
            ))
        })?;

        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("events.conf");
        let temp_name = format!(
            ".{file_name}.tmp-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let temp_path = parent.join(temp_name);

        let write_result = (|| -> io::Result<()> {
            let mut file = fs::File::create(&temp_path)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(StoreError::Io(format!(
                "could not write {}: {error}",
                temp_path.display()
            )));
        }

        if let Err(error) = fs::rename(&temp_path, &self.path) {
            let _ = fs::remove_file(&temp_path);
            return Err(StoreError::Io(format!(
                "could not replace {}: {error}",
                self.path.display()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::merge_events;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn date(year: i32, month: i32, day: i32) -> CivilDate {
        CivilDate::new(year, month, day).expect("valid date")
    }

    fn time(hour: u32, minute: u32) -> TimeOfDay {
        TimeOfDay::new(hour, minute).expect("valid time")
    }

    fn temp_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "delima-calendar-store-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_events() -> Vec<CalendarEvent> {
        vec![
            CalendarEvent::new("Standup", date(2026, 12, 18))
                .with_id("evt-a")
                .starting_at(time(9, 0))
                .ending_at(time(9, 30))
                .at_location("Room 4")
                .with_notes("Line one\nLine two\\backslash"),
            CalendarEvent::all_day("Holiday", date(2026, 12, 25)).with_id("evt-b"),
            CalendarEvent::new("Year end", date(2027, 1, 2))
                .with_id("evt-c")
                .starting_at(time(14, 15)),
        ]
    }

    #[test]
    fn default_path_prefers_xdg_data_home_and_falls_back_to_home() {
        assert_eq!(
            default_store_path_from(Some(PathBuf::from("/data")), Some(PathBuf::from("/home/u"))),
            PathBuf::from("/data/delima/calendar/events.conf")
        );
        assert_eq!(
            default_store_path_from(None, Some(PathBuf::from("/home/u"))),
            PathBuf::from("/home/u/.local/share/delima/calendar/events.conf")
        );
        assert_eq!(
            default_store_path_from(Some(PathBuf::new()), Some(PathBuf::from("/home/u"))),
            PathBuf::from("/home/u/.local/share/delima/calendar/events.conf")
        );
        assert_eq!(
            default_store_path_from(None, None),
            PathBuf::from("./.local/share/delima/calendar/events.conf")
        );
    }

    #[test]
    fn serialize_parse_roundtrip_is_deterministic() {
        let mut events = sample_events();
        let text = serialize_events(&events);
        assert!(text.starts_with(STORE_HEADER));
        assert!(text.contains("[event]\nid=evt-a\n"));
        assert!(text.contains("notes=Line one\\nLine two\\\\backslash\n"));
        let parsed = parse_events(&text).expect("parse");
        assert_eq!(parsed.len(), 3);
        // Sorted chronologically by date/time.
        assert_eq!(
            parsed.iter().map(|event| event.id.as_str()).collect::<Vec<_>>(),
            vec!["evt-a", "evt-b", "evt-c"]
        );
        assert_eq!(parsed[0], events[0]);
        assert_eq!(parsed[1], events[1]);
        assert_eq!(parsed[2], events[2]);
        // Feeding any order produces identical bytes.
        events.reverse();
        assert_eq!(serialize_events(&events), text);
        assert_eq!(parse_events(&text).unwrap(), parsed);
    }

    #[test]
    fn save_load_roundtrip_is_atomic_and_leaves_no_temp_files() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("nested").join("events.conf");
        let store = EventStore::new(&path);
        assert_eq!(store.load().expect("missing is empty"), Vec::new());

        let events = sample_events();
        store.save(&events).expect("save");
        assert!(path.is_file());
        let loaded = store.load().expect("load");
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].title, "Standup");
        assert_eq!(loaded[0].notes, "Line one\nLine two\\backslash");

        // Overwrite and verify no temporary files remain in the directory.
        let mut updated = loaded.clone();
        updated[0].title = "Updated".to_string();
        store.save(&updated).expect("overwrite");
        let loaded = store.load().expect("reload");
        assert_eq!(loaded[0].title, "Updated");
        let leftovers: Vec<String> = fs::read_dir(path.parent().unwrap())
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_reports_line_context_for_corrupt_files() {
        let missing_field = format!("{STORE_HEADER}\n\n[event]\ntitle=No id\n");
        let error = parse_events(&missing_field).expect_err("missing id must fail");
        assert!(matches!(error, StoreError::Parse { line: 3, .. }));

        let bad_date = format!("{STORE_HEADER}\n[event]\nid=x\ntitle=Bad\ndate=2026-13-40\n");
        let error = parse_events(&bad_date).expect_err("bad date must fail");
        match error {
            StoreError::Parse { line, message } => {
                assert_eq!(line, 5);
                assert!(message.contains("invalid date"), "{message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let bad_time = format!(
            "{STORE_HEADER}\n[event]\nid=x\ntitle=Bad\ndate=2026-12-18\nall_day=0\nstart=99:99\n"
        );
        let error = parse_events(&bad_time).expect_err("bad time must fail");
        match error {
            StoreError::Parse { line, message } => {
                assert_eq!(line, 7);
                assert!(message.contains("invalid start time"), "{message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let stray = "id=x\n".to_string();
        assert!(matches!(
            parse_events(&stray),
            Err(StoreError::Parse { line: 1, .. })
        ));
        let malformed = format!("{STORE_HEADER}\nnot-a-property\n");
        assert!(matches!(
            parse_events(&malformed),
            Err(StoreError::Parse { line: 2, .. })
        ));
        let inconsistent = format!(
            "{STORE_HEADER}\n[event]\nid=x\ntitle=No time\ndate=2026-12-18\nall_day=0\n"
        );
        assert!(matches!(
            parse_events(&inconsistent),
            Err(StoreError::Parse { .. })
        ));
    }

    #[test]
    fn merge_and_persist_imported_events() {
        let dir = temp_dir("merge");
        let path = dir.join("events.conf");
        let store = EventStore::new(&path);
        let existing = vec![
            CalendarEvent::new("One", date(2026, 12, 18))
                .with_id("same")
                .starting_at(time(9, 0)),
            CalendarEvent::new("Two", date(2026, 12, 19))
                .with_id("keep")
                .starting_at(time(10, 0)),
        ];
        store.save(&existing).expect("seed");
        let loaded = store.load().expect("load seed");
        let incoming = vec![CalendarEvent::new("One updated", date(2026, 12, 18))
            .with_id("same")
            .starting_at(time(11, 0))];
        let merged = merge_events(loaded, incoming);
        store.save(&merged).expect("save merged");
        let reloaded = store.load().expect("reload merged");
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded[0].title, "One updated");
        assert_eq!(reloaded[1].id, "keep");
        let _ = fs::remove_dir_all(&dir);
    }
}
