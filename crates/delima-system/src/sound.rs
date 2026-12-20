//! Desktop sound cues: the event set, the theme search path and a detached
//! player.
//!
//! Paths are resolved against the freedesktop sound-theme layout
//! (`<dir>/<theme>/stereo/<event>.ogg`), plus a development fallback into the
//! repository's vendored `assets/sounds` tree so an uninstalled build still
//! has cues. The player spawns `pw-play`/`paplay`/`canberra-gtk-play` detached
//! with null stdio, so a UI thread never waits on an audio device — and never
//! panics when the theme, the file or the backend is missing.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::mock;

/// Environment variable that silences every cue, for harnesses and headless
/// sessions.
pub const DISABLE_ENV: &str = "DELIMA_DISABLE_SOUNDS";
/// Environment variable pointing at an unpacked sound-theme tree.
///
/// Both `<dir>/stereo/<event>.ogg` and `<dir>/<theme>/stereo/<event>.ogg` are
/// accepted, so the variable can name either a theme or a directory of themes.
pub const THEME_DIR_ENV: &str = "DELIMA_SOUND_THEME_DIR";
/// Test-only guard: when set to `1`, [`play_event`] resolves the path but never
/// spawns a player.
pub const TEST_MOCK_ENV: &str = "DELIMA_SOUND_MOCK";

/// Theme used when the caller names none.
pub const DEFAULT_THEME: &str = "sleepy-fox";

/// Repository-relative sound assets, used only when an uninstalled binary runs
/// from a development tree. The directory is located from the running
/// executable, so no build-machine path is embedded in the binary.
fn dev_sounds_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().skip(1).find_map(|ancestor| {
        let candidate = ancestor.join("assets").join("sounds");
        candidate
            .join(DEFAULT_THEME)
            .join("index.theme")
            .is_file()
            .then_some(candidate)
    })
}

/// Minimum gap between two plays of the same event.
///
/// Volume scrolling fires dozens of steps per second; without a gate the
/// player would be launched (and killed) faster than the audio server can
/// render, which stutters instead of sounding like a cue.
pub const DEBOUNCE: Duration = Duration::from_millis(75);

/// One standard sound event.
///
/// The file name is the freedesktop sound-naming spec spelling, so the same
/// theme works for other desktop components that play cues themselves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SoundEvent {
    /// Volume stepped by a scroll, a slider or a mute toggle.
    AudioVolumeChange,
    /// A new instant message.
    MessageNewInstant,
    /// A new message.
    Message,
    /// A dialog reporting a failure.
    DialogError,
    /// A dialog reporting a warning.
    DialogWarning,
    /// A dialog reporting information.
    DialogInformation,
    /// A dialog asking a question.
    DialogQuestion,
    /// A long-running operation finished.
    Complete,
    /// The terminal bell.
    Bell,
    /// The session became ready.
    DesktopLogin,
    /// The session is ending.
    DesktopLogout,
    /// A device was plugged in.
    DeviceAdded,
    /// A device was removed.
    DeviceRemoved,
    /// The machine switched to battery power.
    PowerPlug,
    /// The machine switched to mains power.
    PowerUnplug,
    /// The battery is nearly empty.
    BatteryCaution,
    /// The battery is critically low.
    BatteryLow,
    /// A screenshot was taken.
    ScreenCapture,
    /// The trash was emptied.
    TrashEmpty,
    /// DELIMA-specific: text landed on the clipboard.
    DelimaClipboardCopy,
    /// DELIMA-specific: a window snapped to a tile.
    DelimaWindowSnap,
}

impl SoundEvent {
    /// Every event, in the order the theme ships them.
    pub const ALL: [Self; 21] = [
        Self::AudioVolumeChange,
        Self::MessageNewInstant,
        Self::Message,
        Self::DialogError,
        Self::DialogWarning,
        Self::DialogInformation,
        Self::DialogQuestion,
        Self::Complete,
        Self::Bell,
        Self::DesktopLogin,
        Self::DesktopLogout,
        Self::DeviceAdded,
        Self::DeviceRemoved,
        Self::PowerPlug,
        Self::PowerUnplug,
        Self::BatteryCaution,
        Self::BatteryLow,
        Self::ScreenCapture,
        Self::TrashEmpty,
        Self::DelimaClipboardCopy,
        Self::DelimaWindowSnap,
    ];

