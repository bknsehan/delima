//! Directory entries, sorting and filtering — all pure and filesystem-free.
//!
//! The view models hold `Entry` values built by the loader; everything the user
//! can reorder or hide is computed here so it can be tested without a directory.

use std::cmp::Ordering;
use std::path::PathBuf;

use gtk::glib;

/// What an entry is, at the granularity the file manager cares about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Directory,
    /// A regular file.
    File,
    /// A symlink to something.
    Symlink,
    /// A socket, FIFO or device node.
    Special,
}

impl Kind {
    /// Whether this entry can be entered as a folder.
    pub fn is_dir(self) -> bool {
        self == Kind::Directory
    }
}

/// One row in the file view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// File name without the directory part.
    pub name: String,
    /// Absolute path to the entry.
    pub path: PathBuf,
    pub kind: Kind,
    /// Size in bytes; 0 for directories, whose size is computed on demand.
    pub size: u64,
    /// Modification time as seconds since the Unix epoch.
    pub modified: i64,
    /// Lowercase extension without the dot, empty when there is none.
    pub extension: String,
    /// Whether the name starts with a dot.
    pub hidden: bool,
    /// Whether the file is executable.
    pub executable: bool,
}

impl Entry {
    /// Builds an entry from the parts the loader knows.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: String,
        path: PathBuf,
        kind: Kind,
        size: u64,
        modified: i64,
        executable: bool,
    ) -> Self {
        let hidden = name.starts_with('.');
        let extension = name
            .rsplit_once('.')
            .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .unwrap_or_default();
        Self {
            name,
            path,
            kind,
            size,
            modified,
            extension,
            hidden,
            executable,
        }
    }

    /// A Windows executable or installer, opened with `delima-win`.
    pub fn is_windows_installer(&self) -> bool {
        matches!(self.extension.as_str(), "exe" | "msi")
    }

    /// The label shown in the Type column.
    pub fn type_label(&self) -> String {
        match self.kind {
            Kind::Directory => "Folder".to_string(),
            Kind::Symlink => "Link".to_string(),
            Kind::Special => "Special file".to_string(),
            Kind::File => {
                if self.extension.is_empty() {
                    "File".to_string()
                } else {
                    format!("{} file", self.extension.to_uppercase())
                }
            }
        }
    }

    /// Short label for the compact type badge in list rows.
    pub fn type_badge(&self) -> String {
        match self.kind {
            Kind::Directory => "Folder".to_string(),
            Kind::Symlink => "Link".to_string(),
            Kind::Special => "Special".to_string(),
            Kind::File => {
                if self.extension.is_empty() {
                    "File".to_string()
                } else {
                    self.extension.to_uppercase()
                }
            }
        }
    }
}

/// Column the view is sorted by.
///
/// The three explicit ordering keys live beside the separate date selector;
/// [`SortOrder`] remembers which one is active. `Modified` is kept as the
/// primary key used when the date selector is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortKey {
    #[default]
    Name,
    Size,
    Modified,
    Type,
}

impl SortKey {
    /// Short label used by tests and compact captions.
    pub fn label(self) -> &'static str {
        match self {
            SortKey::Name => "Name",
            SortKey::Size => "Size",
            SortKey::Modified => "Modified",
            SortKey::Type => "Type",
        }
    }

    /// Full label for the ordering section of the sort menu.
    pub fn menu_label(self) -> &'static str {
        match self {
            SortKey::Name => "Alphabetical (Name)",
            SortKey::Size => "Size",
            SortKey::Modified => "Date",
            SortKey::Type => "Type / Extension",
        }
    }

    /// Whether this key is one of the non-date ordering choices.
    pub fn is_ordering_key(self) -> bool {
        !matches!(self, SortKey::Modified)
    }
}

/// Direction for the non-date ordering keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortDirection {
    /// A→Z, smallest first, natural type order.
    #[default]
    Normal,
    /// Z→A, largest first, reversed type order.
    Reversed,
}

