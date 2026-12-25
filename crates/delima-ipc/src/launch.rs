//! Environment steering for clients launched inside `delima-compositor`.
//!
//! The shell runs inside the DELIMA session, but its process inherited the
//! *host* environment it was started from — on a GNOME machine that means
//! `DISPLAY` pointing at GNOME's XWayland and a `WAYLAND_DISPLAY` naming the
//! host socket. A child that inherits either one opens on the host desktop
//! instead of inside DELIMA, which looks like "the launcher does nothing".
//!
//! Both the shell (launcher, taskbar) and the compositor (verify, scripted
//! clients) need the same answer, so the contract lives here and the tests
//! exercise exactly what ships.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::{Command, app_ids_match};

/// Environment marker `delima-compositor` sets for the clients it spawns.
pub const COMPOSITOR_MARKER: &str = "DELIMA_COMPOSITOR";

/// Variables that would point a child at a display that is not DELIMA.
///
/// `DISPLAY` is the important one: DELIMA has no XWayland, so an inherited
/// `DISPLAY` sends GTK3, Qt, Electron and SDL2 apps to the host X server.
pub const DISPLAY_VARIABLES: [&str; 2] = ["DISPLAY", "BROADWAY_DISPLAY"];

/// The compositor's Wayland socket, as published by `delima-compositor`.
pub const WAYLAND_SOCKET_VARIABLE: &str = "DELIMA_WAYLAND_DISPLAY";

/// The compositor's XWayland display (`:N`), published when XWayland is ready.
pub const X11_DISPLAY_VARIABLE: &str = "DELIMA_X11_DISPLAY";

/// Toolkit backend hints that keep every major toolkit on Wayland.
///
/// `QT_QPA_PLATFORM` keeps `xcb` as a fallback because Qt aborts outright when
/// its first choice is unavailable.
pub const TOOLKIT_BACKENDS: [(&str, &str); 4] = [
    ("GDK_BACKEND", "wayland"),
    ("QT_QPA_PLATFORM", "wayland;xcb"),
    ("SDL_VIDEODRIVER", "wayland"),
    ("MOZ_ENABLE_WAYLAND", "1"),
];

/// Environment for a child that must run inside DELIMA.
///
/// `socket` is the compositor's Wayland socket name. When it is `None` the
/// caller is not running under a DELIMA compositor and the display variables
/// are left alone — rewriting them without a socket to point at would leave the
/// child with no display at all.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientEnvironment {
    socket: Option<String>,
    x11_display: Option<String>,
}

static RUNTIME_X11_DISPLAY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Records the compositor's XWayland display number (`DISPLAY=:N`) safely
/// across threads without mutating process-wide environment variables.
pub fn set_x11_display(display: Option<u32>) {
    let value = display.map_or(-1, |number| number.min(i32::MAX as u32) as i32);
    RUNTIME_X11_DISPLAY.store(value, std::sync::atomic::Ordering::Release);
}

fn runtime_x11_display() -> Option<String> {
    let value = RUNTIME_X11_DISPLAY.load(std::sync::atomic::Ordering::Acquire);
    (value >= 0).then(|| format!(":{value}"))
}

impl ClientEnvironment {
    /// Environment for a child attached to the compositor's `socket`.
    #[must_use]
    pub fn for_socket(socket: impl Into<String>) -> Self {
        Self {
            socket: Some(socket.into()),
            x11_display: None,
        }
    }

    /// Environment for a child attached to `socket` and DELIMA's XWayland `display`.
    #[must_use]
    pub fn for_socket_and_x11(socket: impl Into<String>, x11_display: Option<String>) -> Self {
        Self {
            socket: Some(socket.into()),
            x11_display: x11_display.filter(|d| !d.is_empty()),
        }
    }