    /// File stem of the cue in the bundled theme.
    ///
    /// Standard events use their freedesktop sound-naming spec spelling; the
    /// two DELIMA-specific events keep the `cherry-` prefix the Sleepy Fox
    /// distribution ships.
    #[must_use]
    pub fn file_stem(self) -> &'static str {
        match self {
            Self::AudioVolumeChange => "audio-volume-change",
            Self::MessageNewInstant => "message-new-instant",
            Self::Message => "message",
            Self::DialogError => "dialog-error",
            Self::DialogWarning => "dialog-warning",
            Self::DialogInformation => "dialog-information",
            Self::DialogQuestion => "dialog-question",
            Self::Complete => "complete",
            Self::Bell => "bell",
            Self::DesktopLogin => "desktop-login",
            Self::DesktopLogout => "desktop-logout",
            Self::DeviceAdded => "device-added",
            Self::DeviceRemoved => "device-removed",
            Self::PowerPlug => "power-plug",
            Self::PowerUnplug => "power-unplug",
            Self::BatteryCaution => "battery-caution",
            Self::BatteryLow => "battery-low",
            Self::ScreenCapture => "screen-capture",
            Self::TrashEmpty => "trash-empty",
            Self::DelimaClipboardCopy => "cherry-clipboard-copy",
            Self::DelimaWindowSnap => "cherry-window-snap",
        }
    }

    /// Additional stems accepted for older DELIMA-prefixed asset trees.
    fn compatibility_stems(self) -> &'static [&'static str] {
        match self {
            Self::DelimaClipboardCopy => &["delima-clipboard-copy"],
            Self::DelimaWindowSnap => &["delima-window-snap"],
            _ => &[],
        }
    }

    /// Every stem this event may use, canonical first.
    fn candidate_stems(self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.file_stem())
            .chain(self.compatibility_stems().iter().copied())
    }

    /// File name the theme ships for this cue.
    #[must_use]
    pub fn file_name(self) -> String {
        format!("{}.ogg", self.file_stem())
    }

    /// Whether the cue is noise enough to need the debounce gate.
    ///
    /// Volume steps are the only cue that can fire dozens of times per second;
    /// notifications and clipboard copies are already user-paced.
    #[must_use]
    pub fn is_repeated(self) -> bool {
        matches!(self, Self::AudioVolumeChange)
    }

    /// Index into the debounce table; must match [`Self::ALL`].
    fn index(self) -> usize {
        match self {
            Self::AudioVolumeChange => 0,
            Self::MessageNewInstant => 1,
            Self::Message => 2,
            Self::DialogError => 3,
            Self::DialogWarning => 4,
            Self::DialogInformation => 5,
            Self::DialogQuestion => 6,
            Self::Complete => 7,
            Self::Bell => 8,
            Self::DesktopLogin => 9,
            Self::DesktopLogout => 10,
            Self::DeviceAdded => 11,
            Self::DeviceRemoved => 12,
            Self::PowerPlug => 13,
            Self::PowerUnplug => 14,
            Self::BatteryCaution => 15,
            Self::BatteryLow => 16,
            Self::ScreenCapture => 17,
            Self::TrashEmpty => 18,
            Self::DelimaClipboardCopy => 19,
            Self::DelimaWindowSnap => 20,
        }
    }
}

/// The cue a notification arrival plays.
///
/// Urgency decides the weight: a critical notification reports an error, while
/// a routine one is a message. A sender that ships the warning icon
/// (`dialog-warning`) gets the warning cue instead, which is how applications
/// mark "this needs a look" without escalating to critical.
#[must_use]
pub fn notification_event(urgency: crate::notifications::Urgency, icon: &str) -> SoundEvent {
    use crate::notifications::Urgency;
    match urgency {
        Urgency::Critical => SoundEvent::DialogError,
        Urgency::Normal | Urgency::Low => {
            let icon = icon.strip_suffix("-symbolic").unwrap_or(icon);
            if icon == "dialog-warning" {
                SoundEvent::DialogWarning
            } else {
                SoundEvent::MessageNewInstant
            }
        }
    }
}

/// Whether a `DELIMA_DISABLE_SOUNDS` value asks for silence.
#[must_use]
fn silenced(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true" | "yes" | "on"))
}