impl SortDirection {
    /// Human label for name/type rows.
    pub fn label(self) -> &'static str {
        match self {
            SortDirection::Normal => "Normal",
            SortDirection::Reversed => "Reversed",
        }
    }

    /// Label for the name row's direction choices.
    pub fn name_label(self) -> &'static str {
        match self {
            SortDirection::Normal => "Normal (A → Z)",
            SortDirection::Reversed => "Reversed (Z → A)",
        }
    }

    /// Label for the size row's direction choices.
    pub fn size_label(self) -> &'static str {
        match self {
            SortDirection::Normal => "Smallest",
            SortDirection::Reversed => "Largest",
        }
    }

    /// Whether the order is ascending/natural.
    pub fn is_normal(self) -> bool {
        self == SortDirection::Normal
    }

    /// The opposite direction.
    pub fn toggled(self) -> Self {
        match self {
            SortDirection::Normal => SortDirection::Reversed,
            SortDirection::Reversed => SortDirection::Normal,
        }
    }
}

/// Direction used when the separate date selector is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DateOrder {
    /// Most recently modified first.
    #[default]
    NewestFirst,
    /// Least recently modified first.
    OldestFirst,
}

impl DateOrder {
    /// Human label for the date selector.
    pub fn label(self) -> &'static str {
        match self {
            DateOrder::NewestFirst => "Newest First",
            DateOrder::OldestFirst => "Oldest First",
        }
    }

    /// Whether the newest entry should lead.
    pub fn is_newest_first(self) -> bool {
        self == DateOrder::NewestFirst
    }

    /// The equivalent generic sort direction (newest is descending).
    pub fn direction(self) -> SortDirection {
        match self {
            DateOrder::NewestFirst => SortDirection::Reversed,
            DateOrder::OldestFirst => SortDirection::Normal,
        }
    }

    /// The opposite date order.
    pub fn toggled(self) -> Self {
        match self {
            DateOrder::NewestFirst => DateOrder::OldestFirst,
            DateOrder::OldestFirst => DateOrder::NewestFirst,
        }
    }
}

/// How the view is ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortOrder {
    /// Active ordering key. Set to [`SortKey::Modified`] while the date
    /// selector is active.
    pub key: SortKey,
    /// Direction for `Name` / `Type` / `Size`; retained while date is active
    /// so switching back never needs a manual flip.
    pub direction: SortDirection,
    /// Remembered date direction whenever the date selector is selected.
    pub date_order: DateOrder,
    /// Keep directories above files regardless of the key.
    pub folders_first: bool,
}

impl Default for SortOrder {
    fn default() -> Self {
        Self::name_ascending()
    }
}

impl SortOrder {
    /// The default a fresh tab starts with.
    pub fn name_ascending() -> Self {
        Self {
            key: SortKey::Name,
            direction: SortDirection::Normal,
            date_order: DateOrder::NewestFirst,
            folders_first: true,
        }
    }

    /// Default order with newest-first date sorting active.
    pub fn newest_first() -> Self {
        let mut order = Self::name_ascending();
        order.set_date_order(DateOrder::NewestFirst);
        order
    }

    /// Default order with oldest-first date sorting active.
    pub fn oldest_first() -> Self {
        let mut order = Self::name_ascending();
        order.set_date_order(DateOrder::OldestFirst);
        order
    }

    /// Selects one of the explicit ordering keys while keeping the direction,
    /// remembered date order and folder grouping intact.
    pub fn set_key(&mut self, key: SortKey) {
        if key.is_ordering_key() {
            self.key = key;
        } else {
            self.key = SortKey::Modified;
        }
    }

    /// Selects one of the explicit ordering keys and a direction.
    pub fn set_key_direction(&mut self, key: SortKey, direction: SortDirection) {
        self.key = key;
        if key.is_ordering_key() {
            self.direction = direction;
        }
    }

    /// Sets the non-date direction without changing the active key.
    pub fn set_direction(&mut self, direction: SortDirection) {
        self.direction = direction;
    }

    /// Flips the non-date direction.
    pub fn toggle_direction(&mut self) {
        self.direction = self.direction.toggled();
    }

    /// Activates the date selector and remembers `order`.
    pub fn set_date_order(&mut self, order: DateOrder) {
        self.date_order = order;
        self.key = SortKey::Modified;
    }