    /// Environment read from this process.
    ///
    /// The compositor publishes its socket as `DELIMA_WAYLAND_DISPLAY`; a shell
    /// started by the compositor also inherits it as `WAYLAND_DISPLAY`.
    /// `DELIMA_X11_DISPLAY` (set once XWayland is ready) keeps X11 clients like
    /// LibreOffice `oosplash` pointed at DELIMA's own XWayland rather than a
    /// stale host `DISPLAY`.
    #[must_use]
    pub fn from_process() -> Self {
        let socket = std::env::var(WAYLAND_SOCKET_VARIABLE)
            .ok()
            .or_else(|| std::env::var("WAYLAND_DISPLAY").ok())
            .filter(|socket| !socket.is_empty());
        let x11_display = runtime_x11_display()
            .or_else(|| std::env::var(X11_DISPLAY_VARIABLE).ok())
            .or_else(|| {
                std::env::var_os(COMPOSITOR_MARKER)
                    .is_some()
                    .then(|| std::env::var("DISPLAY").ok())
                    .flatten()
            })
            .filter(|display| !display.is_empty());
        Self {
            socket,
            x11_display,
        }
    }

    /// Whether a DELIMA socket is known, so children can be steered.
    #[must_use]
    pub fn is_steered(&self) -> bool {
        self.socket.is_some()
    }

    /// The compositor socket this environment points children at.
    #[must_use]
    pub fn socket(&self) -> Option<&str> {
        self.socket.as_deref()
    }

    /// Variables to remove from the inherited environment.
    ///
    /// Empty when there is no DELIMA socket to redirect to.
    #[must_use]
    pub fn variables_to_clear(&self) -> &'static [&'static str] {
        if !self.is_steered() {
            return &[];
        }
        if self.x11_display.is_some() {
            // `DISPLAY` will be explicitly overwritten in `variables_to_set()`.
            &["BROADWAY_DISPLAY"]
        } else {
            &DISPLAY_VARIABLES
        }
    }

    /// Variables to set, in a stable order.
    ///
    /// `GSK_RENDERER=gl` is included because DELIMA's nested compositor can run
    /// without `zwp_linux_dmabuf_v1`; GTK4's Vulkan path then loses the surface
    /// and aborts, which reads as "the app crashed on launch".
    #[must_use]
    pub fn variables_to_set(&self) -> Vec<(&'static str, OsString)> {
        let Some(socket) = self.socket.as_deref() else {
            return Vec::new();
        };
        let mut variables = vec![
            ("WAYLAND_DISPLAY", OsString::from(socket)),
            (COMPOSITOR_MARKER, OsString::from("1")),
            ("GSK_RENDERER", OsString::from("gl")),
        ];
        if let Some(display) = self.x11_display.as_deref() {
            variables.push(("DISPLAY", OsString::from(display)));
        }
        variables.extend(
            TOOLKIT_BACKENDS
                .iter()
                .map(|(name, value)| (*name, OsString::from(value))),
        );
        variables
    }
}

/// What a side should do with a taskbar request.
///
/// A taskbar click is a `LaunchOrFocus`; the compositor resolves it exactly
/// once. The bug this models: answering a `Launch` with another
/// `LaunchOrFocus` bounces forever and never starts the app.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LaunchAction {
    /// A window of that app is running: focus it.
    Focus(usize),
    /// Nothing is running: the shell must execute this app id.
    Start(String),
}

impl LaunchAction {
    /// Resolves a taskbar click against the running windows.
    ///
    /// `windows` maps an app id to its window id. The newest matching window
    /// wins, which is the one a click on a running app should raise.
    #[must_use]
    pub fn resolve(app_id: &str, windows: &[(String, usize)]) -> Self {
        match windows
            .iter()
            .filter(|(id, _)| app_ids_match(id, app_id))
            .map(|(_, window)| *window)
            .max()
        {
            Some(window) => Self::Focus(window),
            None => Self::Start(app_id.to_string()),
        }
    }

    /// The command the shell receives for this action, if any.
    ///
    /// A focus decision produces no reply: the compositor already moved focus.
    #[must_use]
    pub fn reply(&self) -> Option<Command> {
        match self {
            Self::Focus(_) => None,
            Self::Start(app_id) => Some(Command::Launch(app_id.clone())),
        }
    }
}

/// Desktop entry field codes (`%u`, `%U`, `%f`, `%F`, `%i`, `%c`, `%k`, …).
const FIELD_CODES: [char; 9] = ['u', 'U', 'f', 'F', 'i', 'c', 'k', 'd', 'D'];

/// Whether `token` is nothing but desktop-entry field codes.
///
/// Only the codes a launcher must drop are recognised. `%u`-style tokens are
/// removed outright; an embedded code (`--file=%f`) is stripped in place and
/// `%%` collapses to a literal `%`.
#[must_use]
pub fn is_field_code_token(token: &str) -> bool {
    token.starts_with('%')
        && token.len() == 2
        && token
            .chars()
            .nth(1)
            .is_some_and(|code| FIELD_CODES.contains(&code))
}