/// Whether cues are allowed at all in this process.
///
/// `DELIMA_DISABLE_SOUNDS=1` silences a live desktop; [`crate::mock`] and
/// [`TEST_MOCK_ENV`] keep unit tests and the verify harness from touching the
/// sound device.
#[must_use]
pub fn enabled() -> bool {
    enabled_with(
        mock(),
        std::env::var(TEST_MOCK_ENV).ok().as_deref(),
        std::env::var(DISABLE_ENV).ok().as_deref(),
    )
}

/// [`enabled`] with the environment passed in, so the guards are testable
/// without mutating the process environment.
#[must_use]
pub fn enabled_with(mocked: bool, test_mock: Option<&str>, disable: Option<&str>) -> bool {
    !mocked && test_mock != Some("1") && !silenced(disable)
}

/// `$XDG_DATA_HOME`, else `$HOME/.local/share`.
fn data_home() -> Option<PathBuf> {
    data_home_with(
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn data_home_with(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    xdg.filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".local/share")))
}

/// `$XDG_DATA_DIRS`, defaulting to the freedesktop pair.
fn data_dirs() -> Vec<PathBuf> {
    data_dirs_with(std::env::var_os("XDG_DATA_DIRS"))
}

fn data_dirs_with(value: Option<std::ffi::OsString>) -> Vec<PathBuf> {
    value
        .map(|dirs| {
            std::env::split_paths(&dirs)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect::<Vec<PathBuf>>()
        })
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| {
            vec![
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share"),
            ]
        })
}

/// `<dir>/stereo/<stem>.ogg` and `<dir>/<theme>/stereo/<stem>.ogg`.
fn theme_candidates(dir: &Path, theme: &str, file: &str) -> [PathBuf; 2] {
    [
        dir.join("stereo").join(file),
        dir.join(theme).join("stereo").join(file),
    ]
}

/// Every place a cue may live, in priority order.
#[must_use]
pub fn search_paths(theme: &str) -> Vec<PathBuf> {
    search_paths_with(
        theme,
        std::env::var_os(THEME_DIR_ENV).map(PathBuf::from),
        data_home(),
        &data_dirs(),
        dev_sounds_root().as_deref(),
    )
}

/// [`search_paths`] with the environment passed in.
///
/// The order is: the `DELIMA_SOUND_THEME_DIR` override, `$XDG_DATA_HOME`,
/// `$XDG_DATA_DIRS` (always including `/usr/share`), then the development
/// repository's `assets/sounds` tree when `dev_sounds` is supplied. Nothing
/// here touches the filesystem, so the order is unit-tested on plain values.
#[must_use]
pub fn search_paths_with(
    theme: &str,
    theme_dir: Option<PathBuf>,
    data_home: Option<PathBuf>,
    data_dirs: &[PathBuf],
    dev_sounds: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(dir) = theme_dir {
        roots.push(dir.clone());
        roots.push(dir.join(theme));
    }
    if let Some(home) = data_home {
        roots.push(home.join("sounds").join(theme));
    }
    for dir in data_dirs {
        roots.push(dir.join("sounds").join(theme));
    }
    // `/usr/share` is in the default `XDG_DATA_DIRS`, but a session that
    // overrides the variable must not lose the system theme.
    let system = PathBuf::from("/usr/share/sounds").join(theme);
    if !roots.contains(&system) {
        roots.push(system);
    }
    // Local, uninstalled runs: only appended when the development tree was
    // actually found, so an installed desktop never sees a stray path.
    if let Some(root) = dev_sounds {
        roots.push(root.join(theme));
    }
    roots
}

/// Normalizes a theme name, or `None` when it cannot be a path segment.
///
/// An empty value means "the bundled theme"; a name with a separator or a
/// relative-path component would walk out of the sound directories.
#[must_use]
fn theme_segment(theme: &str) -> Option<&str> {
    let theme = theme.trim();
    if theme.is_empty() {
        return Some(DEFAULT_THEME);
    }
    if theme.contains(['/', '\\']) || theme == "." || theme == ".." {
        return None;
    }
    Some(theme)
}

/// Resolves the `.ogg` file for `event` among `roots`, or `None`.
///
/// Pure apart from `is_file`, so the priority order is unit-tested with a
/// temporary tree.
#[must_use]
pub fn resolve_in(roots: &[PathBuf], theme: &str, event: SoundEvent) -> Option<PathBuf> {
    let theme = theme_segment(theme)?;
    roots.iter().find_map(|root| {
        event.candidate_stems().find_map(|stem| {
            let file = format!("{stem}.ogg");
            theme_candidates(root, theme, &file)
                .into_iter()
                .find(|candidate| candidate.is_file())
        })
    })
}

