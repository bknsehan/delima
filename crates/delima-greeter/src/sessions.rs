//! Desktop session discovery from `/usr/share/wayland-sessions` and
//! `/usr/share/xsessions`.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

/// Default Wayland sessions directory.
pub const WAYLAND_SESSIONS_DIR: &str = "/usr/share/wayland-sessions";

/// Default X11 sessions directory.
pub const XSESSIONS_DIR: &str = "/usr/share/xsessions";

/// Environment override for the Wayland sessions directory (used by tests).
pub const WAYLAND_SESSIONS_ENV: &str = "DELIMA_WAYLAND_SESSIONS_DIR";

/// Environment override for the X11 sessions directory (used by tests).
pub const XSESSIONS_ENV: &str = "DELIMA_XSESSIONS_DIR";

/// Display server kind for a session entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionKind {
    Wayland,
    X11,
}

impl SessionKind {
    /// Human label for the session kind.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Wayland => "Wayland",
            Self::X11 => "X11",
        }
    }
}

/// A launchable desktop session parsed from a `.desktop` file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionEntry {
    /// Filename such as `"delima.desktop"`.
    pub id: String,
    /// Raw `Name` from `[Desktop Entry]`.
    pub name: String,
    /// Display string shown in the greeter dropdown.
    pub display_name: String,
    /// Optional `Comment` description.
    pub comment: Option<String>,
    /// Parsed `Exec` argv.
    pub exec: Vec<String>,
    /// Wayland or X11.
    pub kind: SessionKind,
    /// Optional `DesktopNames` value (semicolon- or colon-separated).
    pub desktop_names: Option<String>,
}

impl SessionEntry {
    /// Builds environment variables (`KEY=VALUE`) for `greetd`'s `start_session`.
    #[must_use]
    pub fn start_env(&self) -> Vec<String> {
        let mut env = vec![match self.kind {
            SessionKind::Wayland => "XDG_SESSION_TYPE=wayland".to_string(),
            SessionKind::X11 => "XDG_SESSION_TYPE=x11".to_string(),
        }];
        if let Some(names) = self.desktop_names.as_deref() {
            let normalized = names.trim().replace(';', ":");
            let normalized = normalized.trim_matches(':');
            if !normalized.is_empty() {
                env.push(format!("XDG_CURRENT_DESKTOP={normalized}"));
            }
        }
        env
    }
}

