//! `org.freedesktop.Notifications` protocol data, free of any D-Bus link.
//!
//! The shell owns the bus connection; everything that can be decided without
//! one lives here so the wire behaviour (capabilities, hint parsing, action
//! selection, the file-manager fallback) is unit-tested against plain values.

use crate::Command;

/// Bus name the daemon owns.
pub const BUS_NAME: &str = "org.freedesktop.Notifications";
/// Object path the interface is exported at.
pub const OBJECT_PATH: &str = "/org/freedesktop/Notifications";
/// The notification interface itself.
pub const INTERFACE: &str = "org.freedesktop.Notifications";

/// Interface used to ask a file manager to reveal a path.
pub const FILE_MANAGER_INTERFACE: &str = "org.freedesktop.FileManager1";
/// Object path of that interface.
pub const FILE_MANAGER_PATH: &str = "/org/freedesktop/FileManager1";

/// `CloseNotification` reason codes from the specification.
pub mod close_reason {
    /// The notification expired.
    pub const EXPIRED: u32 = 1;
    /// The user dismissed it.
    pub const DISMISSED: u32 = 2;
    /// `CloseNotification` was called.
    pub const CLOSED_BY_CALL: u32 = 3;
    /// Undefined / reserved.
    pub const UNDEFINED: u32 = 4;
}

/// Capabilities this server reports.
///
/// `persistence` is honest: the feed keeps notifications in the Side Panel after
/// the toast expires. `icon-static` covers the themed icons `app_icon` resolves.
pub const CAPABILITIES: [&str; 5] = [
    "body",
    "body-markup",
    "actions",
    "persistence",
    "icon-static",
];

/// `GetServerInformation` payload: `(name, vendor, version, spec_version)`.
pub const SERVER_INFORMATION: (&str, &str, &str, &str) =
    ("delima-shell", "DELIMA", env!("CARGO_PKG_VERSION"), "1.2");

/// Urgency a notification asks for, from the `urgency` hint.
///
/// The specification sends a byte (`0` low, `1` normal, `2` critical); the
/// shell turns it into a cue and a toast treatment.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Urgency {
    /// Background note, no user action expected.
    Low,
    /// Routine message.
    #[default]
    Normal,
    /// Something failed or needs attention now.
    Critical,
}

impl Urgency {
    /// Parses the `urgency` hint byte; anything unknown is routine.
    #[must_use]
    pub fn parse(value: u8) -> Self {
        match value {
            0 => Self::Low,
            2 => Self::Critical,
            _ => Self::Normal,
        }
    }
}

/// One `Notify` call, already unpacked from its `a{sv}` hints.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IncomingNotification {
    /// Human-readable name of the sending application.
    pub app_name: String,
    /// Id of the notification this one replaces, or 0.
    pub replaces_id: u32,
    /// Icon name or absolute path, possibly empty.
    pub app_icon: String,
    /// One-line summary.
    pub summary: String,
    /// Body text (may contain the markup `body-markup` advertises).
    pub body: String,
    /// `(key, label)` pairs, in the order the server should present them.
    pub actions: Vec<(String, String)>,
    /// `expire_timeout` in milliseconds; `-1` means "server decides".
    pub expire_timeout: i32,
    /// A local file path or `file://` URI the notification refers to.
    pub file: Option<String>,
    /// `desktop-entry` hint, when the sender named one.
    pub desktop_entry: Option<String>,
    /// `urgency` hint, routine when the sender named none.
    pub urgency: Urgency,
}

impl IncomingNotification {
    /// Auto-dismiss delay in milliseconds.
    ///
    /// The specification's `-1` means "let the server decide"; `0` means "never
    /// expire". A toast is transient, so a never-expire request still gets a
    /// bounded delay — the notification itself stays in the Side Panel.
    #[must_use]
    pub fn toast_timeout_ms(&self) -> u64 {
        const DEFAULT_MS: u64 = 5_000;
        const MIN_MS: u64 = 1_500;
        const MAX_MS: u64 = 15_000;
        match self.expire_timeout {
            0 => DEFAULT_MS,
            timeout if timeout < 0 => DEFAULT_MS,
            timeout => (timeout as u64).clamp(MIN_MS, MAX_MS),
        }
    }

