//! `delima-settings`: the DELIMA control panel.
//!
//! The binary (`main.rs`) owns the GTK pages; this library holds the pure,
//! unit-tested logic behind them: the sysfs power probe, the wallpaper accent
//! extractor, the optional-page probes and the CLI page router.

pub mod about_probe;
pub mod accounts;
pub mod color;
pub mod default_apps;
pub mod external;
pub mod ipc;
pub mod overlay_config;
pub mod probe;

pub use accounts::{
    Account, AccountNotice, AccountType, AccountsSnapshot, AccountsSource, load_accounts,
};
pub use default_apps::{
    Category, DELIMA_ARCHIVE_DESKTOP, DELIMA_CALC_DESKTOP, DELIMA_CALENDAR_DESKTOP,
    DELIMA_DESKTOP_IDS, DELIMA_FILES_DESKTOP, DELIMA_MEDIA_DESKTOP, DELIMA_PAINT_DESKTOP,
    DELIMA_READER_DESKTOP, DELIMA_TERMINAL_DESKTOP, DELIMA_VIEWER_DESKTOP, DELIMA_WIN_DESKTOP,
    DefaultApps, DefaultAppsPaths,
};

pub use color::dominant_vibrant_color;
pub use delima_system::power::{
    BatteryInfo, POWER_SUPPLY_ROOT, PowerProfile, PowerSupply, probe_power_supply,
    probe_power_supply_with, write_charge_threshold,
};
pub use external::{follow_external_gtk, sync_external_gtk};
pub use probe::{
    Probe, WAYDROID_OVERRIDE, WIN_OVERRIDE, WaydroidStatus, WinRunners, probe_waydroid,
    probe_waydroid_in, probe_win, probe_win_in,
};

/// Pages the settings window can show, in sidebar order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Page {
    Wallpaper,
    Desktop,
    Mouse,
    Controller,
    Shortcuts,
    Privacy,

    /// Palette, chrome, panel size, accent and wallpaper.
    Appearance,
    /// Local human accounts and account type information.
    Accounts,
    /// Default applications and session file manager / terminal defaults.
    DefaultApps,
    /// Outputs, resolution, refresh rate, scale, layout and GPU capabilities.
    Display,
    /// Output/input devices, volume, mute and the output test cue.
    Audio,
    /// Interfaces, addresses and Wi-Fi networks.
    Network,
    /// Adapters, pairing, connections and nearby Bluetooth devices.
    Bluetooth,
    /// Keyboard layouts, compose key, IME, region/clock, mouse, touchpad and tablet.
    Input,
    /// Power profiles plus battery state and threshold when present.
    Power,
    /// Workspaces and keyboard shortcut reference.
    Workspaces,
    /// Native `greetd` login screen appearance and system integration.
    Greeter,
    /// Waydroid (only when installed).
    Waydroid,
    /// Wine / Proton `delima-win` (only when a runner is installed).
    Win,
    /// Operating system, DELIMA desktop and hardware details.
    About,
}