/// Discovers desktop sessions on the system, respecting
/// `$DELIMA_WAYLAND_SESSIONS_DIR` and `$DELIMA_XSESSIONS_DIR`.
#[must_use]
pub fn discover_sessions() -> Vec<SessionEntry> {
    let wayland_override = std::env::var_os(WAYLAND_SESSIONS_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let x11_override = std::env::var_os(XSESSIONS_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let wayland_dir = wayland_override
        .as_deref()
        .unwrap_or_else(|| Path::new(WAYLAND_SESSIONS_DIR));
    // When a test overrides `DELIMA_WAYLAND_SESSIONS_DIR`, only scan X11
    // sessions if `DELIMA_XSESSIONS_DIR` was also explicitly provided.
    let x11_dir = if wayland_override.is_some() {
        x11_override.as_deref()
    } else {
        Some(
            x11_override
                .as_deref()
                .unwrap_or_else(|| Path::new(XSESSIONS_DIR)),
        )
    };

    discover_sessions_in(Some(wayland_dir), x11_dir)
}

/// Discovers sessions from explicit Wayland and X11 directories.
#[must_use]
pub fn discover_sessions_in(
    wayland_dir: Option<&Path>,
    x11_dir: Option<&Path>,
) -> Vec<SessionEntry> {
    let mut entries = Vec::new();
    if let Some(dir) = wayland_dir {
        scan_dir(dir, SessionKind::Wayland, &mut entries);
    }
    if let Some(dir) = x11_dir {
        scan_dir(dir, SessionKind::X11, &mut entries);
    }
    entries.sort_by(compare_sessions);
    entries
}

fn scan_dir(dir: &Path, kind: SessionKind, out: &mut Vec<SessionEntry>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("desktop") {
            continue;
        }
        let Some(id) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(parsed) = parse_desktop_entry(id, &content, kind, try_exec_exists) {
            out.push(parsed);
        }
    }
}

fn compare_sessions(a: &SessionEntry, b: &SessionEntry) -> Ordering {
    let a_delima = a.id.eq_ignore_ascii_case("delima.desktop");
    let b_delima = b.id.eq_ignore_ascii_case("delima.desktop");
    b_delima
        .cmp(&a_delima)
        .then_with(|| match (a.kind, b.kind) {
            (SessionKind::Wayland, SessionKind::X11) => Ordering::Less,
            (SessionKind::X11, SessionKind::Wayland) => Ordering::Greater,
            _ => Ordering::Equal,
        })
        .then_with(|| {
            a.display_name
                .to_ascii_lowercase()
                .cmp(&b.display_name.to_ascii_lowercase())
        })
        .then_with(|| a.id.cmp(&b.id))
}

/// Selects the index of `preferred` (matching `.desktop` id, stem, or `Name`),
/// falling back to `0`.
#[must_use]
pub fn pick_default_session(sessions: &[SessionEntry], preferred: Option<&str>) -> usize {
    let Some(preferred) = preferred.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    sessions
        .iter()
        .position(|session| {
            session.id.eq_ignore_ascii_case(preferred)
                || session
                    .id
                    .strip_suffix(".desktop")
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(preferred))
                || session.name.eq_ignore_ascii_case(preferred)
                || session.display_name.eq_ignore_ascii_case(preferred)
        })
        .unwrap_or(0)
}

/// Parses a single `.desktop` session entry, validating `TryExec` with
/// `check_try_exec`.
pub fn parse_desktop_entry(
    id: &str,
    text: &str,
    kind: SessionKind,
    check_try_exec: impl Fn(&str) -> bool,
) -> Option<SessionEntry> {
    let mut in_desktop_entry = false;
    let mut name: Option<String> = None;
    let mut comment: Option<String> = None;
    let mut exec_raw: Option<String> = None;
    let mut try_exec: Option<String> = None;
    let mut desktop_names: Option<String> = None;
    let mut entry_type: Option<String> = None;
    let mut no_display = false;
    let mut hidden = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Name" => {
                if !value.is_empty() {
                    name = Some(value.to_string());
                }
            }
            "Comment" => {
                if !value.is_empty() {
                    comment = Some(value.to_string());
                }
            }
            "Exec" => {
                if !value.is_empty() {
                    exec_raw = Some(value.to_string());
                }
            }
            "TryExec" => {
                if !value.is_empty() {
                    try_exec = Some(value.to_string());
                }
            }
            "DesktopNames" => {
                if !value.is_empty() {
                    desktop_names = Some(value.to_string());
                }
            }
            "Type" => entry_type = Some(value.to_string()),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if no_display || hidden {
        return None;
    }
    if let Some(entry_type) = entry_type.as_deref()
        && !entry_type.eq_ignore_ascii_case("Application")
    {
        return None;
    }
    if let Some(try_exec) = try_exec.as_deref()
        && !check_try_exec(try_exec)
    {
        return None;
    }

    let name = name?;
    let exec = parse_exec(&exec_raw?);
    if exec.is_empty() {
        return None;
    }

    let display_name = match kind {
        SessionKind::Wayland => name.clone(),
        SessionKind::X11 => format!("{name} [X11]"),
    };

    Some(SessionEntry {
        id: id.to_string(),
        name,
        display_name,
        comment,
        exec,
        kind,
        desktop_names,
    })
}

fn try_exec_exists(program: &str) -> bool {
    let path = Path::new(program);
    if program.contains('/') {
        return path.is_file();
    }
    delima_system::tool_available(program)
}