/// Resolves the `.ogg` file for `event`, or `None` when the theme lacks it.
///
/// Never panics and never invents a path: a missing theme is a silent desktop,
/// not an error.
#[must_use]
pub fn resolve(theme: &str, event: SoundEvent) -> Option<PathBuf> {
    let theme = theme_segment(theme)?;
    resolve_in(&search_paths(theme), theme, event)
}

/// The player binary to use, if any is installed.
#[must_use]
pub fn player() -> Option<&'static str> {
    const CANDIDATES: [&str; 3] = [
        "/usr/bin/pw-play",
        "/usr/bin/paplay",
        "/usr/bin/canberra-gtk-play",
    ];
    CANDIDATES
        .into_iter()
        .find(|candidate| Path::new(candidate).is_file())
}

/// Per-event rate limiter for repeated cues.
#[derive(Debug)]
pub struct Debouncer {
    last: [Option<Instant>; SoundEvent::ALL.len()],
}

impl Debouncer {
    /// An empty gate: the first call for every event passes.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last: [None; SoundEvent::ALL.len()],
        }
    }

    /// Whether `event` may play at `now`, recording the attempt when it may.
    pub fn allows(&mut self, event: SoundEvent, now: Instant) -> bool {
        let slot = &mut self.last[event.index()];
        if let Some(previous) = *slot
            && now.saturating_duration_since(previous) < DEBOUNCE
        {
            return false;
        }
        *slot = Some(now);
        true
    }
}

