//! User `.desktop` overrides: the Edit Applications pane's backend.
//!
//! A "Save" writes a user entry into `$XDG_DATA_HOME/applications/<id>.desktop`,
//! which standard discovery already prefers over the system copy. "Reset
//! Override" deletes that user file so the system entry comes back; "Delete"
//! is the same operation for purely custom (user-only) entries.

use std::path::{Path, PathBuf};

use crate::desktop_apps::{DesktopApp, DesktopEntry};

/// The user's applications directory (`$XDG_DATA_HOME/applications`).
#[must_use]
pub fn user_applications_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|root| root.join("applications"))
        .unwrap_or_else(|| PathBuf::from("applications"))
}

/// Whether a user override file exists for `id` in `dir`.
#[must_use]
pub fn has_override_in(dir: &Path, id: &str) -> bool {
    dir.join(format!("{id}.desktop")).is_file()
}

/// Whether `id` only exists as a user file (a custom app), so "Delete" makes
/// sense for it.
#[must_use]
pub fn is_custom_only(dir: &Path, id: &str, system_ids: &[String]) -> bool {
    has_override_in(dir, id) && !system_ids.iter().any(|existing| existing == id)
}

/// Sanitizes a display name into a desktop ID stem: letters, digits, `-` and
/// `.`, everything else collapsed to `-`, no leading or trailing separators.
#[must_use]
pub fn sanitize_desktop_id(name: &str) -> String {
    let mut out = String::new();
    for character in name.chars() {
        if character.is_ascii_alphanumeric() || character == '-' || character == '.' {
            out.push(character);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(['-', '.']).to_string();
    if trimmed.is_empty() {
        "custom-app".to_string()
    } else {
        trimmed
    }
}

/// An app edited in the form, before serialization.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AppDraft {
    pub name: String,
    pub exec: String,
    pub icon: String,
    pub categories: String,
    pub terminal: bool,
}

impl AppDraft {
    /// Captures the current fields of an installed app.
    #[must_use]
    pub fn from_app(app: &DesktopApp) -> Self {
        Self {
            name: app.name.clone(),
            exec: app.exec.clone(),
            icon: app.icon.clone(),
            categories: String::new(),
            terminal: false,
        }
    }

    /// Parses a `.desktop` file back into the editable fields.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let entry = DesktopEntry::parse(text)?;
        Some(Self {
            name: entry.name.unwrap_or_default(),
            exec: entry.exec.unwrap_or_default(),
            icon: entry
                .icon
                .unwrap_or_else(|| "application-x-executable-symbolic".to_string()),
            categories: entry.categories.unwrap_or_default(),
            terminal: entry.terminal,
        })
    }

    /// Serializes into a `[Desktop Entry]` body the standard parser accepts.
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut out = String::from("[Desktop Entry]\nType=Application\n");
        out.push_str(&format!("Name={}\n", self.name));
        out.push_str(&format!("Exec={}\n", self.exec));
        if !self.icon.is_empty() {
            out.push_str(&format!("Icon={}\n", self.icon));
        }
        if !self.categories.is_empty() {
            out.push_str(&format!("Categories={}\n", self.categories));
        }
        out.push_str(&format!("Terminal={}\n", self.terminal));
        out
    }
}

/// Writes the user override `<id>.desktop`; returns the written path.
///
/// The file goes into `dir` (usually [`user_applications_dir`]), which the
/// caller creates up front, keeping this function pure regarding IO scope.
pub fn save_override(dir: &Path, id: &str, draft: &AppDraft) -> Result<PathBuf, String> {
    if id.is_empty() || id.contains('/') {
        return Err(format!("invalid desktop id `{id}`"));
    }
    std::fs::create_dir_all(dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    let path = dir.join(format!("{id}.desktop"));
    std::fs::write(&path, draft.serialize())
        .map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(path)
}

/// Removes the user override `<id>.desktop`, restoring a system entry (or
/// deleting a custom app entirely). Returns whether a file was removed.
pub fn remove_override(dir: &Path, id: &str) -> bool {
    let path = dir.join(format!("{id}.desktop"));
    std::fs::remove_file(&path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("delima-appedit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn sanitize_produces_valid_ids() {
        assert_eq!(sanitize_desktop_id("My Cool App"), "My-Cool-App");
        assert_eq!(sanitize_desktop_id("editor++"), "editor");
        assert_eq!(sanitize_desktop_id("---***---"), "custom-app");
        assert_eq!(sanitize_desktop_id("org.gnome.Files"), "org.gnome.Files");
    }

    #[test]
    fn draft_serializes_into_a_parseable_entry() {
        let draft = AppDraft {
            name: "Delima Notes".to_string(),
            exec: "delima-notes --start %U".to_string(),
            icon: "accessories-text-editor".to_string(),
            categories: "Utility;Office;".to_string(),
            terminal: false,
        };
        let text = draft.serialize();
        assert!(text.starts_with("[Desktop Entry]\n"));
        let round = AppDraft::parse(&text).expect("round trip");
        assert_eq!(round, draft);
    }

    #[test]
    fn parse_requires_name_and_exec() {
        assert!(AppDraft::parse("[Desktop Entry]\nName=Only\n").is_none());
        assert!(AppDraft::parse("[Desktop Entry]\nExec=only\n").is_none());
    }

    #[test]
    fn override_save_reset_and_custom_delete() {
        let dir = scratch("overrides");
        let draft = AppDraft {
            name: "Custom Tool".to_string(),
            exec: "custom-tool".to_string(),
            icon: String::new(),
            categories: String::new(),
            terminal: true,
        };
        let path = save_override(&dir, "custom-tool", &draft).expect("saved");
        assert!(path.is_file());
        assert!(has_override_in(&dir, "custom-tool"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Terminal=true"));

        // Reset removes the file; the second reset is a no-op.
        assert!(remove_override(&dir, "custom-tool"));
        assert!(!remove_override(&dir, "custom-tool"));
        assert!(!path.exists());

        // IDs with separators are refused rather than escaping the directory.
        assert!(save_override(&dir, "../escape", &draft).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_only_distinguishes_overrides_from_user_apps() {
        let dir = scratch("custom-only");
        let draft = AppDraft {
            name: "Local".to_string(),
            exec: "local".to_string(),
            icon: String::new(),
            categories: String::new(),
            terminal: false,
        };
        save_override(&dir, "system-app", &draft).unwrap();
        save_override(&dir, "user-app", &draft).unwrap();
        let system_ids = vec!["system-app".to_string()];
        assert!(!is_custom_only(&dir, "system-app", &system_ids));
        assert!(is_custom_only(&dir, "user-app", &system_ids));
        assert!(!is_custom_only(&dir, "absent", &system_ids));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
