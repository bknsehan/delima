//! Clipboard model and private saved snippets, independent of GTK.
//!
//! The compositor reports every new `wl_data_device` selection over IPC; this
//! store turns that stream into a bounded, deduplicated session history and a
//! separate set of explicitly saved snippets. Keeping it pure makes dedup,
//! eviction, saved-state and pin behaviour unit testable without a display.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Resolves the saved-entry state file from explicit environment values.
///
/// Precedence: `DELIMA_CLIPBOARD_PINS`, then `XDG_STATE_HOME`, then
/// `$HOME/.local/state`. Split out so tests can cover the path rules without
/// mutating the process environment.
fn pins_path_from(
    override_path: Option<std::ffi::OsString>,
    state_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(path) = override_path {
        return PathBuf::from(path);
    }
    let base = state_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })
        .unwrap_or_else(|| PathBuf::from("./.local/state"));
    base.join("delima").join("clipboard-pins.conf")
}

/// Private per-user state file for explicitly saved clipboard entries.
///
/// Only saved rows are stored here; ordinary session history stays in memory.
/// The file lives under `$XDG_STATE_HOME/delima/` so it survives shell restarts
/// and new logins without mixing into user-visible configuration.
#[must_use]
pub fn pins_file_path() -> PathBuf {
    pins_path_from(
        std::env::var_os("DELIMA_CLIPBOARD_PINS"),
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("HOME"),
    )
}

/// Cap on remembered *unsaved session* entries.
///
/// Saved entries are exempt: saving is the user saying "keep this", so a saved
/// snippet can never be evicted to make room for a newer copy.
pub const HISTORY_LIMIT: usize = 25;

/// Maximum characters shown in a row preview.
pub const PREVIEW_CHARS: usize = 96;

/// One clipboard history or saved entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipboardEntry {
    /// Stable identity, assigned once and never reused.
    pub id: u64,
    /// Full text, exactly as copied.
    pub text: String,
    /// Whether the text is saved. Saved rows are restored from disk at login;
    /// session rows only carry this while the same text is also in `saved`.
    pub pinned: bool,
    /// Seconds since the Unix epoch when the entry was last copied or saved.
    pub copied_at: u64,
}

/// Bounded session history plus durable, explicitly saved snippets.
#[derive(Clone, Debug, Default)]
pub struct ClipboardStore {
    /// Current-session copies, newest first. Never restored from disk.
    entries: Vec<ClipboardEntry>,
    /// Explicitly saved snippets, newest save first. Restored from disk.
    saved: Vec<ClipboardEntry>,
    next_id: u64,
    /// When set, every saved-set mutation rewrites the private state file.
    pins_path: Option<PathBuf>,
}

/// What [`ClipboardStore::record`] did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Recorded {
    /// A new row was inserted at the top.
    Inserted,
    /// An existing row was moved to the top and its timestamp refreshed.
    Promoted,
    /// The text was blank and nothing was stored.
    Rejected,
}

/// Current Unix time in seconds, saturating at zero for a pre-1970 clock.
#[must_use]
pub fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

impl ClipboardStore {
    /// Empty history and saved list.
    #[must_use]
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads persisted saved entries from `path` and keeps future mutations in
    /// sync with that file. Session history starts empty: a restored snippet
    /// only enters History when the user copies it again.
    #[must_use]
    pub fn open(path: PathBuf) -> Self {
        let mut store = Self {
            pins_path: Some(path.clone()),
            ..Self::default()
        };
        let Ok(text) = fs::read_to_string(&path) else {
            return store;
        };
        for (id, copied_at, text) in parse_pinned(&text) {
            if id == 0
                || store
                    .saved
                    .iter()
                    .any(|entry| entry.id == id || entry.text == text)
            {
                continue;
            }
            store.next_id = store.next_id.max(id);
            store.saved.push(ClipboardEntry {
                id,
                text,
                pinned: true,
                copied_at,
            });
        }
        store
    }

    /// Writes the saved subset atomically when this store is backed by a file.
    fn persist_pins(&self) {
        let Some(path) = self.pins_path.as_ref() else {
            return;
        };
        if let Err(error) = save_pinned(path, &self.saved) {
            eprintln!("delima-shell: clipboard pins: {error}");
        }
    }

    /// Current-session entries, newest first.
    #[must_use]
    pub fn entries(&self) -> &[ClipboardEntry] {
        &self.entries
    }