impl Page {
    /// Stable identifier used by `--page` and the stack.
    pub const ALL: [Self; 20] = [
        Self::Appearance,
        Self::Wallpaper,
        Self::Desktop,
        Self::Greeter,
        Self::Display,
        Self::Audio,
        Self::Network,
        Self::Bluetooth,
        Self::Power,
        Self::Mouse,
        Self::Controller,
        Self::Input,
        Self::Shortcuts,
        Self::Workspaces,
        Self::DefaultApps,
        Self::Win,
        Self::Waydroid,
        Self::Accounts,
        Self::Privacy,
        Self::About,
    ];
    /// Sidebar section this page belongs to.
    #[must_use]
    pub fn group(self) -> PageGroup {
        PageGroup::ALL
            .into_iter()
            .find(|g| g.pages().contains(&self))
            .expect("every page is grouped")
    }
    /// Search terms covering the page's key features.
    #[must_use]
    pub fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Wallpaper => &[
                "wallpaper",
                "background",
                "image",
                "playlist",
                "slideshow",
                "shuffle",
                "fill",
                "fit",
                "center",
                "stretch",
                "tile",
                "transition",
                "folder",
            ],
            Self::Desktop => &[
                "desktop",
                "icons",
                "size",
                "clock",
                "seconds",
                "panel",
                "reduce",
                "motion",
                "screenshots",
                "folder",
            ],
            Self::Mouse => &[
                "mouse", "pointer", "speed", "natural", "scroll", "touchpad", "tablet", "tap",
                "pen",
            ],
            Self::Controller => &[
                "controller",
                "gamepad",
                "joystick",
                "xbox",
                "playstation",
                "hori",
                "deadzone",
                "xinput",
                "osk",
                "keyboard",
                "mapping",
            ],
            Self::Shortcuts => &[
                "keyboard",
                "shortcuts",
                "shortcut",
                "binding",
                "hotkey",
                "keybind",
                "terminal",
                "launcher",
                "capture",
                "screen",
                "record",
                "close",
                "snap",
                "lock",
                "clipboard",
            ],
            Self::Privacy => &["privacy", "clipboard", "history", "clear", "limit"],
            Self::Appearance => &[
                "theme",
                "dark",
                "light",
                "glass",
                "accent",
                "animation",
                "sound",
                "gtk",
                "unity",
            ],
            Self::Accounts => &[
                "account",
                "accounts",
                "user",
                "users",
                "profile",
                "avatar",
                "administrator",
                "standard",
                "local",
            ],
            Self::DefaultApps => &[
                "default",
                "browser",
                "email",
                "files",
                "terminal",
                "viewer",
                "archive",
                "media",
                "applications",
                "mime",
                "handlers",
                "associations",
            ],
            Self::Display => &[
                "monitor",
                "resolution",
                "refresh",
                "scale",
                "fps",
                "overlay",
                "gpu",
                "performance",
            ],
            Self::Audio => &[
                "volume",
                "mute",
                "speaker",
                "headphones",
                "microphone",
                "output",
                "input",
                "sound",
                "pipewire",
                "pulseaudio",
                "wpctl",
                "pactl",
                "devices",
            ],
            Self::Network => &[
                "wifi",
                "wi-fi",
                "wireless",
                "ethernet",
                "interfaces",
                "ip",
                "address",
                "dns",
                "networkmanager",
                "nmcli",
                "connection",
                "scan",
            ],
            Self::Bluetooth => &[
                "bluetooth",
                "bt",
                "adapter",
                "dongle",
                "pair",
                "paired",
                "pairing",
                "scan",
                "discover",
                "device",
                "devices",
                "headset",
                "headphones",
                "mouse",
                "keyboard",
                "audio",
                "connection",
            ],
            Self::Input => &[
                "keyboard", "layout", "compose", "ime", "input", "language", "region", "clock",
                "locale",
            ],
            Self::Power => &[
                "power",
                "battery",
                "charge",
                "threshold",
                "profile",
                "balanced",
                "performance",
                "saver",
                "acpi",
                "sysfs",
            ],
            Self::Workspaces => &[
                "edge",
                "fullscreen",
                "initial",
                "count",
                "workspace",
                "workspaces",
                "shortcuts",
                "keyboard",
                "keybind",
                "bindings",
                "window",
                "navigation",
            ],
            Self::Greeter => &[
                "login", "screen", "greeter", "greetd", "lock", "session", "theme", "boot",
            ],
            Self::Waydroid => &[
                "waydroid",
                "android",
                "container",
                "apps",
                "mobile",
                "session",
            ],
            Self::Win => &[
                "windows",
                "wine",
                "proton",
                "exe",
                "runner",
                "compatibility",
                "delima-win",
                "steam",
            ],
            Self::About => &[
                "about", "system", "version", "delima", "de5", "distro", "kernel", "cpu", "gpu",
                "hardware", "memory", "ram", "specs",
            ],
        }
    }

    /// Whether `query` matches this page's title or keywords.
    ///
    /// Every whitespace-separated term must match the title or one keyword;
    /// an empty query matches everything.
    #[must_use]
    pub fn matches_query(self, query: &str) -> bool {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return true;
        }
        let title = self.title().to_ascii_lowercase();
        query.split_whitespace().all(|term| {
            title.contains(term)
                || self.id().contains(term)
                || self.keywords().iter().any(|keyword| keyword.contains(term))
        })
    }

    /// Stack/sidebar name.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Wallpaper => "wallpaper",
            Self::Desktop => "desktop",
            Self::Mouse => "mouse",
            Self::Controller => "controller",
            Self::Shortcuts => "shortcuts",
            Self::Privacy => "privacy",
            Self::Appearance => "appearance",
            Self::Accounts => "accounts",
            Self::DefaultApps => "apps",
            Self::Display => "display",
            Self::Audio => "audio",
            Self::Network => "network",
            Self::Bluetooth => "bluetooth",
            Self::Input => "input",
            Self::Power => "power",
            Self::Workspaces => "workspaces",
            Self::Greeter => "greeter",
            Self::Waydroid => "waydroid",
            Self::Win => "win",
            Self::About => "about",
        }
    }

    /// Stable catalog key backing [`Self::title`].
    #[must_use]
    pub fn title_key(self) -> &'static str {
        match self {
            Self::Wallpaper => "settings.page.wallpaper",
            Self::Desktop => "settings.page.desktop",
            Self::Mouse => "settings.page.mouse",
            Self::Controller => "settings.page.controller",
            Self::Shortcuts => "settings.page.shortcuts",
            Self::Privacy => "settings.page.privacy",
            Self::Appearance => "settings.page.appearance",
            Self::Accounts => "settings.page.accounts",
            Self::DefaultApps => "settings.page.default_apps",
            Self::Display => "settings.page.display",
            Self::Audio => "settings.page.audio",
            Self::Network => "settings.page.network",
            Self::Bluetooth => "settings.page.bluetooth",
            Self::Input => "settings.page.input",
            Self::Power => "settings.page.power",
            Self::Workspaces => "settings.page.workspaces",
            Self::Greeter => "settings.page.greeter",
            Self::Waydroid => "settings.page.waydroid",
            Self::Win => "settings.page.win",
            Self::About => "settings.page.about",
        }
    }

    /// Sidebar label, localised through the active Tupai catalog.
    ///
    /// The return type stays `&'static str` so existing callers keep compiling;
    /// `tupai::i18n::tr_static` interns each distinct translation once.
    #[must_use]
    pub fn title(self) -> &'static str {
        tupai::i18n::tr_static(self.title_key())
    }

    /// Sidebar icon name.
    #[must_use]
    pub fn icon(self) -> &'static str {
        match self {
            Self::Wallpaper => "preferences-desktop-wallpaper-symbolic",
            Self::Desktop => "view-grid-symbolic",
            Self::Mouse => "input-mouse-symbolic",
            Self::Controller => "input-gaming-symbolic",
            Self::Shortcuts => "input-keyboard-symbolic",
            Self::Privacy => "edit-paste-symbolic",
            Self::Appearance => "preferences-desktop-appearance-symbolic",
            Self::Accounts => "system-users-symbolic",
            Self::DefaultApps => "preferences-desktop-apps-symbolic",
            Self::Display => "video-display-symbolic",
            Self::Audio => "audio-speakers-symbolic",
            Self::Network => "network-wireless-signal-excellent-symbolic",
            Self::Bluetooth => "bluetooth-symbolic",
            Self::Input => "preferences-desktop-locale-symbolic",
            Self::Power => "power-profile-balanced-symbolic",
            Self::Workspaces => "view-grid-symbolic",
            Self::Greeter => "system-lock-screen-symbolic",
            Self::Waydroid => "phone-symbolic",
            Self::Win => "application-x-executable-symbolic",
            Self::About => "dialog-information-symbolic",
        }
    }

    /// Whether the page is offered at all on this machine.
    ///
    /// Waydroid and `delima-win` are conditional: without the underlying
    /// software their sidebar row and page do not exist.
    #[must_use]
    pub fn visible(self, waydroid: bool, win: bool) -> bool {
        match self {
            Self::Waydroid => waydroid,
            Self::Win => win,
            _ => true,
        }
    }

    /// Parses a `--page` value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        if value == "language & input" {
            return Some(Self::Input);
        }
        if value == "workspaces & shortcuts" {
            return Some(Self::Workspaces);
        }
        Self::ALL.into_iter().find(|page| {
            page.id() == value
                || page.title().eq_ignore_ascii_case(&value)
                || tupai::i18n::english(page.title_key())
                    .is_some_and(|title| title.eq_ignore_ascii_case(&value))
        })
    }

    /// Parses a `--page` value (alias of [`Page::parse`] for CLI callers).
    #[must_use]
    pub fn from_cli(value: &str) -> Option<Self> {
        Self::parse(value)
    }

    /// The pages available on this machine, in sidebar order.
    #[must_use]
    pub fn available(waydroid: bool, win: bool) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|page| page.visible(waydroid, win))
            .collect()
    }

    /// Available pages grouped in sidebar section order, skipping empty groups.
    #[must_use]
    pub fn grouped_available(waydroid: bool, win: bool) -> Vec<(PageGroup, Vec<Self>)> {
        PageGroup::ALL
            .into_iter()
            .filter_map(|group| {
                let pages: Vec<Self> = group
                    .pages()
                    .iter()
                    .copied()
                    .filter(|page| page.visible(waydroid, win))
                    .collect();
                (!pages.is_empty()).then_some((group, pages))
            })
            .collect()
    }
}

