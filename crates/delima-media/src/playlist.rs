//! Queue model: media discovery, natural ordering, repeat and shuffle.
//!
//! Nothing here touches GTK, so navigation rules are unit-testable without a
//! display or an audio sink.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Extensions the queue accepts when scanning a directory.
pub const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "mov", "avi", "mp3", "flac", "ogg", "oga", "opus", "wav", "m4a",
    "aac",
];

/// Whether `path` carries a recognised audio or video extension.
#[must_use]
pub fn is_media_path(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| MEDIA_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn strip_leading_zeros(digits: &[u8]) -> &[u8] {
    let mut index = 0;
    while index + 1 < digits.len() && digits[index] == b'0' {
        index += 1;
    }
    &digits[index..]
}

/// Natural, case-insensitive filename ordering: digit runs compare numerically.
#[must_use]
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a_lower = a.to_lowercase();
    let b_lower = b.to_lowercase();
    let a_bytes = a_lower.as_bytes();
    let b_bytes = b_lower.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a_bytes.len() && j < b_bytes.len() {
        if a_bytes[i].is_ascii_digit() && b_bytes[j].is_ascii_digit() {
            let a_start = i;
            while i < a_bytes.len() && a_bytes[i].is_ascii_digit() {
                i += 1;
            }
            let b_start = j;
            while j < b_bytes.len() && b_bytes[j].is_ascii_digit() {
                j += 1;
            }
            let a_num = strip_leading_zeros(&a_bytes[a_start..i]);
            let b_num = strip_leading_zeros(&b_bytes[b_start..j]);
            let order = a_num.len().cmp(&b_num.len()).then_with(|| a_num.cmp(b_num));
            if order != Ordering::Equal {
                return order;
            }
        } else {
            if a_bytes[i] != b_bytes[j] {
                return a_bytes[i].cmp(&b_bytes[j]);
            }
            i += 1;
            j += 1;
        }
    }
    let remaining = (a_bytes.len() - i).cmp(&(b_bytes.len() - j));
    if remaining != Ordering::Equal {
        return remaining;
    }
    a.cmp(b)
}

fn file_name_key(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Scans `dir` for regular media files, sorted naturally by filename.
///
/// Unreadable directories yield an empty list; non-media files and
/// subdirectories are skipped. Subdirectories are not traversed.
#[must_use]
pub fn scan_media_dir(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_media_path(&path) && path.is_file() {
            files.push(path);
        }
    }
    files.sort_by(|a, b| natural_cmp(&file_name_key(a), &file_name_key(b)));
    files
}

/// Expands command line inputs into a queue: directories are scanned for
/// recognised media files, explicit files are accepted as given, and missing
/// paths are ignored. Duplicates keep their first position.
#[must_use]
pub fn expand_inputs<I, P>(inputs: I) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut out = Vec::new();
    for input in inputs {
        let path = input.as_ref();
        let candidates: Vec<PathBuf> = if path.is_dir() {
            scan_media_dir(path)
        } else if path.is_file() {
            vec![path.to_path_buf()]
        } else {
            Vec::new()
        };
        for candidate in candidates {
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// Human-readable track title: the filename stem, falling back to the full
/// filename or path display when the name is empty.
#[must_use]
pub fn track_title(path: &Path) -> String {
    if let Some(stem) = path.file_stem().and_then(OsStr::to_str)
        && !stem.is_empty()
    {
        return stem.to_string();
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

/// Loop mode for the queue.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RepeatMode {
    /// Stop after the last track.
    #[default]
    Off,
    /// Replay the current track when it ends.
    One,
    /// Wrap around to the first track after the last.
    All,
}

impl RepeatMode {
    /// Cycling order used by the repeat button.
    pub const CYCLE: [Self; 3] = [Self::Off, Self::All, Self::One];

    /// Next mode in the cycle Off → All → One → Off.
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    /// UI label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::One => "One",
            Self::All => "All",
        }
    }

    /// MPRIS `LoopStatus` spelling.
    #[must_use]
    pub fn mpris(self) -> &'static str {
        match self {
            Self::Off => "None",
            Self::One => "Track",
            Self::All => "Playlist",
        }
    }

    /// Parses an MPRIS `LoopStatus` value.
    #[must_use]
    pub fn from_mpris(value: &str) -> Option<Self> {
        match value.trim() {
            "None" => Some(Self::Off),
            "Track" => Some(Self::One),
            "Playlist" => Some(Self::All),
            _ => None,
        }
    }
}