    /// Whether the payload carries anything worth showing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.summary.trim().is_empty() && self.body.trim().is_empty()
    }

    /// The action key a click on the notification body should invoke.
    ///
    /// Clients send `("default", "")` for "activate this notification"; that
    /// key is never rendered as a button, so it is looked up separately.
    #[must_use]
    pub fn default_action(&self) -> Option<&str> {
        self.actions
            .iter()
            .find(|(key, _)| key == "default")
            .map(|(key, _)| key.as_str())
    }

    /// Actions to render as buttons: named keys only, `default` excluded.
    #[must_use]
    pub fn buttons(&self) -> Vec<(String, String)> {
        self.actions
            .iter()
            .filter(|(key, _)| !key.is_empty() && key != "default")
            .cloned()
            .collect()
    }
}

/// Turns the flat `as` action array into `(key, label)` pairs.
///
/// The specification sends `[key1, label1, key2, label2, …]`; an odd trailing
/// element is dropped rather than paired with an empty label.
#[must_use]
pub fn parse_actions(flat: &[String]) -> Vec<(String, String)> {
    flat.as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (pair[0].clone(), pair[1].clone()))
        .filter(|(key, _)| !key.is_empty())
        .collect()
}

/// The file a notification refers to, from its hints.
///
/// Clients disagree about where to put it: `x-delima-file` is this desktop's
/// own hint, `desktop-entry` names a `.desktop` id rather than a file (and is
/// therefore not a path), and many clients put a plain path or `file://` URI in
/// the body or the icon field. Only values that look like a path or a URI are
/// accepted, so a themed icon name never becomes a "file".
#[must_use]
pub fn file_from_hints(delima_file: Option<&str>, body: &str, icon: &str) -> Option<String> {
    delima_file
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| first_path_in(body))
        .or_else(|| {
            let icon = icon.trim();
            (icon.starts_with('/') || icon.starts_with("file://")).then(|| icon.to_string())
        })
}

/// First whitespace-separated token of `text` that looks like a path or URI.
fn first_path_in(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|token| token.trim_matches(|ch: char| ch == '"' || ch == '\'' || ch == ','))
        .find(|token| is_path_like(token))
        .map(str::to_string)
}

/// Whether `value` names a file rather than a themed icon.
#[must_use]
pub fn is_path_like(value: &str) -> bool {
    value.starts_with("file://") || value.starts_with('/') || value.starts_with("~/")
}

/// Strips the `file://` scheme, leaving a filesystem path.
#[must_use]
pub fn uri_to_path(uri: &str) -> String {
    let path = uri.strip_prefix("file://").unwrap_or(uri);
    // `file://host/path` is legal; the local host is the empty authority.
    let path = path.strip_prefix("localhost").unwrap_or(path);
    // Percent escapes are how a URI spells a space or a non-ASCII byte.
    percent_decode(path)
}

/// Decodes `%XX` escapes, leaving malformed sequences untouched.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The directory a file manager should reveal `path` in.
///
/// `ShowItems` wants the item; the `xdg-open` fallback wants the containing
/// directory, and a path that is already a directory opens as itself.
#[must_use]
pub fn parent_directory(path: &str) -> String {
    let path = std::path::Path::new(path);
    if path.is_dir() {
        return path.display().to_string();
    }
    match path.parent() {
        // A bare relative name lives in the current directory, not at `/`.
        Some(parent) if parent.as_os_str().is_empty() => ".".to_string(),
        Some(parent) => parent.display().to_string(),
        None => "/".to_string(),
    }
}

/// How "Open in File Manager" should be carried out.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileOpen {
    /// Call `org.freedesktop.FileManager1.ShowItems` on the session bus.
    ShowItems(String),
    /// Run a command instead (no file manager on the bus, or a fallback tool).
    Run(Command),
}

/// Picks how to reveal `path`, preferring the file-manager service.
///
/// `has_file_manager` is whether the bus currently owns
/// `org.freedesktop.FileManager1`; `delima_files` is whether the `delima-files`
/// binary resolves on `PATH`. With neither, `xdg-open` on the parent directory
/// is the portable answer.
#[must_use]
pub fn open_in_file_manager(path: &str, has_file_manager: bool, delima_files: bool) -> FileOpen {
    if has_file_manager {
        return FileOpen::ShowItems(path.to_string());
    }
    if delima_files {
        return FileOpen::Run(Command::new("delima-files", ["--select", path]));
    }
    FileOpen::Run(Command::new("xdg-open", [parent_directory(path)]))
}