    /// Whether the date selector is the active criterion.
    pub fn is_date_sorted(&self) -> bool {
        matches!(self.key, SortKey::Modified)
    }

    /// The direction actually applied by [`compare`].
    pub fn effective_direction(&self) -> SortDirection {
        if self.is_date_sorted() {
            self.date_order.direction()
        } else {
            self.direction
        }
    }

    /// Flips the active criterion's direction.
    pub fn toggle_active_direction(&mut self) {
        if self.is_date_sorted() {
            self.date_order = self.date_order.toggled();
        } else {
            self.direction = self.direction.toggled();
        }
    }
}

/// Compares two entries under `order`.
///
/// Folders sort as a group when `folders_first` is set, so a size sort never
/// interleaves a directory (whose size is unknown) with files.
pub fn compare(a: &Entry, b: &Entry, order: SortOrder) -> Ordering {
    if order.folders_first {
        match (a.kind.is_dir(), b.kind.is_dir()) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
    }
    let primary = match order.key {
        SortKey::Name => name_order(a, b),
        SortKey::Size => a.size.cmp(&b.size).then_with(|| name_order(a, b)),
        SortKey::Modified => a.modified.cmp(&b.modified).then_with(|| name_order(a, b)),
        SortKey::Type => {
            // Group by user-facing type, then extension, then name so files
            // with the same extension stay alphabetically ordered.
            a.type_label()
                .to_lowercase()
                .cmp(&b.type_label().to_lowercase())
                .then_with(|| a.extension.cmp(&b.extension))
                .then_with(|| name_order(a, b))
        }
    };
    match order.effective_direction() {
        SortDirection::Normal => primary,
        SortDirection::Reversed => primary.reverse(),
    }
}

/// Case-insensitive name order with a deterministic tie-break.
///
/// Two names differing only by case must not compare equal, or the sort is not
/// a total order and the list flickers between runs.
fn name_order(a: &Entry, b: &Entry) -> Ordering {
    a.name
        .to_lowercase()
        .cmp(&b.name.to_lowercase())
        .then_with(|| a.name.cmp(&b.name))
}

/// Sorts a slice of entries in place.
pub fn sort_entries(entries: &mut [Entry], order: SortOrder) {
    entries.sort_by(|a, b| compare(a, b, order));
}

/// What the view keeps visible.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    /// Include dotfiles.
    pub show_hidden: bool,
    /// Case-insensitive substring matched against the name.
    pub query: String,
}

impl Filter {
    /// Whether `entry` passes this filter.
    pub fn matches(&self, entry: &Entry) -> bool {
        if !self.show_hidden && entry.hidden {
            return false;
        }
        if self.query.is_empty() {
            return true;
        }
        entry
            .name
            .to_lowercase()
            .contains(&self.query.to_lowercase())
    }

    /// Applies the filter to a list, keeping order.
    pub fn apply<'a>(&self, entries: &'a [Entry]) -> Vec<&'a Entry> {
        entries.iter().filter(|entry| self.matches(entry)).collect()
    }
}

/// Formats a byte count the way a file manager status bar does.
///
/// Uses decimal units (`KB`, `MB`) because disk vendors and GNOME's own file
/// manager report decimal sizes, so `14.2 MB` means what a user expects.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    // One decimal below 10 units keeps `9.4 MB` readable while `142 GB` stays
    // short; trailing `.0` is dropped.
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// Current wall-clock time in seconds since the Unix epoch.
#[must_use]
pub fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn local_date_time(timestamp: i64) -> Option<glib::DateTime> {
    if timestamp <= 0 {
        return None;
    }
    glib::DateTime::from_unix_local(timestamp).ok()
}

fn same_calendar_day(a: &glib::DateTime, b: &glib::DateTime) -> bool {
    a.year() == b.year() && a.month() == b.month() && a.day_of_month() == b.day_of_month()
}

fn friendly_time(dt: &glib::DateTime) -> String {
    let hour = dt.hour().rem_euclid(24);
    let display_hour = match hour % 12 {
        0 => 12,
        other => other,
    };
    let meridiem = if hour < 12 { "AM" } else { "PM" };
    format!("{display_hour}:{:02} {meridiem}", dt.minute())
}