const DEFAULT_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Ordered playback queue with repeat and shuffle state.
///
/// `order` is the current playback permutation of `entries`; it is the
/// identity when shuffle is off and a Fisher–Yates permutation when on.
#[derive(Clone, Debug)]
pub struct Playlist {
    entries: Vec<PathBuf>,
    current: Option<usize>,
    shuffle: bool,
    order: Vec<usize>,
    cursor: usize,
    repeat: RepeatMode,
    rng_state: u64,
}

impl Default for Playlist {
    fn default() -> Self {
        Self::with_seed(DEFAULT_SEED)
    }
}

impl Playlist {
    /// Empty queue with a deterministic shuffle seed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Empty queue whose shuffle order derives from `seed`.
    #[must_use]
    pub fn with_seed(seed: u64) -> Self {
        Self {
            entries: Vec::new(),
            current: None,
            shuffle: false,
            order: Vec::new(),
            cursor: 0,
            repeat: RepeatMode::Off,
            rng_state: if seed == 0 { DEFAULT_SEED } else { seed },
        }
    }

    /// Replaces the shuffle seed, e.g. from the clock when a session starts.
    pub fn reseed(&mut self, seed: u64) {
        self.rng_state = if seed == 0 { DEFAULT_SEED } else { seed };
    }

    /// Number of queued tracks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the queue has no tracks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Queued paths in their original order.
    #[must_use]
    pub fn paths(&self) -> &[PathBuf] {
        &self.entries
    }

    /// Index of the selected track, if any.
    #[must_use]
    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    /// Selected path, if any.
    #[must_use]
    pub fn current_path(&self) -> Option<&Path> {
        self.current.map(|index| self.entries[index].as_path())
    }