impl Default for Debouncer {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-wide gate.
static DEBOUNCER: LazyLock<Mutex<Debouncer>> = LazyLock::new(|| Mutex::new(Debouncer::new()));

/// Whether `event` may play now, recording the attempt when it may.
#[must_use]
pub fn debounce_allows(event: SoundEvent, now: Instant) -> bool {
    match DEBOUNCER.lock() {
        Ok(mut gate) => gate.allows(event, now),
        Err(poisoned) => poisoned.into_inner().allows(event, now),
    }
}

/// Builds the detached player command for `path`.
#[must_use]
pub fn play_command(program: &'static str, path: &Path) -> Command {
    let mut command = Command::new(program);
    if program == "/usr/bin/canberra-gtk-play" {
        // canberra takes the file through a flag; pw-play/paplay take a path.
        command.arg("--file").arg(path);
    } else {
        command.arg(path);
    }
    command
}

/// Plays `event` from `theme` without blocking the caller.
///
/// Returns whether a player was actually spawned. Every refusal (silenced
/// process, missing theme file, missing backend, debounce hit) is a quiet
/// `false` — a cue is never worth an error dialog or a stall.
pub fn play_event(theme: &str, event: SoundEvent) -> bool {
    play_event_if(enabled(), theme, event)
}

/// [`play_event`] with the silence decision passed in.
///
/// The seam exists so a unit test can prove that a silenced process never
/// resolves a path, never picks a backend and never spawns a player.
pub fn play_event_if(allowed: bool, theme: &str, event: SoundEvent) -> bool {
    if !allowed {
        return false;
    }
    let Some(path) = resolve(theme, event) else {
        return false;
    };
    let Some(program) = player() else {
        return false;
    };
    if !debounce_allows(event, Instant::now()) {
        return false;
    }
    spawn(program, &path)
}

/// Spawns the player detached with null stdio.
fn spawn(program: &'static str, path: &Path) -> bool {
    play_command(program, path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|mut child| {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        })
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique temporary directory, removed by the caller.
    fn temporary_root(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-sound-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp tree");
        path
    }

    #[test]
    fn every_event_maps_to_its_theme_file_name() {
        assert_eq!(SoundEvent::ALL.len(), 21);
        assert_eq!(
            SoundEvent::AudioVolumeChange.file_name(),
            "audio-volume-change.ogg"
        );
        assert_eq!(
            SoundEvent::MessageNewInstant.file_stem(),
            "message-new-instant"
        );
        assert_eq!(
            SoundEvent::DelimaClipboardCopy.file_name(),
            "cherry-clipboard-copy.ogg"
        );
        assert_eq!(
            SoundEvent::DelimaWindowSnap.file_name(),
            "cherry-window-snap.ogg"
        );
        // The DELIMA-specific event identifiers retain compatibility with
        // the `delima-` prefixed assets older trees shipped.
        assert_eq!(
            SoundEvent::DelimaClipboardCopy
                .compatibility_stems()
                .iter()
                .map(|stem| format!("{stem}.ogg"))
                .collect::<Vec<_>>(),
            vec!["delima-clipboard-copy.ogg"]
        );
        assert_eq!(
            SoundEvent::DelimaWindowSnap
                .compatibility_stems()
                .iter()
                .map(|stem| format!("{stem}.ogg"))
                .collect::<Vec<_>>(),
            vec!["delima-window-snap.ogg"]
        );
        assert!(SoundEvent::Bell.compatibility_stems().is_empty());
        // Stems are unique, so no two events share a file.
        let mut stems: Vec<_> = SoundEvent::ALL
            .iter()
            .map(|event| event.file_stem())
            .collect();
        stems.sort_unstable();
        let count = stems.len();
        stems.dedup();
        assert_eq!(stems.len(), count, "two events share a file name");
        // Every event has its own gate slot.
        for (index, event) in SoundEvent::ALL.iter().enumerate() {
            assert_eq!(event.index(), index);
        }
    }

    #[test]
    fn the_event_set_matches_the_shipped_theme() {
        let root = dev_sounds_root().expect("bundled assets/sounds/sleepy-fox must ship");
        for event in SoundEvent::ALL {
            let resolved = resolve_in(&[root.clone()], DEFAULT_THEME, event);
            assert!(
                resolved.as_ref().is_some_and(|path| path.is_file()),
                "the theme does not resolve {}",
                event.file_name()
            );
            assert_eq!(
                resolved.as_deref().and_then(Path::file_name),
                Some(std::ffi::OsStr::new(&event.file_name())),
                "the theme should resolve {}",
                event.file_name()
            );
        }
    }

    #[test]
    fn compatibility_names_resolve_without_masking_missing_assets() {
        let root = temporary_root("compat");
        let theme = root.join("sleepy-fox/stereo");
        std::fs::create_dir_all(&theme).expect("theme");
        std::fs::write(theme.join("cherry-clipboard-copy.ogg"), b"cue").expect("cue");
        let roots = vec![root.clone()];

        assert_eq!(
            resolve_in(&roots, DEFAULT_THEME, SoundEvent::DelimaClipboardCopy),
            Some(theme.join("cherry-clipboard-copy.ogg"))
        );
        // A sibling event never borrows another event's compatibility name.
        assert_eq!(
            resolve_in(&roots, DEFAULT_THEME, SoundEvent::DelimaWindowSnap),
            None
        );
        assert_eq!(
            resolve_in(&roots, DEFAULT_THEME, SoundEvent::DialogError),
            None
        );
        // Older `delima-` assets remain usable.
        std::fs::write(theme.join("delima-window-snap.ogg"), b"cue").expect("cue");
        assert_eq!(
            resolve_in(&roots, DEFAULT_THEME, SoundEvent::DelimaWindowSnap),
            Some(theme.join("delima-window-snap.ogg"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn installed_theme_roots_resolve_every_event() {
        let root = temporary_root("installed");
        let theme = root.join("sounds").join(DEFAULT_THEME);
        let stereo = theme.join("stereo");
        std::fs::create_dir_all(&stereo).expect("theme");
        for event in SoundEvent::ALL {
            std::fs::write(stereo.join(event.file_name()), b"cue").expect("cue");
        }
        for event in SoundEvent::ALL {
            assert_eq!(
                resolve_in(std::slice::from_ref(&theme), DEFAULT_THEME, event),
                Some(stereo.join(event.file_name()))
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn notification_urgency_picks_the_cue() {
        use crate::notifications::Urgency;
        assert_eq!(
            notification_event(Urgency::Critical, ""),
            SoundEvent::DialogError
        );
        assert_eq!(
            notification_event(Urgency::Normal, "dialog-information"),
            SoundEvent::MessageNewInstant
        );
        assert_eq!(
            notification_event(Urgency::Low, ""),
            SoundEvent::MessageNewInstant
        );
        // The warning icon is honoured with and without its symbolic suffix,
        // but only at routine urgency: critical already reports an error.
        assert_eq!(
            notification_event(Urgency::Normal, "dialog-warning"),
            SoundEvent::DialogWarning
        );
        assert_eq!(
            notification_event(Urgency::Normal, "dialog-warning-symbolic"),
            SoundEvent::DialogWarning
        );
        assert_eq!(
            notification_event(Urgency::Critical, "dialog-warning"),
            SoundEvent::DialogError
        );
    }

    #[test]
    fn the_override_then_the_xdg_paths_then_the_checkout() {
        let dev = PathBuf::from("/repo/assets/sounds");
        let paths = search_paths_with(
            "sleepy-fox",
            Some(PathBuf::from("/tmp/delima-sounds")),
            Some(PathBuf::from("/home/me/.local/share")),
            &[
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share"),
            ],
            Some(&dev),
        );
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/tmp/delima-sounds"),
                PathBuf::from("/tmp/delima-sounds/sleepy-fox"),
                PathBuf::from("/home/me/.local/share/sounds/sleepy-fox"),
                PathBuf::from("/usr/local/share/sounds/sleepy-fox"),
                PathBuf::from("/usr/share/sounds/sleepy-fox"),
                dev.join("sleepy-fox"),
            ],
            "the search order is: override, XDG data home, XDG data dirs, checkout"
        );
    }

    #[test]
    fn an_overridden_data_dirs_still_reaches_usr_share() {
        // A session that sets XDG_DATA_DIRS without `/usr/share` must still
        // find the system theme, exactly once.
        let dev = PathBuf::from("/repo/assets/sounds");
        let paths =
            search_paths_with("sleepy-fox", None, None, &[PathBuf::from("/opt/share")], Some(&dev));
        let system = PathBuf::from("/usr/share/sounds/sleepy-fox");
        assert!(paths.contains(&system));
        assert_eq!(paths.iter().filter(|path| **path == system).count(), 1);
        assert!(paths.contains(&PathBuf::from("/opt/share/sounds/sleepy-fox")));
        // The checkout is always the last fallback.
        assert_eq!(paths.last(), Some(&dev.join("sleepy-fox")));
    }

    #[test]
    fn the_xdg_defaults_apply_when_the_variables_are_unset() {
        assert_eq!(
            data_home_with(None, Some(PathBuf::from("/home/me"))),
            Some(PathBuf::from("/home/me/.local/share"))
        );
        assert_eq!(
            data_home_with(Some(PathBuf::from("/srv/data")), None),
            Some(PathBuf::from("/srv/data"))
        );
        // A relative XDG_DATA_HOME is invalid per the spec, so it is ignored.
        assert_eq!(
            data_home_with(
                Some(PathBuf::from("relative")),
                Some(PathBuf::from("/home/me"))
            ),
            Some(PathBuf::from("/home/me/.local/share"))
        );
        assert_eq!(
            data_dirs_with(None),
            vec![
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share")
            ]
        );
        // An empty value is treated as unset.
        assert_eq!(
            data_dirs_with(Some(std::ffi::OsString::from(""))),
            vec![
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share")
            ]
        );
    }

    #[test]
    fn resolution_prefers_the_first_root_that_has_the_cue() {
        let root = temporary_root("resolve");
        let override_dir = root.join("override");
        let home = root.join("home");
        std::fs::create_dir_all(override_dir.join("stereo")).expect("override");
        std::fs::create_dir_all(home.join("sounds/sleepy-fox/stereo")).expect("home");
        std::fs::write(override_dir.join("stereo/bell.ogg"), b"override").expect("cue");
        std::fs::write(home.join("sounds/sleepy-fox/stereo/bell.ogg"), b"home").expect("cue");
        let roots = vec![override_dir.clone(), home.join("sounds/sleepy-fox")];

        assert_eq!(
            resolve_in(&roots, "sleepy-fox", SoundEvent::Bell),
            Some(override_dir.join("stereo/bell.ogg")),
            "the override wins over the XDG home"
        );
        // A cue the theme lacks resolves to nothing instead of a guess.
        assert_eq!(
            resolve_in(&roots, "sleepy-fox", SoundEvent::DialogError),
            None
        );
        // The `<dir>/<theme>/stereo/...` form is accepted too.
        assert_eq!(
            resolve_in(&[override_dir.clone()], "sleepy-fox", SoundEvent::Bell),
            Some(override_dir.join("stereo/bell.ogg"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_theme_form_below_the_override_directory_is_found() {
        let root = temporary_root("theme-form");
        let theme = root.join("sleepy-fox/stereo");
        std::fs::create_dir_all(&theme).expect("theme");
        std::fs::write(theme.join("complete.ogg"), b"cue").expect("cue");

        assert_eq!(
            resolve_in(&[root.clone()], "sleepy-fox", SoundEvent::Complete),
            Some(theme.join("complete.ogg"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_blank_theme_falls_back_and_a_path_fragment_never_resolves() {
        let root = temporary_root("blank");
        let theme = root.join(DEFAULT_THEME).join("stereo");
        std::fs::create_dir_all(&theme).expect("theme");
        std::fs::write(theme.join("complete.ogg"), b"cue").expect("cue");

        // Whitespace means "the bundled theme", not an empty directory name.
        assert_eq!(theme_segment("   "), Some(DEFAULT_THEME));
        assert_eq!(
            resolve_in(&[root.clone()], "   ", SoundEvent::Complete),
            Some(theme.join("complete.ogg"))
        );
        // A theme name is one path segment: it cannot escape `sounds/`.
        assert_eq!(theme_segment("../etc"), None);
        assert_eq!(theme_segment("a/b"), None);
        assert_eq!(theme_segment(".."), None);
        assert_eq!(
            resolve_in(&[root.clone()], "../etc", SoundEvent::Bell),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_debounce_gate_lets_one_cue_through_per_window() {
        let mut gate = Debouncer::new();
        let event = SoundEvent::AudioVolumeChange;
        let start = Instant::now();
        assert!(gate.allows(event, start));
        assert!(!gate.allows(event, start));
        assert!(!gate.allows(event, start + DEBOUNCE - Duration::from_millis(1)));
        assert!(gate.allows(event, start + DEBOUNCE));
        // A different event is independent.
        assert!(gate.allows(SoundEvent::Bell, start));
        assert!(SoundEvent::AudioVolumeChange.is_repeated());
        assert!(!SoundEvent::DialogError.is_repeated());
        // The process-wide gate behaves the same way.
        let now = Instant::now();
        assert!(debounce_allows(SoundEvent::TrashEmpty, now));
        assert!(!debounce_allows(SoundEvent::TrashEmpty, now));
    }

    #[test]
    fn the_silence_guards_cover_every_spelling() {
        assert!(enabled_with(false, None, None));
        assert!(
            !enabled_with(true, None, None),
            "a mocked process is silent"
        );
        assert!(!enabled_with(false, Some("1"), None));
        assert!(enabled_with(false, Some("0"), None));
        for value in ["1", "true", "yes", "on"] {
            assert!(
                !enabled_with(false, None, Some(value)),
                "{value} must silence the desktop"
            );
        }
        for value in ["0", "false", "no", "off", ""] {
            assert!(
                enabled_with(false, None, Some(value)),
                "{value} is not a silence"
            );
        }
    }

    #[test]
    fn a_silenced_process_never_spawns_a_player() {
        // The gate is passed in, so this holds in every environment: a mocked
        // or disabled process refuses before resolving a path or a backend.
        assert!(!play_event_if(false, DEFAULT_THEME, SoundEvent::Complete));
        assert!(!play_event_if(false, "", SoundEvent::DialogInformation));
        // A theme that is not installed resolves to nothing, so no player is
        // spawned for it either — the same guard a fresh machine hits.
        assert!(!play_event_if(
            true,
            "delima-definitely-not-installed-theme",
            SoundEvent::Complete
        ));
    }

    #[test]
    fn the_player_command_matches_each_backend() {
        let path = Path::new("/tmp/cue.ogg");
        assert_eq!(
            play_command("/usr/bin/pw-play", path)
                .get_args()
                .collect::<Vec<_>>(),
            vec![std::ffi::OsStr::new("/tmp/cue.ogg")]
        );
        assert_eq!(
            play_command("/usr/bin/paplay", path)
                .get_args()
                .collect::<Vec<_>>(),
            vec![std::ffi::OsStr::new("/tmp/cue.ogg")]
        );
        // canberra takes the file through a flag.
        assert_eq!(
            play_command("/usr/bin/canberra-gtk-play", path)
                .get_args()
                .collect::<Vec<_>>(),
            vec![
                std::ffi::OsStr::new("--file"),
                std::ffi::OsStr::new("/tmp/cue.ogg")
            ]
        );
        // Only real, installed binaries are offered.
        if let Some(program) = player() {
            assert!(Path::new(program).is_file());
        }
    }
}