    /// Explicitly saved snippets, in saved order (newest first).
    #[must_use]
    pub fn saved(&self) -> &[ClipboardEntry] {
        &self.saved
    }

    /// Number of unsaved session entries (what the cap counts).
    #[must_use]
    pub fn unpinned_len(&self) -> usize {
        self.entries.iter().filter(|entry| !entry.pinned).count()
    }

    /// Whether the session history holds nothing.
    #[must_use]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records a copy that happened at `copied_at` (Unix seconds).
    ///
    /// Blank and whitespace-only text is rejected. Trailing line breaks are
    /// trimmed. A copy equal to an existing row *promotes* it instead of
    /// duplicating; when the text is saved, the session row reuses the saved
    /// entry's id so both views stay linked.
    pub fn record(&mut self, text: &str, copied_at: u64) -> Recorded {
        let text = text.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            return Recorded::Rejected;
        }
        let saved_id = self
            .saved
            .iter()
            .find(|entry| entry.text == text)
            .map(|entry| entry.id);
        if let Some(index) = self.entries.iter().position(|entry| entry.text == text) {
            let mut entry = self.entries.remove(index);
            entry.copied_at = copied_at;
            entry.pinned = saved_id.is_some();
            if let Some(id) = saved_id {
                entry.id = id;
            }
            self.entries.insert(0, entry);
            return Recorded::Promoted;
        }
        let id = saved_id.unwrap_or_else(|| {
            self.next_id += 1;
            self.next_id
        });
        self.entries.insert(
            0,
            ClipboardEntry {
                id,
                text: text.to_string(),
                pinned: saved_id.is_some(),
                copied_at,
            },
        );
        self.trim_unpinned();
        Recorded::Inserted
    }

    /// Records a copy stamped with the current clock.
    pub fn record_now(&mut self, text: &str) -> Recorded {
        self.record(text, now_seconds())
    }

    /// Drops the oldest unsaved entries past [`HISTORY_LIMIT`].
    pub fn trim_unpinned(&mut self) {
        let limit = if cfg!(test) {
            HISTORY_LIMIT
        } else {
            delima_ipc::prefs::get("clipboard_limit", "25")
                .parse::<usize>()
                .unwrap_or(HISTORY_LIMIT)
                .clamp(1, 200)
        };
        let mut unpinned = self.entries.iter().filter(|entry| !entry.pinned).count();
        let mut index = self.entries.len();
        while unpinned > limit && index > 0 {
            index -= 1;
            if !self.entries[index].pinned {
                self.entries.remove(index);
                unpinned -= 1;
            }
        }
    }

    /// Looks one entry up by id in history, then saved.
    #[cfg(test)]
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&ClipboardEntry> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .or_else(|| self.saved.iter().find(|entry| entry.id == id))
    }

    /// Saves one session entry. A saved snippet is exempt from the history cap
    /// and remains after Clear or logout.
    pub fn pin(&mut self, id: u64) {
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .cloned()
        else {
            return;
        };
        let mut changed = false;
        if let Some(current) = self.entries.iter_mut().find(|entry| entry.id == id)
            && !current.pinned
        {
            current.pinned = true;
            changed = true;
        }
        if !self.saved.iter().any(|saved| saved.id == id || saved.text == entry.text) {
            self.saved.insert(
                0,
                ClipboardEntry {
                    id,
                    text: entry.text,
                    pinned: true,
                    copied_at: now_seconds(),
                },
            );
            changed = true;
        }
        if changed {
            self.persist_pins();
        }
    }

    /// Removes one entry from Saved while leaving any session copy in History.
    /// The history row stops showing as saved and is eligible for the cap.
    pub fn unpin(&mut self, id: u64) {
        let removed = self.saved.iter().any(|entry| entry.id == id);
        self.saved.retain(|entry| entry.id != id);
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.pinned = false;
        }
        self.trim_unpinned();
        if removed {
            self.persist_pins();
        }
    }

    /// Toggles one entry's saved state.
    pub fn toggle_pin(&mut self, id: u64) {
        let saved = self.saved.iter().any(|entry| entry.id == id);
        if saved {
            self.unpin(id);
        } else {
            self.pin(id);
        }
    }

    /// Removes one entry from session History. A saved copy is not touched.
    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    /// Removes one saved snippet. A matching session row stays in History as
    /// an unsaved copy.
    pub fn remove_saved(&mut self, id: u64) -> bool {
        let before = self.saved.len();
        self.saved.retain(|entry| entry.id != id);
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.pinned = false;
        }
        let removed = self.saved.len() != before;
        if removed {
            self.persist_pins();
        }
        removed
    }

    /// Removes every unsaved session entry, keeping saved rows. Returns how
    /// many went. Saved snippets are not touched.
    pub fn clear_unpinned(&mut self) -> usize {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.pinned);
        before - self.entries.len()
    }
}