/// Formats a modification timestamp for the list's Modified column.
///
/// Today and yesterday stay relative (`Today, 2:04 AM`), while older dates use
/// a readable calendar date (`Feb 16, 2026`).
#[must_use]
pub fn format_modified(modified: i64) -> String {
    format_modified_at(modified, now_unix_secs())
}

/// Deterministic form of [`format_modified`] with an explicit `now`.
#[must_use]
pub fn format_modified_at(modified: i64, now: i64) -> String {
    let Some(stamp) = local_date_time(modified) else {
        return String::new();
    };
    let Some(now_dt) = local_date_time(now) else {
        return String::new();
    };
    if same_calendar_day(&stamp, &now_dt) {
        return format!("Today, {}", friendly_time(&stamp));
    }
    if let Ok(yesterday) = now_dt.add_days(-1)
        && same_calendar_day(&stamp, &yesterday)
    {
        return format!("Yesterday, {}", friendly_time(&stamp));
    }
    let month = MONTH_NAMES
        .get((stamp.month() - 1).clamp(0, 11) as usize)
        .copied()
        .unwrap_or("");
    format!("{month} {}, {}", stamp.day_of_month(), stamp.year())
}

/// Exact local timestamp for tooltips (`2026-02-16 14:04:00`).
#[must_use]
pub fn format_timestamp_exact(timestamp: i64) -> String {
    let Some(stamp) = local_date_time(timestamp) else {
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        stamp.year(),
        stamp.month(),
        stamp.day_of_month(),
        stamp.hour(),
        stamp.minute(),
        stamp.second()
    )
}