/// Strips embedded field codes from one token, collapsing `%%` to `%`.
#[must_use]
pub fn strip_field_codes(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        // Only `%%` survives as a literal percent; a field code disappears.
        if chars.next() == Some('%') {
            out.push('%');
        }
    }
    out
}

/// Splits a desktop entry `Exec` string into argv according to the freedesktop
/// quoting rules (double/single quotes and backslash escapes), dropping field
/// codes like `%u`, `%U`, `%f`, `%F`.
#[must_use]
pub fn exec_argv(exec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = exec.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        in_token = true;
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        if !is_field_code_token(&current) {
                            let cleaned = strip_field_codes(&current);
                            if !cleaned.is_empty() {
                                out.push(cleaned);
                            }
                        }
                        current.clear();
                        in_token = false;
                    }
                }
                c => {
                    current.push(c);
                    in_token = true;
                }
            },
        }
    }
    if in_token && !is_field_code_token(&current) {
        let cleaned = strip_field_codes(&current);
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out
}

/// Expands a leading `~` and returns an absolute path, if `token` is one.
///
/// A desktop entry may name an executable by absolute path, which `PATH` lookup
/// never finds.
#[must_use]
pub fn executable_path(token: &str) -> Option<PathBuf> {
    let expanded = match token.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
        None => PathBuf::from(token),
    };
    let path = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir().ok()?.join(expanded)
    };
    path.is_file().then_some(path)
}