/// Splits a FreeDesktop `Exec` command string into argv, expanding quotes and
/// stripping `%f`/`%F`/`%u`/`%U`/`%i`/`%c`/`%k` field codes.
#[must_use]
pub fn parse_exec(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in exec.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            in_token = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            in_token = true;
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => current.push(ch),
            }
            in_token = true;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                in_token = true;
            }
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            ch if ch.is_whitespace() => {
                if in_token {
                    push_exec_arg(&mut args, &current);
                    current.clear();
                    in_token = false;
                }
            }
            _ => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if in_token {
        push_exec_arg(&mut args, &current);
    }
    args
}

fn push_exec_arg(args: &mut Vec<String>, token: &str) {
    if matches!(
        token,
        "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%i" | "%c" | "%k" | "%v" | "%m"
    ) {
        return;
    }
    args.push(token.replace("%%", "%"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "delima-greeter-sessions-{name}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_exec_with_quotes_and_field_codes() {
        assert_eq!(
            parse_exec(r#"delima-session --config "/tmp/my conf" --flag %U"#),
            vec!["delima-session", "--config", "/tmp/my conf", "--flag"]
        );
        assert_eq!(
            parse_exec("env 'FOO=bar baz' sway"),
            vec!["env", "FOO=bar baz", "sway"]
        );
    }

    #[test]
    fn filters_hidden_nodisplay_and_missing_tryexec() {
        let hidden = "[Desktop Entry]\nName=Hidden\nExec=foo\nHidden=true\n";
        assert!(parse_desktop_entry("a.desktop", hidden, SessionKind::Wayland, |_| true).is_none());

        let no_disp = "[Desktop Entry]\nName=NoDisp\nExec=foo\nNoDisplay=true\n";
        assert!(
            parse_desktop_entry("b.desktop", no_disp, SessionKind::Wayland, |_| true).is_none()
        );

        let missing_try = "[Desktop Entry]\nName=Bad\nExec=foo\nTryExec=missing-bin\n";
        assert!(
            parse_desktop_entry("c.desktop", missing_try, SessionKind::Wayland, |_| false)
                .is_none()
        );
    }

    #[test]
    fn delima_session_sorts_first_and_x11_is_tagged() {
        let wayland = scratch_dir("wayland");
        let x11 = scratch_dir("x11");

        fs::write(
            wayland.join("sway.desktop"),
            "[Desktop Entry]\nName=Sway\nExec=sway\nType=Application\n",
        )
        .unwrap();
        fs::write(
            wayland.join("delima.desktop"),
            "[Desktop Entry]\nName=DELIMA\nComment=DELIMA Desktop\nExec=delima-session\nType=Application\nDesktopNames=delima\n",
        )
        .unwrap();
        fs::write(
            x11.join("openbox.desktop"),
            "[Desktop Entry]\nName=Openbox\nExec=openbox-session\nType=Application\n",
        )
        .unwrap();

        let sessions = discover_sessions_in(Some(&wayland), Some(&x11));
        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions[0].id, "delima.desktop");
        assert_eq!(sessions[0].display_name, "DELIMA");
        assert_eq!(
            sessions[0].start_env(),
            vec!["XDG_SESSION_TYPE=wayland", "XDG_CURRENT_DESKTOP=delima"]
        );
        assert_eq!(sessions[1].display_name, "Sway");
        assert_eq!(sessions[2].display_name, "Openbox [X11]");
        assert_eq!(sessions[2].kind, SessionKind::X11);

        assert_eq!(pick_default_session(&sessions, Some("sway")), 1);
        assert_eq!(pick_default_session(&sessions, Some("Openbox [X11]")), 2);
        assert_eq!(pick_default_session(&sessions, Some("missing")), 0);

        let _ = fs::remove_dir_all(&wayland);
        let _ = fs::remove_dir_all(&x11);
    }
}