/// Sidebar section a [`Page`] belongs to.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum PageGroup {
    Personalization,
    Hardware,
    Navigation,
    Applications,
    Personal,
    System,
}
impl PageGroup {
    pub const ALL: [Self; 6] = [
        Self::Personalization,
        Self::Hardware,
        Self::Navigation,
        Self::Applications,
        Self::Personal,
        Self::System,
    ];
    /// Stable catalog key backing [`Self::title`].
    #[must_use]
    pub fn title_key(self) -> &'static str {
        match self {
            Self::Personalization => "settings.group.personalization",
            Self::Hardware => "settings.group.hardware",
            Self::Navigation => "settings.group.navigation",
            Self::Applications => "settings.group.applications",
            Self::Personal => "settings.group.personal",
            Self::System => "settings.group.system",
        }
    }

    /// Sidebar section label, localised through the active Tupai catalog.
    ///
    /// The return type stays `&'static str` so existing callers keep compiling;
    /// `tupai::i18n::tr_static` interns each distinct translation once.
    #[must_use]
    pub fn title(self) -> &'static str {
        tupai::i18n::tr_static(self.title_key())
    }

    pub fn pages(self) -> &'static [Page] {
        match self {
            Self::Personalization => &[
                Page::Appearance,
                Page::Wallpaper,
                Page::Desktop,
                Page::Greeter,
            ],
            Self::Hardware => &[
                Page::Display,
                Page::Audio,
                Page::Network,
                Page::Bluetooth,
                Page::Power,
            ],
            Self::Navigation => &[
                Page::Mouse,
                Page::Controller,
                Page::Input,
                Page::Shortcuts,
                Page::Workspaces,
            ],
            Self::Applications => &[Page::DefaultApps, Page::Win, Page::Waydroid],
            Self::Personal => &[Page::Accounts, Page::Privacy],
            Self::System => &[Page::About],
        }
    }
}
/// The page a `--page` request resolves to, falling back to Appearance.
///
/// A page hidden on this machine resolves to `None` so the caller opens the
/// default page instead of an empty one.
#[must_use]
pub fn resolve_page(requested: Option<&str>, waydroid: bool, win: bool) -> Page {
    requested
        .and_then(Page::parse)
        .filter(|page| page.visible(waydroid, win))
        .unwrap_or(Page::Appearance)
}