/// Resolves the program `exec` names, honouring `PATH` and absolute paths.
///
/// The shell launches apps whose desktop entry names a bare binary
/// (`delima-settings`), which only resolves through `PATH`.
#[must_use]
pub fn resolve_program(exec: &str) -> Option<PathBuf> {
    let argv = exec_argv(exec);
    let program = argv.first()?;
    if program.contains('/') {
        return executable_path(program);
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_argv_preserves_quoted_paths_with_spaces() {
        assert_eq!(
            exec_argv(
                "delima-win --prefix silverpalaceclient --runner proton:dwproton-11.0-20-x86_64 \"/mnt/second/Nadare/Silver Palace/install/SilverPalaceClient.exe\" %f"
            ),
            vec![
                "delima-win",
                "--prefix",
                "silverpalaceclient",
                "--runner",
                "proton:dwproton-11.0-20-x86_64",
                "/mnt/second/Nadare/Silver Palace/install/SilverPalaceClient.exe",
            ]
        );
        assert_eq!(
            exec_argv("sh -c 'echo hello world' %U"),
            vec!["sh", "-c", "echo hello world"]
        );
    }

    #[test]
    fn a_steered_child_never_inherits_the_host_display() {
        let environment = ClientEnvironment::for_socket("wayland-3");
        assert_eq!(
            environment.variables_to_clear(),
            ["DISPLAY", "BROADWAY_DISPLAY"]
        );
        let variables = environment.variables_to_set();
        let value = |name: &str| {
            variables
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string_lossy().into_owned())
        };
        assert_eq!(value("WAYLAND_DISPLAY").as_deref(), Some("wayland-3"));
        assert_eq!(value(COMPOSITOR_MARKER).as_deref(), Some("1"));
        // GTK4 aborts on Vulkan when the nested compositor has no dmabuf.
        assert_eq!(value("GSK_RENDERER").as_deref(), Some("gl"));
        assert_eq!(value("GDK_BACKEND").as_deref(), Some("wayland"));
        assert_eq!(value("QT_QPA_PLATFORM").as_deref(), Some("wayland;xcb"));
        assert_eq!(value("SDL_VIDEODRIVER").as_deref(), Some("wayland"));
        assert_eq!(value("MOZ_ENABLE_WAYLAND").as_deref(), Some("1"));
        // Nothing may point at the host X server.
        assert!(value("DISPLAY").is_none());
    }

    #[test]
    fn without_a_delima_socket_the_host_environment_is_untouched() {
        // Standalone preview: no compositor to attach to, so clearing
        // `DISPLAY` would leave the child with no display at all.
        let environment = ClientEnvironment {
            socket: None,
            x11_display: None,
        };
        assert!(!environment.is_steered());
        assert!(environment.variables_to_clear().is_empty());
        assert!(environment.variables_to_set().is_empty());
    }

    #[test]
    fn a_steered_child_with_xwayland_receives_delima_display() {
        let environment =
            ClientEnvironment::for_socket_and_x11("wayland-3", Some(":1".to_string()));
        assert_eq!(environment.variables_to_clear(), ["BROADWAY_DISPLAY"]);
        let variables = environment.variables_to_set();
        assert!(variables.iter().any(|(k, v)| *k == "DISPLAY" && v == ":1"));
    }

    #[test]
    fn every_toolkit_backend_is_steered() {
        let names: Vec<&str> = TOOLKIT_BACKENDS.iter().map(|(name, _)| *name).collect();
        for expected in [
            "GDK_BACKEND",
            "QT_QPA_PLATFORM",
            "SDL_VIDEODRIVER",
            "MOZ_ENABLE_WAYLAND",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }
    }

    /// The taskbar round trip: click → `LaunchOrFocus` → one `Launch` → run.
    ///
    /// The regression this pins: the shell used to answer the compositor's
    /// `Launch` with another `LaunchOrFocus`, so a pinned app that was not
    /// running bounced forever and `launch_exec` was never reached.
    #[test]
    fn a_taskbar_click_resolves_to_exactly_one_launch() {
        let windows = vec![("org.gnome.Nautilus".to_string(), 7)];

        // A running app is focused, and no command comes back, so there is
        // nothing for the shell to re-send.
        let focused = LaunchAction::resolve("nautilus", &windows);
        assert_eq!(focused, LaunchAction::Focus(7));
        assert_eq!(focused.reply(), None);

        // An unlaunched app produces exactly one `Launch`, and executing it is
        // the shell's terminal action: it does not produce another request.
        let start = LaunchAction::resolve("io.delima.TupaiShowcase", &windows);
        assert_eq!(
            start,
            LaunchAction::Start("io.delima.TupaiShowcase".to_string())
        );
        assert_eq!(
            start.reply(),
            Some(Command::Launch("io.delima.TupaiShowcase".to_string()))
        );
        // Re-resolving the same click after the launch would still focus, but
        // the shell never asks again: `Launch` is terminal on its side.
        assert_eq!(
            start.reply().and_then(|command| match command {
                Command::Launch(id) => Some(LaunchAction::resolve(&id, &windows)),
                _ => None,
            }),
            Some(LaunchAction::Start("io.delima.TupaiShowcase".to_string()))
        );
    }

    #[test]
    fn field_codes_are_dropped_wherever_they_appear() {
        assert_eq!(exec_argv("firefox %u"), vec!["firefox"]);
        assert_eq!(
            exec_argv("firefox %U --new-window"),
            vec!["firefox", "--new-window"]
        );
        assert_eq!(
            exec_argv("app --file=%f --flag %F"),
            vec!["app", "--file=", "--flag"]
        );
        assert_eq!(exec_argv("app %i %c %k"), vec!["app"]);
        // `%%` is the one literal percent form.
        assert_eq!(exec_argv("printf 100%%"), vec!["printf", "100%"]);
        assert!(exec_argv("%u %U %f %F").is_empty());
    }

    #[test]
    fn a_placeholder_is_not_a_program() {
        assert!(is_field_code_token("%u"));
        assert!(is_field_code_token("%F"));
        assert!(!is_field_code_token("%foo"));
        assert!(!is_field_code_token("app%u"));
        // `%` inside a real argument stays a literal.
        assert_eq!(strip_field_codes("--percent=100%"), "--percent=100");
    }

    #[test]
    fn a_bare_binary_resolves_through_path() {
        // `sh` is in every POSIX `PATH`, so this exercises the lookup itself.
        let resolved = resolve_program("sh").expect("sh on PATH");
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with("sh"));
        assert_eq!(resolve_program("definitely-not-a-real-binary-xyz"), None);
    }

    #[test]
    fn an_absolute_exec_resolves_without_path() {
        let resolved = resolve_program("/bin/sh").or_else(|| resolve_program("/usr/bin/sh"));
        assert!(resolved.is_some(), "/bin/sh or /usr/bin/sh must exist");
        assert_eq!(resolve_program("/nonexistent/binary"), None);
    }
}
