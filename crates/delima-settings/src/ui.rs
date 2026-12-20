//! Small layout helpers shared by the settings pages.

use std::path::Path;

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Label, Orientation};

use tupai::{ThemeManager, TupaiCard};

/// Page body: vertical box with uniform page padding.
pub(crate) fn padded() -> GtkBox {
    let page = GtkBox::new(Orientation::Vertical, 16);
    page.set_margin_top(24);
    page.set_margin_bottom(24);
    page.set_margin_start(24);
    page.set_margin_end(24);
    page
}

/// Page description.
///
/// The page title lives in the header bar, which follows the active page, so
/// the body only explains what the page is for instead of printing the same
/// heading twice.
pub(crate) fn heading(page: &GtkBox, subtitle: &str) {
    page.append(&label(subtitle, Some("tupai-dim")));
}

/// A left-aligned, wrapping text label with an optional CSS class.
pub(crate) fn label(text: &str, class: Option<&str>) -> Label {
    let label = Label::new(Some(text));
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_max_width_chars(78);
    if let Some(class) = class {
        label.add_css_class(class);
    }
    label
}

/// A card with a title and an optional explanatory subtitle.
pub(crate) fn card(title: &str, subtitle: Option<&str>) -> TupaiCard {
    let card = TupaiCard::new();
    card.widget().set_hexpand(true);
    card.widget().set_valign(Align::Start);
    card.add(&label(title, Some("tupai-card-title")));
    if let Some(subtitle) = subtitle {
        card.add(&label(subtitle, Some("tupai-dim")));
    }
    card
}

/// A horizontal row that keeps its children at their natural size.
pub(crate) fn row(spacing: i32) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, spacing);
    row.set_halign(Align::Start);
    row
}

/// A "Key: value" row used by the reference cards.
pub(crate) fn key_value(key: &str, value: &str) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 10);
    let key = label(key, Some("tupai-popover-key"));
    key.set_width_chars(22);
    row.append(&key);
    row.append(&label(value, Some("tupai-value")));
    row
}

/// Human description of the active wallpaper, for the page and its hints.
pub(crate) fn wallpaper_summary(theme: &ThemeManager) -> String {
    wallpaper_summary_for(theme.wallpaper().as_deref())
}

/// Human description of a wallpaper path, warning when the file is missing.
pub(crate) fn wallpaper_summary_for(path: Option<&Path>) -> String {
    match path {
        None => "Built-in gradient".to_string(),
        Some(path) if path.is_file() => path.display().to_string(),
        Some(path) => format!(
            "Warning: saved wallpaper is missing on disk ({})",
            path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallpaper_summary_reports_present_and_missing_files() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let present = std::env::temp_dir().join(format!(
            "delima-settings-wallpaper-summary-{}-{unique}.png",
            std::process::id()
        ));
        std::fs::write(&present, b"image").unwrap();
        assert_eq!(
            wallpaper_summary_for(Some(&present)),
            present.display().to_string()
        );

        let missing = std::env::temp_dir().join(format!(
            "delima-settings-wallpaper-missing-{}-{unique}.png",
            std::process::id()
        ));
        let warning = wallpaper_summary_for(Some(&missing));
        assert!(warning.contains("missing"));
        assert!(warning.contains(&missing.display().to_string()));
        assert_eq!(wallpaper_summary_for(None), "Built-in gradient");

        let _ = std::fs::remove_file(&present);
    }
}
