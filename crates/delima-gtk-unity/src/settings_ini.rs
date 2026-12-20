//! `settings.ini` editing that preserves everything the user wrote.
//!
//! GTK3 and GTK4 read `gtk-application-prefer-dark-theme`,
//! `gtk-icon-theme-name` and `gtk-font-name` from the `[Settings]` section.
//! Every sync rewrites the three managed keys from DELIMA's appearance; other
//! sections, keys, comments and ordering survive byte for byte.

/// Dark-preference key managed inside `[Settings]`.
pub const DARK_KEY: &str = "gtk-application-prefer-dark-theme";

/// Icon-theme key inside `[Settings]`.
pub const ICON_THEME_KEY: &str = "gtk-icon-theme-name";

/// Interface font key inside `[Settings]`.
pub const FONT_KEY: &str = "gtk-font-name";

/// Fallback icon theme when the caller supplies an empty name.
pub const DEFAULT_ICON_THEME: &str = tupai::DEFAULT_ICON_THEME;

/// Fallback font name when the caller supplies an empty name.
pub const DEFAULT_FONT_NAME: &str = "Inter 10";

/// Returns `text` with the dark preference, icon theme and interface font set
/// from DELIMA's appearance.
///
/// Every other key, comment, section and indentation is preserved.
#[must_use]
pub fn set_preferences(text: &str, dark: bool, font_name: &str, icon_theme: &str) -> String {
    let dark_value = if dark { "1" } else { "0" };
    let font_name = if font_name.trim().is_empty() {
        DEFAULT_FONT_NAME.to_string()
    } else {
        font_name.trim().to_string()
    };
    let icon_theme = if icon_theme.trim().is_empty() {
        DEFAULT_ICON_THEME.to_string()
    } else {
        icon_theme.trim().to_string()
    };
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();

    let mut section_start = None;
    let mut section_end = lines.len();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if section_start.is_some() {
                section_end = index;
                break;
            }
            let name = trimmed[1..trimmed.len() - 1].trim();
            if name.eq_ignore_ascii_case("Settings") {
                section_start = Some(index);
            }
        }
    }

    match section_start {
        Some(start) => {
            let mut dark_found = false;
            let mut icon_found = false;
            let mut font_found = false;
            for line in lines.iter_mut().take(section_end).skip(start + 1) {
                let trimmed = line.trim_start();
                let Some((key, _)) = trimmed.split_once('=') else {
                    continue;
                };
                let key = key.trim().to_string();
                if key != DARK_KEY && key != ICON_THEME_KEY && key != FONT_KEY {
                    continue;
                }
                let indent = line[..line.len() - trimmed.len()].to_string();
                let replacement = match key.as_str() {
                    DARK_KEY => {
                        dark_found = true;
                        format!("{indent}{DARK_KEY}={dark_value}")
                    }
                    ICON_THEME_KEY => {
                        icon_found = true;
                        format!("{indent}{ICON_THEME_KEY}={icon_theme}")
                    }
                    _ => {
                        font_found = true;
                        format!("{indent}{FONT_KEY}={font_name}")
                    }
                };
                *line = replacement;
            }
            let mut insert_at = start + 1;
            if !dark_found {
                lines.insert(insert_at, format!("{DARK_KEY}={dark_value}"));
                insert_at += 1;
            }
            if !icon_found {
                lines.insert(insert_at, format!("{ICON_THEME_KEY}={icon_theme}"));
                insert_at += 1;
            }
            if !font_found {
                lines.insert(insert_at, format!("{FONT_KEY}={font_name}"));
            }
        }
        None => {
            if !lines.is_empty() && !lines.last().is_some_and(|line| line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[Settings]".to_string());
            lines.push(format!("{DARK_KEY}={dark_value}"));
            lines.push(format!("{ICON_THEME_KEY}={icon_theme}"));
            lines.push(format!("{FONT_KEY}={font_name}"));
        }
    }

    let mut rendered = lines.join("\n");
    rendered.push('\n');
    rendered
}

#[cfg(test)]
mod tests {
    use super::{
        DARK_KEY, DEFAULT_FONT_NAME, DEFAULT_ICON_THEME, FONT_KEY, ICON_THEME_KEY, set_preferences,
    };

    fn prefs(text: &str, dark: bool) -> String {
        set_preferences(text, dark, "Inter 10", DEFAULT_ICON_THEME)
    }

    #[test]
    fn updates_the_keys_and_keeps_neighbours() {
        let input = "\
[Settings]
gtk-theme-name=Adwaita
# keep this comment
gtk-application-prefer-dark-theme=0
gtk-icon-theme-name=Papirus
gtk-font-name=Noto Sans 9

[Other]
value=1
";
        let output = set_preferences(input, true, "Inter 12", "tupaicons");
        assert!(output.contains("gtk-theme-name=Adwaita"));
        assert!(output.contains("# keep this comment"));
        assert!(output.contains("gtk-icon-theme-name=tupaicons"));
        assert!(output.contains("gtk-font-name=Inter 12"));
        assert!(output.contains(&format!("{DARK_KEY}=1")));
        assert!(!output.contains(&format!("{DARK_KEY}=0")));
        assert!(output.contains("[Other]\nvalue=1"));
        assert_eq!(output.matches("[Settings]").count(), 1);
        assert_eq!(output.matches(ICON_THEME_KEY).count(), 1);
        assert_eq!(output.matches(FONT_KEY).count(), 1);
    }