/// One-line preview of a clipboard payload.
///
/// Every line break becomes `⏎` and whitespace runs collapse, so a row is
/// exactly one readable line no matter what was copied. A cut preview ends
/// with `…`.
#[must_use]
pub fn preview(text: &str) -> String {
    let mut out = String::with_capacity(PREVIEW_CHARS + 1);
    let mut count = 0;
    let mut pending_space = false;
    let mut after_cr = false;
    for ch in text.trim().chars() {
        if count >= PREVIEW_CHARS {
            out.push('…');
            break;
        }
        if ch == '\n' && after_cr {
            after_cr = false;
            continue;
        }
        after_cr = ch == '\r';
        match ch {
            '\n' | '\r' => {
                out.push('⏎');
                count += 1;
                pending_space = false;
            }
            ' ' | '\t' => pending_space = true,
            _ => {
                if pending_space && !out.is_empty() {
                    out.push(' ');
                    count += 1;
                }
                pending_space = false;
                out.push(ch);
                count += 1;
            }
        }
    }
    out
}

/// Serializes saved entries, newest first.
fn serialize_pinned(entries: &[ClipboardEntry]) -> String {
    let mut out = String::new();
    for entry in entries {
        out.push_str(&format!(
            "pinned {} {} {}\n",
            entry.id,
            entry.copied_at,
            delima_ipc::encode_field(&entry.text)
        ));
    }
    out
}

/// Parses saved entries, skipping malformed or duplicate rows.
fn parse_pinned(text: &str) -> Vec<(u64, u64, String)> {
    let mut rows = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.splitn(4, ' ');
        if fields.next() != Some("pinned") {
            continue;
        }
        let Some(id) = fields.next().and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        let copied_at = fields
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let Some(encoded) = fields.next() else {
            continue;
        };
        let decoded = delima_ipc::decode_field(encoded);
        if decoded.trim().is_empty()
            || rows
                .iter()
                .any(|(old_id, _, old_text)| *old_id == id || *old_text == decoded)
        {
            continue;
        }
        rows.push((id, copied_at, decoded));
    }
    rows
}