/// Builds a `file://` URI for a local path.
///
/// Mirrors `delima_files::ops::file_uri`'s encoding rules without taking a
/// dependency on the file-manager crate: only characters RFC 3986 forbids are
/// percent-encoded, so spaces become `%20` and non-ASCII stays readable where
/// possible.
#[must_use]
pub fn file_uri(path: &str) -> String {
    let path = std::path::Path::new(path);
    let mut out = String::from("file://");
    for segment in path.to_string_lossy().split('/') {
        if segment.is_empty() {
            continue;
        }
        out.push('/');
        for byte in segment.bytes() {
            if byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'@' | b':' | b'=')
            {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    if path == std::path::Path::new("/") {
        out.push('/');
    }
    out
}

/// `ShowItems` arguments: one item, no startup id.
///
/// `org.freedesktop.FileManager1.ShowItems` takes URIs, not bare paths, so the
/// path is converted to a `file://` URI (and an already-URI input is normalised
/// first).
#[must_use]
pub fn show_items_arguments(path: &str) -> (Vec<String>, String) {
    let path = if path.starts_with("file://") {
        uri_to_path(path)
    } else {
        path.to_string()
    };
    (vec![file_uri(&path)], String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_and_server_information_are_the_advertised_ones() {
        assert!(CAPABILITIES.contains(&"body"));
        assert!(CAPABILITIES.contains(&"actions"));
        assert!(CAPABILITIES.contains(&"persistence"));
        assert_eq!(SERVER_INFORMATION.0, "delima-shell");
        assert_eq!(SERVER_INFORMATION.3, "1.2");
        // The version must be the crate's, not a hard-coded copy.
        assert_eq!(SERVER_INFORMATION.2, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn actions_pair_up_and_drop_a_dangling_key() {
        let flat: Vec<String> = ["open", "Open in File Manager", "view", "View"]
            .iter()
            .map(|value| (*value).to_string())
            .collect();
        assert_eq!(
            parse_actions(&flat),
            vec![
                ("open".to_string(), "Open in File Manager".to_string()),
                ("view".to_string(), "View".to_string()),
            ]
        );
        // An odd tail is dropped, not paired with an empty label.
        let odd: Vec<String> = ["open", "Open", "orphan"]
            .iter()
            .map(|value| (*value).to_string())
            .collect();
        assert_eq!(parse_actions(&odd).len(), 1);
        assert!(parse_actions(&[]).is_empty());
    }

    #[test]
    fn the_default_action_is_never_a_button() {
        let notification = IncomingNotification {
            summary: "Copied".into(),
            actions: vec![
                ("default".into(), String::new()),
                ("open".into(), "Open".into()),
            ],
            ..Default::default()
        };
        assert_eq!(notification.default_action(), Some("default"));
        assert_eq!(
            notification.buttons(),
            vec![("open".to_string(), "Open".to_string())]
        );
    }

    #[test]
    fn expire_timeout_is_bounded_for_a_transient_toast() {
        let with = |timeout: i32| IncomingNotification {
            expire_timeout: timeout,
            ..Default::default()
        };
        // `-1` means "server decides"; `0` means "never expire". A toast still
        // goes away, so both fall back to the default.
        assert_eq!(with(-1).toast_timeout_ms(), 5_000);
        assert_eq!(with(0).toast_timeout_ms(), 5_000);
        assert_eq!(with(3_000).toast_timeout_ms(), 3_000);
        // Absurd values are clamped instead of leaving a toast forever.
        assert_eq!(with(1).toast_timeout_ms(), 1_500);
        assert_eq!(with(600_000).toast_timeout_ms(), 15_000);
    }

    #[test]
    fn a_file_hint_wins_over_body_text() {
        assert_eq!(
            file_from_hints(Some("/home/user/report.pdf"), "ignored /tmp/other", ""),
            Some("/home/user/report.pdf".to_string())
        );
        // Many clients only put the path in the body.
        assert_eq!(
            file_from_hints(None, "Saved to /home/user/report.pdf", "dialog-information"),
            Some("/home/user/report.pdf".to_string())
        );
        // A themed icon name is not a file.
        assert_eq!(
            file_from_hints(None, "Done", "dialog-information-symbolic"),
            None
        );
        // An absolute icon path is.
        assert_eq!(
            file_from_hints(None, "Done", "/usr/share/pixmaps/app.png"),
            Some("/usr/share/pixmaps/app.png".to_string())
        );
    }

    #[test]
    fn a_desktop_entry_is_not_a_path() {
        // `desktop-entry` names an app id, so it must never be treated as the
        // file to reveal.
        let notification = IncomingNotification {
            desktop_entry: Some("org.gnome.Nautilus".into()),
            ..Default::default()
        };
        assert_eq!(notification.file, None);
        assert!(!is_path_like("org.gnome.Nautilus"));
    }

    #[test]
    fn file_uris_become_paths() {
        assert_eq!(uri_to_path("file:///home/user/a.txt"), "/home/user/a.txt");
        assert_eq!(
            uri_to_path("file://localhost/home/user/a.txt"),
            "/home/user/a.txt"
        );
        // A space is percent-encoded in a URI.
        assert_eq!(
            uri_to_path("file:///home/user/my%20file.txt"),
            "/home/user/my file.txt"
        );
        // Non-ASCII names survive as UTF-8.
        assert_eq!(uri_to_path("file:///tmp/caf%C3%A9.txt"), "/tmp/café.txt");
        // A malformed escape is left alone instead of corrupting the path.
        assert_eq!(uri_to_path("/tmp/100%zz"), "/tmp/100%zz");
        assert_eq!(uri_to_path("/plain/path"), "/plain/path");
    }

    #[test]
    fn a_file_manager_on_the_bus_wins() {
        assert_eq!(
            open_in_file_manager("/home/user/a.txt", true, true),
            FileOpen::ShowItems("/home/user/a.txt".to_string())
        );
        assert_eq!(
            open_in_file_manager("/home/user/a.txt", false, true),
            FileOpen::Run(Command::new(
                "delima-files",
                ["--select", "/home/user/a.txt"]
            ))
        );
        // Nothing installed: open the containing directory with the desktop's
        // own handler, which every session has.
        assert_eq!(
            open_in_file_manager("/home/user/a.txt", false, false),
            FileOpen::Run(Command::new("xdg-open", ["/home/user"]))
        );
    }

    #[test]
    fn a_parent_directory_is_what_xdg_open_wants() {
        assert_eq!(parent_directory("/home/user/a.txt"), "/home/user");
        assert_eq!(parent_directory("/a.txt"), "/");
        assert_eq!(parent_directory("relative.txt"), ".");
        // A directory opens as itself.
        let temp = std::env::temp_dir();
        assert_eq!(
            parent_directory(&temp.display().to_string()),
            temp.display().to_string()
        );
    }

    #[test]
    fn the_urgency_hint_byte_maps_to_three_levels() {
        assert_eq!(Urgency::parse(0), Urgency::Low);
        assert_eq!(Urgency::parse(1), Urgency::Normal);
        assert_eq!(Urgency::parse(2), Urgency::Critical);
        // Out-of-range bytes are routine rather than critical: a bad hint must
        // not turn every notification into an error.
        assert_eq!(Urgency::parse(3), Urgency::Normal);
        assert_eq!(Urgency::parse(255), Urgency::Normal);
        assert_eq!(IncomingNotification::default().urgency, Urgency::Normal);
    }

    #[test]
    fn an_empty_notification_is_recognised() {
        let blank = IncomingNotification {
            summary: "   ".into(),
            body: String::new(),
            ..Default::default()
        };
        assert!(blank.is_empty());
        let body_only = IncomingNotification {
            body: "Something happened".into(),
            ..Default::default()
        };
        assert!(!body_only.is_empty());
    }

    #[test]
    fn show_items_takes_the_item_as_a_file_uri() {
        let (items, startup) = show_items_arguments("/home/user/a.txt");
        assert_eq!(items, vec!["file:///home/user/a.txt".to_string()]);
        assert!(startup.is_empty());

        // Spaces and non-ASCII bytes follow the same encoding as
        // `delima_files::ops::file_uri`.
        let (items, _) = show_items_arguments("/tmp/with space/café.txt");
        assert_eq!(
            items,
            vec!["file:///tmp/with%20space/caf%C3%A9.txt".to_string()]
        );

        // An incoming file:// URI is not double-encoded.
        let (items, _) = show_items_arguments("file:///tmp/with%20space/a.txt");
        assert_eq!(items, vec!["file:///tmp/with%20space/a.txt".to_string()]);

        // The root path keeps its third slash.
        let (items, _) = show_items_arguments("/");
        assert_eq!(items, vec!["file:///".to_string()]);
    }
}