    #[test]
    fn inserts_the_keys_when_the_section_exists() {
        let input = "[Settings]\ngtk-theme-name=Adwaita\n";
        let output = prefs(input, false);
        assert!(output.contains(&format!("{DARK_KEY}=0")));
        assert!(output.contains(&format!("{ICON_THEME_KEY}={DEFAULT_ICON_THEME}")));
        assert!(output.contains(&format!("{FONT_KEY}=Inter 10")));
        assert!(output.contains("gtk-theme-name=Adwaita"));
        assert_eq!(output.matches("[Settings]").count(), 1);
        let section_line = output
            .lines()
            .position(|line| line == "[Settings]")
            .expect("section line");
        for key_line in [format!("{DARK_KEY}=0"), format!("{FONT_KEY}=Inter 10")] {
            let position = output
                .lines()
                .position(|line| line == key_line)
                .expect("key line");
            assert!(position > section_line);
        }
    }

    #[test]
    fn creates_the_section_when_missing() {
        let output = prefs("gtk-theme-name=Adwaita\n", true);
        assert!(output.contains("[Settings]"));
        assert!(output.contains(&format!("{ICON_THEME_KEY}={DEFAULT_ICON_THEME}")));
        assert!(output.contains(&format!("{FONT_KEY}=Inter 10")));
        assert!(output.contains(&format!("{DARK_KEY}=1")));
        assert!(output.contains("gtk-theme-name=Adwaita"));
        // The old global key stays where it was, above the new section.
        let section_line = output.lines().position(|line| line == "[Settings]");
        let key_line = output
            .lines()
            .position(|line| line == "gtk-theme-name=Adwaita");
        assert!(section_line > key_line);
    }

    #[test]
    fn creates_the_section_in_an_empty_file() {
        let output = prefs("", false);
        assert_eq!(
            output,
            format!(
                "[Settings]\n{DARK_KEY}=0\n{ICON_THEME_KEY}={DEFAULT_ICON_THEME}\n\
                 {FONT_KEY}={DEFAULT_FONT_NAME}\n"
            )
        );
    }

    #[test]
    fn keys_in_other_sections_are_untouched() {
        let input = "[Other]\ngtk-application-prefer-dark-theme=0\n";
        let output = prefs(input, true);
        assert!(output.starts_with("[Other]\ngtk-application-prefer-dark-theme=0\n"));
        assert!(output.contains(&format!("[Settings]\n{DARK_KEY}=1")));
    }

    #[test]
    fn is_idempotent() {
        let once = prefs("[Settings]\ngtk-theme-name=Adwaita\n", true);
        let twice = prefs(&once, true);
        assert_eq!(once, twice);
    }

    #[test]
    fn tolerates_missing_trailing_newline_and_spaces() {
        let input = "[Settings]\ngtk-theme-name = Adwaita\n  gtk-application-prefer-dark-theme = 0";
        let output = prefs(input, true);
        assert!(output.contains(&format!("{DARK_KEY}=1")));
        assert!(output.contains("gtk-theme-name = Adwaita"));
        assert!(output.ends_with('\n'));
    }

    #[test]
    fn writes_icon_theme_and_font_when_missing() {
        let input = "[Settings]\ngtk-theme-name=Adwaita\n";
        let output = prefs(input, true);
        assert!(output.contains(&format!("{ICON_THEME_KEY}={DEFAULT_ICON_THEME}")));
        assert!(output.contains(&format!("{FONT_KEY}=Inter 10")));
        let key_line = output
            .lines()
            .position(|line| line == format!("{ICON_THEME_KEY}={DEFAULT_ICON_THEME}"))
            .expect("icon key line");
        let font_line = output
            .lines()
            .position(|line| line == format!("{FONT_KEY}=Inter 10"))
            .expect("font key line");
        let section_line = output
            .lines()
            .position(|line| line == "[Settings]")
            .expect("section line");
        assert!(key_line > section_line);
        assert!(font_line > section_line);
    }

    #[test]
    fn explicit_icon_theme_and_font_are_synced_from_appearance() {
        let input = "\
[Settings]
gtk-icon-theme-name=Papirus
gtk-font-name=Noto Sans 12
gtk-application-prefer-dark-theme=0
";
        let output = set_preferences(input, true, "Inter 10", "tupaicons");
        assert_eq!(output.matches(ICON_THEME_KEY).count(), 1);
        assert_eq!(output.matches(FONT_KEY).count(), 1);
        assert!(output.contains("gtk-icon-theme-name=tupaicons"));
        assert!(output.contains("gtk-font-name=Inter 10"));
        assert!(!output.contains("Papirus"));
        assert!(!output.contains("Noto Sans"));
        assert!(output.contains(&format!("{DARK_KEY}=1")));
    }

    #[test]
    fn empty_values_fall_back_to_defaults() {
        let output = set_preferences("[Settings]\n", false, "   ", "");
        assert!(output.contains(&format!("{ICON_THEME_KEY}={DEFAULT_ICON_THEME}")));
        assert!(output.contains(&format!("{FONT_KEY}={DEFAULT_FONT_NAME}")));
    }
}