/// Status-bar summary of the current selection.
pub fn selection_summary(entries: &[&Entry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let total: u64 = entries
        .iter()
        .filter(|entry| !entry.kind.is_dir())
        .map(|entry| entry.size)
        .sum();
    let folders = entries.iter().filter(|entry| entry.kind.is_dir()).count();
    let noun = if entries.len() == 1 { "item" } else { "items" };
    if folders == entries.len() {
        // Folders carry no meaningful size until scanned.
        format!("{} {noun} selected", entries.len())
    } else {
        format!("{} {noun} selected ({})", entries.len(), format_size(total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: Kind, size: u64, modified: i64) -> Entry {
        Entry::new(
            name.to_string(),
            PathBuf::from("/tmp").join(name),
            kind,
            size,
            modified,
            false,
        )
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    #[test]
    fn extension_and_hidden_are_derived_from_the_name() {
        let e = entry("report.tar.gz", Kind::File, 1, 0);
        assert_eq!(e.extension, "gz");
        assert!(!e.hidden);
        assert!(entry(".bashrc", Kind::File, 1, 0).hidden);
        // A leading dot is not an extension.
        assert_eq!(entry(".bashrc", Kind::File, 1, 0).extension, "");
        assert_eq!(entry("README", Kind::File, 1, 0).extension, "");
    }

    #[test]
    fn windows_installers_are_recognised() {
        assert!(entry("setup.exe", Kind::File, 1, 0).is_windows_installer());
        assert!(entry("APP.MSI", Kind::File, 1, 0).is_windows_installer());
        assert!(!entry("script.sh", Kind::File, 1, 0).is_windows_installer());
    }

    #[test]
    fn folders_sort_above_files_when_requested() {
        let mut entries = vec![
            entry("b.txt", Kind::File, 10, 0),
            entry("a", Kind::Directory, 0, 0),
        ];
        sort_entries(&mut entries, SortOrder::name_ascending());
        assert_eq!(names(&entries), ["a", "b.txt"]);
    }

    #[test]
    fn folders_first_can_be_disabled() {
        let mut entries = vec![
            entry("b.txt", Kind::File, 10, 0),
            entry("a", Kind::Directory, 0, 0),
        ];
        let order = SortOrder {
            folders_first: false,
            ..SortOrder::name_ascending()
        };
        sort_entries(&mut entries, order);
        assert_eq!(names(&entries), ["a", "b.txt"]);
    }

    #[test]
    fn reversed_direction_flips_within_the_folder_group() {
        let mut entries = vec![
            entry("a.txt", Kind::File, 10, 0),
            entry("b.txt", Kind::File, 20, 0),
            entry("dir", Kind::Directory, 0, 0),
        ];
        let order = SortOrder {
            direction: SortDirection::Reversed,
            ..SortOrder::name_ascending()
        };
        sort_entries(&mut entries, order);
        // The folder still leads; only the file order flips.
        assert_eq!(names(&entries), ["dir", "b.txt", "a.txt"]);
    }

    #[test]
    fn sorts_by_size_and_type_in_both_directions() {
        let mut entries = vec![
            entry("small.txt", Kind::File, 1, 300),
            entry("big.txt", Kind::File, 900, 100),
            entry("mid.pdf", Kind::File, 500, 200),
        ];
        let by_size = SortOrder {
            key: SortKey::Size,
            direction: SortDirection::Normal,
            ..SortOrder::name_ascending()
        };
        sort_entries(&mut entries, by_size);
        assert_eq!(names(&entries), ["small.txt", "mid.pdf", "big.txt"]);

        let largest = SortOrder {
            direction: SortDirection::Reversed,
            ..by_size
        };
        sort_entries(&mut entries, largest);
        assert_eq!(names(&entries), ["big.txt", "mid.pdf", "small.txt"]);

        let by_type = SortOrder {
            key: SortKey::Type,
            direction: SortDirection::Normal,
            ..SortOrder::name_ascending()
        };
        sort_entries(&mut entries, by_type);
        assert_eq!(names(&entries), ["mid.pdf", "big.txt", "small.txt"]);

        let reversed_type = SortOrder {
            direction: SortDirection::Reversed,
            ..by_type
        };
        sort_entries(&mut entries, reversed_type);
        assert_eq!(names(&entries), ["small.txt", "big.txt", "mid.pdf"]);
    }

    #[test]
    fn date_order_sorts_by_modified_and_remembers_its_direction() {
        let mut entries = vec![
            entry("old.txt", Kind::File, 1, 100),
            entry("new.txt", Kind::File, 1, 300),
            entry("mid.txt", Kind::File, 1, 200),
        ];
        let mut order = SortOrder::name_ascending();
        order.set_date_order(DateOrder::NewestFirst);
        assert!(order.is_date_sorted());
        assert_eq!(order.key, SortKey::Modified);
        sort_entries(&mut entries, order);
        assert_eq!(names(&entries), ["new.txt", "mid.txt", "old.txt"]);

        order.set_date_order(DateOrder::OldestFirst);
        sort_entries(&mut entries, order);
        assert_eq!(names(&entries), ["old.txt", "mid.txt", "new.txt"]);

        // Selecting a name/type/size key keeps the remembered date order.
        order.set_key(SortKey::Name);
        assert!(!order.is_date_sorted());
        assert_eq!(order.date_order, DateOrder::OldestFirst);
        order.set_date_order(order.date_order);
        assert_eq!(order.key, SortKey::Modified);
        sort_entries(&mut entries, order);
        assert_eq!(names(&entries), ["old.txt", "mid.txt", "new.txt"]);
    }

    #[test]
    fn choosing_name_after_date_keeps_its_own_direction() {
        let mut order = SortOrder::name_ascending();
        order.set_key_direction(SortKey::Name, SortDirection::Reversed);
        order.set_date_order(DateOrder::NewestFirst);
        order.set_key(SortKey::Name);
        assert_eq!(order.key, SortKey::Name);
        assert_eq!(order.direction, SortDirection::Reversed);
        assert_eq!(order.effective_direction(), SortDirection::Reversed);
    }

    #[test]
    fn direction_labels_match_the_menu() {
        assert_eq!(SortDirection::Normal.name_label(), "Normal (A → Z)");
        assert_eq!(SortDirection::Reversed.name_label(), "Reversed (Z → A)");
        assert_eq!(SortDirection::Normal.size_label(), "Smallest");
        assert_eq!(SortDirection::Reversed.size_label(), "Largest");
        assert_eq!(DateOrder::NewestFirst.label(), "Newest First");
        assert_eq!(DateOrder::OldestFirst.label(), "Oldest First");
        assert_eq!(SortKey::Name.menu_label(), "Alphabetical (Name)");
        assert_eq!(SortKey::Type.menu_label(), "Type / Extension");
    }

    #[test]
    fn case_differences_are_a_total_order() {
        let a = entry("apple", Kind::File, 1, 0);
        let b = entry("Apple", Kind::File, 1, 0);
        assert_ne!(
            compare(&a, &b, SortOrder::name_ascending()),
            Ordering::Equal
        );
        assert_eq!(
            compare(&a, &b, SortOrder::name_ascending()),
            compare(&a, &b, SortOrder::name_ascending())
                .reverse()
                .reverse()
        );
    }

    #[test]
    fn filter_hides_dotfiles_unless_asked() {
        let entries = vec![
            entry(".hidden", Kind::File, 1, 0),
            entry("visible.txt", Kind::File, 1, 0),
        ];
        let plain = Filter::default();
        assert_eq!(plain.apply(&entries).len(), 1);
        let with_hidden = Filter {
            show_hidden: true,
            ..Filter::default()
        };
        assert_eq!(with_hidden.apply(&entries).len(), 2);
    }

    #[test]
    fn filter_query_is_case_insensitive_substring() {
        let entries = vec![
            entry("Report.pdf", Kind::File, 1, 0),
            entry("notes.txt", Kind::File, 1, 0),
        ];
        let filter = Filter {
            show_hidden: true,
            query: "REP".to_string(),
        };
        let kept = filter.apply(&entries);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "Report.pdf");
    }

    #[test]
    fn sizes_use_decimal_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1000), "1.0 KB");
        assert_eq!(format_size(14_200_000), "14 MB");
        assert_eq!(format_size(142_800_000_000), "143 GB");
    }

    #[test]
    fn selection_summary_counts_and_sizes() {
        let a = entry("a.bin", Kind::File, 1_000_000, 0);
        let b = entry("b.bin", Kind::File, 500_000, 0);
        assert_eq!(selection_summary(&[&a, &b]), "2 items selected (1.5 MB)");
        assert_eq!(selection_summary(&[&a]), "1 item selected (1.0 MB)");
        assert_eq!(selection_summary(&[]), "");
        let dir = entry("folder", Kind::Directory, 0, 0);
        assert_eq!(selection_summary(&[&dir]), "1 item selected");
    }

    #[test]
    fn type_labels_are_user_facing() {
        assert_eq!(entry("a", Kind::Directory, 0, 0).type_label(), "Folder");
        assert_eq!(entry("a.pdf", Kind::File, 0, 0).type_label(), "PDF file");
        assert_eq!(entry("a", Kind::File, 0, 0).type_label(), "File");
        assert_eq!(entry("a", Kind::Symlink, 0, 0).type_label(), "Link");
        assert_eq!(entry("a.pdf", Kind::File, 0, 0).type_badge(), "PDF");
        assert_eq!(entry("a", Kind::Directory, 0, 0).type_badge(), "Folder");
    }

    fn local_secs(year: i32, month: i32, day: i32, hour: i32, minute: i32, second: i32) -> i64 {
        glib::DateTime::from_local(year, month, day, hour, minute, f64::from(second))
            .expect("valid local time")
            .to_unix()
    }

    #[test]
    fn modified_dates_are_human_friendly_with_exact_tooltip() {
        let now = local_secs(2026, 2, 16, 18, 0, 0);
        let today = local_secs(2026, 2, 16, 14, 4, 0);
        let yesterday = local_secs(2026, 2, 15, 5, 21, 0);
        let older = local_secs(2026, 2, 1, 9, 5, 7);

        assert_eq!(format_modified_at(today, now), "Today, 2:04 PM");
        assert_eq!(format_modified_at(yesterday, now), "Yesterday, 5:21 AM");
        assert_eq!(format_modified_at(older, now), "Feb 1, 2026");
        assert_eq!(format_timestamp_exact(older), "2026-02-01 09:05:07");
        assert_eq!(format_modified_at(0, now), "");
        assert_eq!(format_timestamp_exact(0), "");
    }
}