#[cfg(test)]
pub(crate) fn i18n_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn english_lock() -> std::sync::MutexGuard<'static, ()> {
        let guard = i18n_test_lock();
        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::english());
        guard
    }

    #[test]
    fn page_ids_are_unique_and_parse_both_ways() {
        let _guard = english_lock();
        let mut ids: Vec<&str> = Page::ALL.iter().map(|page| page.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), Page::ALL.len());
        for page in Page::ALL {
            assert_eq!(Page::parse(page.id()), Some(page));
            assert_eq!(Page::parse(page.title()), Some(page));
        }
        assert_eq!(Page::parse("nonsense"), None);
    }

    #[test]
    fn every_page_icon_is_a_symbolic_name() {
        for page in Page::ALL {
            let icon = page.icon();
            assert!(
                icon.ends_with("-symbolic"),
                "{page:?} icon {icon} is not symbolic"
            );
        }
        // `preferences-system-power-symbolic` is not shipped by Adwaita, so the
        // Power row fell back to a blank slot. This name is in Adwaita's
        // symbolic status set.
        assert_eq!(Page::Power.icon(), "power-profile-balanced-symbolic");
    }

    /// Check the icons shipped by this checkout, independent of the desktop
    /// theme or an older DELIMA installation on the build host.
    #[gtk::test]
    fn every_page_icon_resolves_in_the_icon_theme() {
        let theme = gtk::IconTheme::new();
        let icons = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/icons");
        theme.set_search_path(&[&icons]);
        theme.set_theme_name(Some("tupaicons"));
        for page in Page::ALL {
            assert!(
                theme.has_icon(page.icon()),
                "{page:?} icon {} is missing from the icon theme",
                page.icon()
            );
        }
    }

    #[test]
    fn conditional_pages_are_hidden_when_their_software_is_absent() {
        let without = Page::available(false, false);
        assert!(!without.contains(&Page::Waydroid));
        assert!(!without.contains(&Page::Win));
        assert_eq!(without.len(), 18);

        let with_all = Page::available(true, true);
        assert_eq!(with_all.len(), 20);
        assert_eq!(with_all.last(), Some(&Page::About));
        assert_eq!(with_all, Page::ALL);
    }
    #[test]
    fn display_and_input_route_directly_with_expected_metadata() {
        let _guard = english_lock();
        assert_eq!(resolve_page(Some("display"), false, false), Page::Display);
        assert_eq!(resolve_page(Some("Display"), false, false), Page::Display);
        assert_eq!(resolve_page(Some("input"), false, false), Page::Input);
        assert_eq!(
            resolve_page(Some("Language & Keyboard"), false, false),
            Page::Input
        );
        assert_eq!(Page::Display.id(), "display");
        assert_eq!(Page::Display.title(), "Display");
        assert_eq!(Page::Display.icon(), "video-display-symbolic");
        assert_eq!(Page::Input.id(), "input");
        assert_eq!(Page::Input.title(), "Language & Keyboard");
        assert_eq!(Page::Input.icon(), "preferences-desktop-locale-symbolic");
    }

    #[test]
    fn default_apps_page_routes_from_cli_and_metadata() {
        let _guard = english_lock();
        assert_eq!(Page::from_cli("apps"), Some(Page::DefaultApps));
        assert_eq!(Page::parse("Default Apps"), Some(Page::DefaultApps));
        assert_eq!(resolve_page(Some("apps"), false, false), Page::DefaultApps);
        assert_eq!(Page::DefaultApps.id(), "apps");
        assert_eq!(Page::DefaultApps.title(), "Default Apps");
        assert_eq!(
            Page::DefaultApps.icon(),
            "preferences-desktop-apps-symbolic"
        );
        assert!(Page::available(false, false).contains(&Page::DefaultApps));
    }

    #[test]
    fn audio_and_network_route_directly() {
        assert_eq!(resolve_page(Some("audio"), false, false), Page::Audio);
        assert_eq!(resolve_page(Some("network"), false, false), Page::Network);
        // Both exist unconditionally: a machine without `wpctl` or `nmcli`
        // still gets the page and its mock readout.
        assert!(Page::available(false, false).contains(&Page::Audio));
        assert!(Page::available(false, false).contains(&Page::Network));
    }

    #[test]
    fn audio_and_network_carry_their_own_icons_and_titles() {
        let _guard = english_lock();
        assert_eq!(Page::Audio.id(), "audio");
        assert_eq!(Page::Audio.title(), "Audio");
        assert_eq!(Page::Audio.icon(), "audio-speakers-symbolic");
        assert_eq!(Page::Network.id(), "network");
        assert_eq!(Page::Network.title(), "Network");
        assert_eq!(
            Page::Network.icon(),
            "network-wireless-signal-excellent-symbolic"
        );
    }

    #[test]
    fn bluetooth_page_routes_directly_with_expected_metadata() {
        let _guard = english_lock();
        assert_eq!(
            resolve_page(Some("bluetooth"), false, false),
            Page::Bluetooth
        );
        assert_eq!(
            resolve_page(Some("Bluetooth"), false, false),
            Page::Bluetooth
        );
        assert_eq!(Page::Bluetooth.id(), "bluetooth");
        assert_eq!(Page::Bluetooth.title(), "Bluetooth");
        assert_eq!(Page::Bluetooth.icon(), "bluetooth-symbolic");
        assert_eq!(Page::Bluetooth.group(), PageGroup::Hardware);
        assert!(Page::available(false, false).contains(&Page::Bluetooth));
        assert!(Page::Bluetooth.matches_query("headset"));
        assert!(Page::Bluetooth.matches_query("pair"));
        assert!(Page::Bluetooth.matches_query("dongle"));
    }

    #[test]
    fn accounts_page_routes_directly_with_expected_metadata() {
        let _guard = english_lock();
        assert_eq!(resolve_page(Some("accounts"), false, false), Page::Accounts);
        assert_eq!(resolve_page(Some("Accounts"), false, false), Page::Accounts);
        assert_eq!(Page::Accounts.id(), "accounts");
        assert_eq!(Page::Accounts.title(), "Accounts");
        assert_eq!(Page::Accounts.icon(), "system-users-symbolic");
        assert!(Page::available(false, false).contains(&Page::Accounts));
        assert!(Page::Accounts.matches_query("account"));
        assert!(Page::Accounts.matches_query("avatar"));
    }

    #[test]
    fn greeter_page_routes_directly_with_expected_metadata() {
        let _guard = english_lock();
        assert_eq!(resolve_page(Some("greeter"), false, false), Page::Greeter);
        assert_eq!(
            resolve_page(Some("Login Screen"), false, false),
            Page::Greeter
        );
        assert_eq!(Page::Greeter.id(), "greeter");
        assert_eq!(Page::Greeter.title(), "Login Screen");
        assert_eq!(Page::Greeter.icon(), "system-lock-screen-symbolic");
        assert!(Page::available(false, false).contains(&Page::Greeter));
    }

    #[test]
    fn requests_for_hidden_pages_fall_back_to_appearance() {
        assert_eq!(
            resolve_page(Some("waydroid"), false, false),
            Page::Appearance
        );
        assert_eq!(resolve_page(Some("win"), false, false), Page::Appearance);
        assert_eq!(resolve_page(Some("waydroid"), true, false), Page::Waydroid);
        assert_eq!(resolve_page(Some("power"), false, false), Page::Power);
        assert_eq!(resolve_page(None, true, true), Page::Appearance);
        assert_eq!(resolve_page(Some("bogus"), true, true), Page::Appearance);
    }

    #[test]
    fn pages_group_into_clean_sections_in_sidebar_order() {
        assert_eq!(Page::Workspaces.group(), PageGroup::Navigation);
        assert_eq!(Page::Accounts.group(), PageGroup::Personal);
        assert_eq!(Page::Wallpaper.group(), PageGroup::Personalization);
        // Every page appears exactly once across the groups.
        let mut grouped: Vec<Page> = PageGroup::ALL
            .into_iter()
            .flat_map(|group| group.pages().iter().copied())
            .collect();
        assert_eq!(grouped.len(), Page::ALL.len());
        grouped.sort_by_key(|page| page.id());
        let mut all: Vec<Page> = Page::ALL.to_vec();
        all.sort_by_key(|page| page.id());
        assert_eq!(grouped, all);

        for (w, x) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(
                Page::grouped_available(w, x)
                    .into_iter()
                    .flat_map(|g| g.1)
                    .collect::<Vec<_>>(),
                Page::available(w, x)
            );
        }
    }

    #[test]
    fn keywords_match_every_page_and_support_title_and_term_queries() {
        let _guard = english_lock();
        for page in Page::ALL {
            assert!(
                !page.keywords().is_empty(),
                "{page:?} must expose search keywords"
            );
            assert!(page.matches_query(""));
            assert!(page.matches_query("   "));
            assert!(page.matches_query(page.title()));
            assert!(page.matches_query(page.id()));
        }

        for term in [
            "monitor",
            "resolution",
            "refresh",
            "scale",
            "fps",
            "overlay",
            "gpu",
        ] {
            assert!(
                Page::Display.matches_query(term),
                "Display should match {term}"
            );
        }
        for term in ["theme", "dark", "glass", "accent", "unity"] {
            assert!(
                Page::Appearance.matches_query(term),
                "Appearance should match {term}"
            );
        }
        assert!(Page::Display.matches_query("FPS"));
        assert!(Page::Display.matches_query("fps overlay"));
        assert!(!Page::Display.matches_query("bluetooth"));
        assert!(Page::Network.matches_query("wifi"));
        assert!(Page::Network.matches_query("ethernet"));
        assert!(Page::Bluetooth.matches_query("bluetooth"));
        assert!(Page::Bluetooth.matches_query("headset"));
        assert!(Page::Audio.matches_query("volume"));
        assert!(Page::Input.matches_query("keyboard"));
        assert!(Page::Mouse.matches_query("touchpad"));
        assert!(Page::Power.matches_query("battery"));
        assert!(Page::Workspaces.matches_query("shortcut"));
        assert!(Page::Greeter.matches_query("login"));
        assert!(Page::Accounts.matches_query("account"));
        assert!(Page::DefaultApps.matches_query("browser"));
        assert!(Page::Waydroid.matches_query("android"));
        assert!(Page::Win.matches_query("wine"));
        assert_eq!(Page::About.id(), "about");
        assert_eq!(Page::About.title(), "About System");
        assert_eq!(Page::About.icon(), "dialog-information-symbolic");
        assert!(Page::About.visible(false, false));
        assert!(Page::About.matches_query("version"));
        assert!(Page::About.matches_query("kernel"));
        assert!(Page::About.matches_query("specs"));
        assert_eq!(
            Page::ALL
                .into_iter()
                .filter(|page| page.matches_query("fps"))
                .collect::<Vec<_>>(),
            vec![Page::Display]
        );
    }

    #[test]
    fn page_titles_follow_the_active_catalog_and_keep_cli_parsing() {
        let _guard = english_lock();
        let dirs = vec![
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..")
                .join("assets")
                .join("locale"),
        ];
        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::load_from_dirs("id", &dirs));
        assert_eq!(Page::Input.title(), "Bahasa & Keyboard");
        assert_eq!(Page::Display.title(), "Layar");
        assert_eq!(Page::parse("Language & Keyboard"), Some(Page::Input));
        assert_eq!(Page::parse("Bahasa & Keyboard"), Some(Page::Input));

        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::load_from_dirs("es", &dirs));
        assert_eq!(Page::Input.title(), "Idioma y teclado");
        assert_eq!(Page::Display.title(), "Pantalla");

        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::english());
        assert_eq!(Page::Input.title(), "Language & Keyboard");
    }

    fn catalog_keys(language: &str) -> std::collections::HashMap<String, String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("locale")
            .join(format!("{language}.cat"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        text.lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    return None;
                }
                let (key, value) = line.split_once('=')?;
                Some((key.trim().to_string(), value.trim().to_string()))
            })
            .collect()
    }

    #[test]
    fn every_page_and_group_title_key_exists_in_all_catalogs() {
        let catalogs: Vec<(&str, std::collections::HashMap<String, String>)> = ["en", "id", "es"]
            .into_iter()
            .map(|language| (language, catalog_keys(language)))
            .collect();
        let extra_keys = [
            "settings.window.title",
            "settings.window.subtitle",
            "settings.search_placeholder",
        ];
        for (language, catalog) in &catalogs {
            for page in Page::ALL {
                let key = page.title_key();
                assert!(
                    catalog.get(key).is_some_and(|value| !value.is_empty()),
                    "{language}:{key} is missing for {page:?}"
                );
            }
            for group in PageGroup::ALL {
                let key = group.title_key();
                assert!(
                    catalog.get(key).is_some_and(|value| !value.is_empty()),
                    "{language}:{key} is missing for {group:?}"
                );
            }
            for key in extra_keys {
                assert!(
                    catalog.get(key).is_some_and(|value| !value.is_empty()),
                    "{language}:{key} is missing"
                );
            }
        }

        let english = &catalogs[0].1;
        for (group, title) in [
            (PageGroup::Personalization, "Personalization"),
            (PageGroup::Hardware, "System"),
            (PageGroup::Navigation, "Input & Navigation"),
            (PageGroup::Applications, "Applications"),
            (PageGroup::Personal, "Personal"),
            (PageGroup::System, "About"),
        ] {
            assert_eq!(
                english.get(group.title_key()).map(String::as_str),
                Some(title),
                "English catalog must keep the current {group:?} heading"
            );
        }
    }

    #[test]
    fn group_titles_follow_the_active_catalog() {
        let _guard = english_lock();
        let dirs = vec![
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..")
                .join("assets")
                .join("locale"),
        ];

        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::load_from_dirs("id", &dirs));
        assert_eq!(PageGroup::Personalization.title(), "Personalisasi");
        assert_eq!(PageGroup::Hardware.title(), "Sistem");
        assert_eq!(PageGroup::Navigation.title(), "Input & Navigasi");
        assert_eq!(PageGroup::Applications.title(), "Aplikasi");
        assert_eq!(PageGroup::Personal.title(), "Pribadi");
        assert_eq!(PageGroup::System.title(), "Tentang");

        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::load_from_dirs("es", &dirs));
        assert_eq!(PageGroup::Personalization.title(), "Personalización");
        assert_eq!(PageGroup::Hardware.title(), "Sistema");
        assert_eq!(PageGroup::Navigation.title(), "Entrada y navegación");
        assert_eq!(PageGroup::Applications.title(), "Aplicaciones");
        assert_eq!(PageGroup::Personal.title(), "Personal");
        assert_eq!(PageGroup::System.title(), "Acerca de");

        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::english());
        assert_eq!(PageGroup::Personalization.title(), "Personalization");
        assert_eq!(PageGroup::Hardware.title(), "System");
        assert_eq!(PageGroup::Navigation.title(), "Input & Navigation");
        assert_eq!(PageGroup::Applications.title(), "Applications");
        assert_eq!(PageGroup::Personal.title(), "Personal");
        assert_eq!(PageGroup::System.title(), "About");
    }
}