    /// Whether shuffle is enabled.
    #[must_use]
    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    /// Current repeat mode.
    #[must_use]
    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    /// Sets the repeat mode.
    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.repeat = repeat;
    }

    /// Appends paths that are not already queued, returning how many were added.
    pub fn add_paths<I>(&mut self, paths: I) -> usize
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let mut added = 0;
        for path in paths {
            if self.push(path) {
                added += 1;
            }
        }
        added
    }

    /// Appends one path unless it is already queued.
    pub fn push(&mut self, path: PathBuf) -> bool {
        if self.entries.contains(&path) {
            return false;
        }
        let index = self.entries.len();
        self.entries.push(path);
        self.order.push(index);
        true
    }

    /// Keep the existing shuffle order. When removing the current track,
    /// select its successor in playback order, or the preceding final track.
    pub(crate) fn remove(&mut self, index: usize) {
        let Some(position) = self.order.iter().position(|&entry| entry == index) else {
            return;
        };
        self.entries.remove(index);
        self.order.remove(position);
        for entry in &mut self.order {
            if *entry > index {
                *entry -= 1;
            }
        }
        if self.current.is_some() {
            self.cursor = self
                .cursor
                .saturating_sub(usize::from(position < self.cursor))
                .min(self.order.len().saturating_sub(1));
            self.current = self.order.get(self.cursor).copied();
        }
    }

    /// Removes every track and resets the cursor.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.current = None;
        self.cursor = 0;
    }

    /// Selects `index` as the current track, returning its path when valid.
    pub fn set_current(&mut self, index: usize) -> Option<&Path> {
        if index >= self.entries.len() {
            return None;
        }
        self.current = Some(index);
        if let Some(position) = self.order.iter().position(|&entry| entry == index) {
            self.cursor = position;
        }
        Some(self.entries[index].as_path())
    }

    /// Selects `index` and returns a cloned path, ready for playback.
    pub fn play_index(&mut self, index: usize) -> Option<PathBuf> {
        self.set_current(index).map(Path::to_path_buf)
    }

    fn next_random(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn rebuild_order(&mut self, shuffle: bool) {
        let count = self.entries.len();
        self.order = (0..count).collect();
        if shuffle {
            for i in (1..count).rev() {
                let j = (self.next_random() % (i as u64 + 1)) as usize;
                self.order.swap(i, j);
            }
        }
        self.cursor = self
            .current
            .and_then(|current| self.order.iter().position(|&entry| entry == current))
            .unwrap_or(0);
    }

    /// Enables or disables shuffle, preserving the current track.
    pub fn set_shuffle(&mut self, enabled: bool) {
        if self.shuffle == enabled {
            return;
        }
        self.shuffle = enabled;
        self.rebuild_order(enabled);
    }

    /// Flips shuffle and returns the new state.
    pub fn toggle_shuffle(&mut self) -> bool {
        self.set_shuffle(!self.shuffle);
        self.shuffle
    }

    fn position_of_current(&self) -> Option<usize> {
        self.current
            .and_then(|current| self.order.iter().position(|&entry| entry == current))
    }

    fn step_forward(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }
        if self.order.len() != self.entries.len() {
            self.rebuild_order(self.shuffle);
        }
        let position = self.position_of_current();
        let next_position = match position {
            None => 0,
            Some(position) if position + 1 < self.order.len() => position + 1,
            Some(_) => match self.repeat {
                RepeatMode::All => 0,
                RepeatMode::Off | RepeatMode::One => return None,
            },
        };
        let index = self.order[next_position];
        self.cursor = next_position;
        self.current = Some(index);
        Some(index)
    }

    /// Moves to the next track in playback order.
    ///
    /// Starting from no selection picks the first track. At the end of the
    /// queue it wraps only in [`RepeatMode::All`]; otherwise returns `None` and
    /// keeps the current selection.
    pub fn next(&mut self) -> Option<PathBuf> {
        let index = self.step_forward()?;
        Some(self.entries[index].clone())
    }

    /// Result of the track ending naturally.
    ///
    /// [`RepeatMode::One`] replays the same track; [`RepeatMode::All`] wraps
    /// around; [`RepeatMode::Off`] advances until the last track and then
    /// returns `None`.
    pub fn advance_after_ended(&mut self) -> Option<PathBuf> {
        if self.entries.is_empty() {
            return None;
        }
        if self.repeat == RepeatMode::One {
            if let Some(current) = self.current {
                return Some(self.entries[current].clone());
            }
            let index = self.order.first().copied().unwrap_or(0);
            self.current = Some(index);
            return self.entries.get(index).cloned();
        }
        self.next()
    }

    /// Moves to the previous track in playback order.
    ///
    /// Wraps to the last track only in [`RepeatMode::All`]; otherwise stays at
    /// the first track and returns `None`.
    pub fn previous(&mut self) -> Option<PathBuf> {
        if self.entries.is_empty() {
            return None;
        }
        let position = self.position_of_current()?;
        let previous_position = if position == 0 {
            if self.repeat == RepeatMode::All {
                self.order.len().saturating_sub(1)
            } else {
                return None;
            }
        } else {
            position - 1
        };
        let index = self.order[previous_position];
        self.cursor = previous_position;
        self.current = Some(index);
        Some(self.entries[index].clone())
    }

    /// Whether [`Playlist::next`] or auto-repeat can produce another track.
    #[must_use]
    pub fn can_go_next(&self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        if self.repeat == RepeatMode::All || self.repeat == RepeatMode::One {
            return true;
        }
        match self.position_of_current() {
            None => true,
            Some(position) => position + 1 < self.order.len(),
        }
    }

    /// Whether [`Playlist::previous`] can move to another track.
    #[must_use]
    pub fn can_go_previous(&self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        match self.position_of_current() {
            None => false,
            Some(0) => self.repeat == RepeatMode::All,
            Some(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "delima-media-playlist-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create fixture dir");
        dir
    }

    fn queue(count: usize) -> Playlist {
        let mut playlist = Playlist::with_seed(42);
        for index in 0..count {
            playlist.push(PathBuf::from(format!("track{index}.mp3")));
        }
        playlist
    }

    #[test]
    fn removing_tracks_preserves_shuffled_successors() {
        let mut list = queue(4);
        list.set_shuffle(true);
        let order: Vec<_> = list
            .order
            .iter()
            .map(|&i| list.entries[i].clone())
            .collect();
        list.set_current(list.order[1]);
        list.remove(list.order[0]);
        assert_eq!(list.current_path(), Some(order[1].as_path()));
        list.remove(list.current_index().unwrap());
        assert_eq!(list.current_path(), Some(order[2].as_path()));
        assert_eq!(list.next(), Some(order[3].clone()));
        list.remove(list.current_index().unwrap());
        assert_eq!(list.current_path(), Some(order[2].as_path()));
        list.remove(0);
        assert_eq!(list.current_path(), None);
        assert!(list.is_empty());
    }

    #[test]
    fn media_paths_are_detected_case_insensitively() {
        assert!(is_media_path(Path::new("clip.MP4")));
        assert!(is_media_path(Path::new("song.flac")));
        assert!(is_media_path(Path::new("memo.ogg")));
        assert!(!is_media_path(Path::new("notes.txt")));
        assert!(!is_media_path(Path::new("archive.tar.gz")));
        assert!(!is_media_path(Path::new("noextension")));
    }

    #[test]
    fn directory_scan_filters_media_and_sorts_naturally() {
        let dir = fixture_dir("scan");
        fs::write(dir.join("episode10.mp3"), b"x").expect("write");
        fs::write(dir.join("episode2.mp3"), b"x").expect("write");
        fs::write(dir.join("README.md"), b"x").expect("write");
        fs::create_dir_all(dir.join("folder.mp4")).expect("create dir named like media");

        let scanned = scan_media_dir(&dir);
        let names: Vec<String> = scanned
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["episode2.mp3", "episode10.mp3"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_inputs_keeps_order_dedupes_and_accepts_explicit_files() {
        let dir = fixture_dir("expand");
        let explicit = dir.join("explicit.dat");
        fs::write(&explicit, b"x").expect("write explicit");
        fs::write(dir.join("b.mkv"), b"x").expect("write b");
        fs::write(dir.join("a.webm"), b"x").expect("write a");

        let expanded = expand_inputs([
            dir.join("missing.mp4"),
            dir.clone(),
            explicit.clone(),
            explicit.clone(),
        ]);
        let names: Vec<String> = expanded
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.webm", "b.mkv", "explicit.dat"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn titles_use_file_stem_with_fallback() {
        assert_eq!(
            track_title(Path::new("/music/Midnight City.mp3")),
            "Midnight City"
        );
        assert_eq!(track_title(Path::new("/music/untitled.mp4")), "untitled");
    }

    #[test]
    fn repeat_cycles_and_maps_to_mpris_loop_status() {
        let mut mode = RepeatMode::Off;
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(mode);
            mode = mode.next();
        }
        assert_eq!(
            seen,
            vec![RepeatMode::Off, RepeatMode::All, RepeatMode::One]
        );
        assert_eq!(RepeatMode::Off.mpris(), "None");
        assert_eq!(RepeatMode::One.mpris(), "Track");
        assert_eq!(RepeatMode::All.mpris(), "Playlist");
        assert_eq!(RepeatMode::from_mpris("Track"), Some(RepeatMode::One));
        assert_eq!(RepeatMode::from_mpris("None"), Some(RepeatMode::Off));
        assert_eq!(RepeatMode::from_mpris("Playlist"), Some(RepeatMode::All));
        assert_eq!(RepeatMode::from_mpris("bogus"), None);
    }

    #[test]
    fn next_and_previous_follow_queue_order_with_off_repeat() {
        let mut playlist = queue(3);
        assert_eq!(playlist.current_path(), None);
        assert!(playlist.can_go_next());
        assert!(!playlist.can_go_previous());

        assert_eq!(playlist.next(), Some(PathBuf::from("track0.mp3")));
        assert_eq!(playlist.current_index(), Some(0));
        assert!(!playlist.can_go_previous());
        assert_eq!(playlist.next(), Some(PathBuf::from("track1.mp3")));
        assert!(playlist.can_go_previous());
        assert_eq!(playlist.next(), Some(PathBuf::from("track2.mp3")));
        assert!(!playlist.can_go_next());
        assert_eq!(playlist.next(), None);
        assert_eq!(playlist.current_index(), Some(2));

        assert_eq!(playlist.previous(), Some(PathBuf::from("track1.mp3")));
        assert_eq!(playlist.current_index(), Some(1));
        assert_eq!(playlist.previous(), Some(PathBuf::from("track0.mp3")));
        assert_eq!(playlist.previous(), None);
        assert_eq!(playlist.current_index(), Some(0));
    }

    #[test]
    fn repeat_one_replays_and_repeat_all_wraps() {
        let mut playlist = queue(3);
        playlist.set_repeat(RepeatMode::One);
        playlist.set_current(1);
        assert_eq!(
            playlist.advance_after_ended(),
            Some(PathBuf::from("track1.mp3"))
        );
        assert_eq!(playlist.current_index(), Some(1));

        playlist.set_repeat(RepeatMode::All);
        playlist.set_current(2);
        assert_eq!(
            playlist.advance_after_ended(),
            Some(PathBuf::from("track0.mp3"))
        );
        assert_eq!(playlist.current_index(), Some(0));
        assert_eq!(playlist.previous(), Some(PathBuf::from("track2.mp3")));
        assert_eq!(playlist.current_index(), Some(2));
    }

    #[test]
    fn off_repeat_ends_queue_after_last_track() {
        let mut playlist = queue(2);
        playlist.set_current(1);
        assert_eq!(playlist.advance_after_ended(), None);
        assert_eq!(playlist.current_index(), Some(1));
    }

    #[test]
    fn shuffle_visits_every_entry_once_and_preserves_current() {
        let mut playlist = Playlist::with_seed(7);
        for name in ["a.mp3", "b.mp3", "c.mp3", "d.mp3", "e.mp3", "f.mp3"] {
            playlist.push(PathBuf::from(name));
        }
        playlist.set_shuffle(true);
        assert!(playlist.shuffle());

        let mut visited = Vec::new();
        while let Some(next) = playlist.next() {
            visited.push(next);
        }
        let mut sorted = visited.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(visited.len(), 6);
        assert_eq!(
            sorted.len(),
            6,
            "shuffle must not repeat a track in a cycle"
        );

        playlist.set_shuffle(false);
        playlist.set_current(2);
        playlist.set_shuffle(true);
        assert_eq!(playlist.current_path(), Some(Path::new("c.mp3")));
        playlist.set_repeat(RepeatMode::All);
        let mut cycle = vec![playlist.current_path().unwrap().to_path_buf()];
        for _ in 0..5 {
            cycle.push(playlist.next().expect("repeat all wraps"));
        }
        cycle.sort();
        cycle.dedup();
        assert_eq!(cycle.len(), 6, "a wrapped shuffle cycle visits every entry");
    }

    #[test]
    fn shuffle_toggle_via_helper_and_duplicate_push_ignored() {
        let mut playlist = Playlist::new();
        assert!(playlist.push(PathBuf::from("one.mp3")));
        assert!(!playlist.push(PathBuf::from("one.mp3")));
        assert_eq!(playlist.len(), 1);
        assert!(playlist.toggle_shuffle());
        assert!(!playlist.toggle_shuffle());
        playlist.clear();
        assert!(playlist.is_empty());
        assert_eq!(playlist.current_path(), None);
    }
}