/// Writes saved entries atomically with private permissions (0600 file in a
/// 0700 per-user state directory).
fn save_pinned(path: &Path, entries: &[ClipboardEntry]) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    static TEMP_SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clipboard-pins.conf".into());
    let serial = TEMP_SERIAL.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(serialize_pinned(entries).as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temp, path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(format!("write {}: {error}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(store: &mut ClipboardStore, count: usize) {
        for index in 0..count {
            store.record(&format!("entry {index}"), index as u64);
        }
    }

    #[test]
    fn records_newest_first() {
        let mut store = ClipboardStore::new();
        assert_eq!(store.record("first", 10), Recorded::Inserted);
        assert_eq!(store.record("second", 20), Recorded::Inserted);
        let texts: Vec<&str> = store.entries().iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["second", "first"]);
        assert_eq!(store.entries().len(), 2);
    }

    #[test]
    fn rejects_blank_and_whitespace_only_copies() {
        let mut store = ClipboardStore::new();
        assert_eq!(store.record("", 1), Recorded::Rejected);
        assert_eq!(store.record("   ", 1), Recorded::Rejected);
        assert_eq!(store.record("\n\n", 1), Recorded::Rejected);
        assert!(store.entries().is_empty());
    }

    #[test]
    fn trims_only_trailing_newlines() {
        let mut store = ClipboardStore::new();
        store.record("line one\nline two\n", 1);
        assert_eq!(store.entries()[0].text, "line one\nline two");
    }

    #[test]
    fn repeated_copy_promotes_without_duplicating() {
        let mut store = ClipboardStore::new();
        store.record("alpha", 1);
        store.record("beta", 2);
        assert_eq!(store.record("alpha", 3), Recorded::Promoted);
        assert_eq!(
            store.entries().len(),
            2,
            "a repeat must not add a second row"
        );
        assert_eq!(store.entries()[0].text, "alpha");
        assert_eq!(store.entries()[0].copied_at, 3);
    }

    #[test]
    fn promoting_pinned_text_keeps_pin_and_identity() {
        let mut store = ClipboardStore::new();
        store.record("keep me", 1);
        let id = store.entries()[0].id;
        store.pin(id);
        assert_eq!(store.record("keep me", 5), Recorded::Promoted);
        assert_eq!(store.entries().len(), 1);
        assert_eq!(store.entries()[0].id, id);
        assert!(store.entries()[0].pinned);
    }

    #[test]
    fn caps_unpinned_history() {
        let mut store = ClipboardStore::new();
        fill(&mut store, HISTORY_LIMIT + 10);
        assert_eq!(store.entries().len(), HISTORY_LIMIT);
        assert_eq!(
            store.entries()[0].text,
            format!("entry {}", HISTORY_LIMIT + 9)
        );
        assert!(
            store.entries().iter().all(|entry| entry.text != "entry 0"),
            "the oldest rows are the ones evicted"
        );
    }

    #[test]
    fn pinned_entries_survive_the_cap() {
        let mut store = ClipboardStore::new();
        store.record("pinned value", 0);
        let id = store.entries()[0].id;
        store.pin(id);
        fill(&mut store, HISTORY_LIMIT + 5);
        assert!(store.get(id).is_some(), "a pin is never evicted");
        assert_eq!(store.entries().len(), HISTORY_LIMIT + 1);
    }

    #[test]
    fn pin_toggle_and_remove() {
        let mut store = ClipboardStore::new();
        store.record("one", 1);
        let id = store.entries()[0].id;
        store.toggle_pin(id);
        assert!(store.get(id).unwrap().pinned);
        store.toggle_pin(id);
        assert!(!store.get(id).unwrap().pinned);
        assert!(store.remove(id));
        assert!(!store.remove(id), "removing twice reports no change");
        assert!(store.entries().is_empty());
    }

    #[test]
    fn unpinning_trims_back_to_the_cap() {
        let mut store = ClipboardStore::new();
        store.record("pinned", 0);
        let id = store.entries()[0].id;
        store.pin(id);
        fill(&mut store, HISTORY_LIMIT);
        store.unpin(id);
        assert_eq!(store.entries().len(), HISTORY_LIMIT);
        assert!(store.get(id).is_none(), "the oldest row is evicted");
    }

    #[test]
    fn clear_unpinned_keeps_pinned_rows() {
        let mut store = ClipboardStore::new();
        store.record("keep", 0);
        let id = store.entries()[0].id;
        store.pin(id);
        fill(&mut store, 5);
        assert_eq!(store.clear_unpinned(), 5);
        assert_eq!(store.entries().len(), 1);
        assert_eq!(store.entries()[0].text, "keep");
        assert_eq!(store.clear_unpinned(), 0, "a second clear is a no-op");
    }

    #[test]
    fn ids_are_unique_and_survive_promotion() {
        let mut store = ClipboardStore::new();
        store.record("a", 1);
        let first = store.entries()[0].id;
        store.record("b", 2);
        store.record("a", 3);
        assert_eq!(store.entries()[0].id, first);
        assert_ne!(store.entries()[0].id, store.entries()[1].id);
    }

    #[test]
    fn preview_is_one_readable_line() {
        assert_eq!(preview("single line"), "single line");
        assert_eq!(preview("two\nlines"), "two⏎lines");
        assert_eq!(preview("crlf\r\nhere"), "crlf⏎here");
        assert_eq!(preview("a\r\nb\r\nc"), "a⏎b⏎c");
        assert_eq!(preview("  padded   twice  "), "padded twice");
        let long = "x".repeat(PREVIEW_CHARS + 40);
        let short = preview(&long);
        assert!(short.ends_with('…'));
        assert!(short.chars().count() <= PREVIEW_CHARS + 1);
    }

    #[test]
    fn preview_keeps_unicode_whole() {
        let text = "日本語のテキスト 🍒 ünïcode";
        assert_eq!(preview(text), text);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "delima-clip-pins-{name}-{}-{}",
            std::process::id(),
            now_seconds()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("clipboard-pins.conf")
    }

    #[test]
    fn pins_path_prefers_override_then_xdg_state_then_home() {
        use std::ffi::OsString;
        assert_eq!(
            pins_path_from(Some(OsString::from("/tmp/p.conf")), None, None),
            PathBuf::from("/tmp/p.conf")
        );
        assert_eq!(
            pins_path_from(
                None,
                Some(OsString::from("/state")),
                Some(OsString::from("/home/u"))
            ),
            PathBuf::from("/state/delima/clipboard-pins.conf")
        );
        assert_eq!(
            pins_path_from(None, None, Some(OsString::from("/home/u"))),
            PathBuf::from("/home/u/.local/state/delima/clipboard-pins.conf")
        );
    }

    #[test]
    fn saved_entries_round_trip_privately_and_never_enter_history_at_open() {
        use std::os::unix::fs::PermissionsExt;

        let path = scratch("round-trip");
        let mut store = ClipboardStore::open(path.clone());
        store.record_now("loose copy");
        store.record_now("keep one\nline two ✓");
        let keep_id = store.entries()[0].id;
        store.pin(keep_id);
        store.record_now("another loose copy");
        store.record_now("also loose");

        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("keep%20one%0Aline%20two%20%E2%9C%93"));
        assert!(!saved.contains("loose"));

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert!(
            !path
                .parent()
                .unwrap()
                .read_dir()
                .unwrap()
                .any(|entry| entry.unwrap().file_name().to_string_lossy().ends_with(".tmp")),
            "atomic write leaves no temp file"
        );

        // Opening restores Saved only. History starts empty, and loading saved
        // entries must not touch the active clipboard.
        let mut reloaded = ClipboardStore::open(path.clone());
        assert!(reloaded.entries().is_empty(), "saved rows are not session history");
        assert_eq!(reloaded.saved().len(), 1);
        assert_eq!(reloaded.saved()[0].text, "keep one\nline two ✓");
        assert!(reloaded.saved()[0].pinned);
        assert_eq!(reloaded.saved()[0].id, keep_id);

        // Copying a restored snippet again enters History with the saved id.
        reloaded.record("keep one\nline two ✓", 50);
        assert_eq!(reloaded.entries().len(), 1);
        assert_eq!(reloaded.entries()[0].id, keep_id);
        assert!(reloaded.entries()[0].pinned);
        assert_eq!(reloaded.entries()[0].copied_at, 50);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn saved_and_session_lists_mutate_independently() {
        let path = scratch("mutations");
        let mut store = ClipboardStore::open(path.clone());
        store.record("save me", 1);
        let saved_id = store.entries()[0].id;
        store.pin(saved_id);
        store.record("keep as history", 2);
        store.record("loose", 3);

        assert_eq!(store.saved().len(), 1);
        assert_eq!(store.entries().len(), 3);

        // Unstar removes Saved but leaves the session row in History.
        store.unpin(saved_id);
        assert!(store.saved().is_empty());
        assert!(store.entries().iter().any(|entry| entry.id == saved_id));
        assert!(!store.get(saved_id).unwrap().pinned);

        // Saving again keeps one saved copy; Clear removes only unsaved rows.
        store.pin(saved_id);
        assert_eq!(store.saved().len(), 1);
        assert_eq!(store.clear_unpinned(), 2);
        assert_eq!(store.entries().len(), 1);
        assert_eq!(store.entries()[0].id, saved_id);
        assert_eq!(store.saved().len(), 1);

        // Deleting from Saved leaves the session row; deleting History leaves
        // the saved copy.
        assert!(store.remove_saved(saved_id));
        assert!(store.saved().is_empty());
        assert!(store.entries().iter().any(|entry| entry.id == saved_id));
        store.pin(saved_id);
        assert!(store.remove(saved_id));
        assert!(store.entries().is_empty());
        assert_eq!(store.saved().len(), 1);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn malformed_pin_rows_are_skipped() {
        let path = scratch("malformed");
        fs::write(
            &path,
            "bogus\npinned nope 1 x\npinned 4 10 hello%20world\npinned 4 12 dup\n",
        )
        .unwrap();
        let store = ClipboardStore::open(path.clone());
        assert!(store.entries().is_empty());
        assert_eq!(store.saved().len(), 1);
        assert_eq!(store.saved()[0].id, 4);
        assert_eq!(store.saved()[0].text, "hello world");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
