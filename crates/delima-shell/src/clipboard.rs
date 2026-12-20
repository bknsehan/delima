//! Clipboard history model, independent of GTK.
//!
//! The compositor reports every new `wl_data_device` selection over IPC; this
//! store turns that stream into a bounded, deduplicated history with pinning.
//!
//! The compositor reports every new `wl_data_device` clipboard selection over
//! IPC; this store turns that stream into a bounded, deduplicated history with
//! pinning. Keeping it pure makes dedup, eviction, and pin behaviour unit
//! testable without a display server.

use std::time::{SystemTime, UNIX_EPOCH};

/// Cap on remembered *unpinned* entries.
///
/// Pinned entries are exempt: pinning is the user saying "keep this", so a
/// pinned row can never be evicted to make room for a newer copy.
pub const HISTORY_LIMIT: usize = 25;

/// Maximum characters shown in a row preview.
pub const PREVIEW_CHARS: usize = 96;

/// One clipboard history entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClipboardEntry {
    /// Stable identity, assigned once and never reused.
    pub id: u64,
    /// Full text, exactly as copied.
    pub text: String,
    /// Pinned entries survive the cap and are never evicted automatically.
    pub pinned: bool,
    /// Seconds since the Unix epoch when the entry was last copied.
    pub copied_at: u64,
}

/// Bounded, deduplicated clipboard history.
#[derive(Clone, Debug, Default)]
pub struct ClipboardStore {
    /// Newest first.
    entries: Vec<ClipboardEntry>,
    next_id: u64,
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
    /// Empty history.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every entry, newest first.
    #[must_use]
    pub fn entries(&self) -> &[ClipboardEntry] {
        &self.entries
    }

    /// Number of unpinned entries (what the cap counts).
    #[must_use]
    pub fn unpinned_len(&self) -> usize {
        self.entries.iter().filter(|entry| !entry.pinned).count()
    }

    /// Whether the history holds nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records a copy that happened at `copied_at` (Unix seconds).
    ///
    /// Blank and whitespace-only text is rejected: it cannot be pasted
    /// meaningfully and would fill the list with invisible rows. Trailing line
    /// breaks are trimmed, because a copy that ends its last line is still the
    /// same text as one that does not.
    ///
    /// A copy equal to an existing row *promotes* it instead of duplicating:
    /// the row keeps its id — and therefore its pin — and moves to the top.
    pub fn record(&mut self, text: &str, copied_at: u64) -> Recorded {
        let text = text.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            return Recorded::Rejected;
        }
        if let Some(index) = self.entries.iter().position(|entry| entry.text == text) {
            let mut entry = self.entries.remove(index);
            entry.copied_at = copied_at;
            self.entries.insert(0, entry);
            return Recorded::Promoted;
        }
        self.next_id += 1;
        self.entries.insert(
            0,
            ClipboardEntry {
                id: self.next_id,
                text: text.to_string(),
                pinned: false,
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

    /// Drops the oldest unpinned entries past [`HISTORY_LIMIT`].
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

    /// Looks one entry up by id.
    #[cfg(test)]
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&ClipboardEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Pins one entry. A pin is what exempts a row from the cap.
    pub fn pin(&mut self, id: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.pinned = true;
        }
    }

    /// Unpins one entry, trimming the history if that pushed it over the cap.
    pub fn unpin(&mut self, id: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.pinned = false;
        }
        self.trim_unpinned();
    }

    /// Toggles one entry's pin.
    pub fn toggle_pin(&mut self, id: u64) {
        let pinned = self
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .is_some_and(|entry| entry.pinned);
        if pinned {
            self.unpin(id);
        } else {
            self.pin(id);
        }
    }

    /// Removes one entry. Returns whether it existed.
    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    /// Removes every unpinned entry, keeping pins. Returns how many went.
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
        // A CRLF pair is one break, not two.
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
}
