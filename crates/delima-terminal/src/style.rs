//! Terminal stylesheet for the translucent backdrop.
//!
//! Tupai paints its content column solid so text stays sharp. A terminal is the
//! one surface that wants the opposite: the whole pane is the content, and it
//! paints its own tint. This provider therefore makes the content column
//! transparent *for terminal windows only*, so the backdrop reads through while
//! the glyphs stay fully opaque.

use gtk::{CssProvider, gdk};

/// Root class that scopes every rule here to the terminal.
pub const WINDOW_CLASS: &str = "delima-terminal-window";

/// Stylesheet for the terminal's own surfaces.
///
/// Everything derives from Tupai tokens (`@cr_*`), so an accent or scheme
/// change reaches the tab strip, the search bar and the split divider without
/// this crate knowing any colors.
const CSS: &str = r#"
/* The terminal paints its own translucent backdrop, so the content column
 * must not paint over it. The corner radius stays: the pane is clipped by the
 * window's rounded corner either way. */
.delima-terminal-window .tupai-content,
.delima-terminal-window .tupai-main {
  background-color: transparent;
}

.delima-terminal-pane-root {
  background-color: transparent;
}

/* The pane scrollbar floats over the terminal's right edge, so its trough is
 * fully transparent: only the thumb is visible and it never masks text. */
.delima-terminal-scrollbar {
  background: transparent;
  border: none;
  padding: 0;
  margin: 0;
  min-width: 6px;
}

.delima-terminal-scrollbar > range {
  background: transparent;
  border: none;
  padding: 0;
  margin: 0;
}

.delima-terminal-scrollbar > range > trough {
  background: transparent;
  border: none;
  padding: 0;
  margin: 0;
  min-width: 6px;
}

.delima-terminal-scrollbar > range > trough > slider {
  min-width: 6px;
  min-height: 28px;
  border-radius: 3px;
  background-color: alpha(@cr_text, 0.35);
  border: none;
}

.delima-terminal-scrollbar > range > trough > slider:hover {
  background-color: alpha(@cr_text, 0.60);
}

.delima-terminal-scrollbar > range > trough > slider:active {
  background-color: @cr_accent;
}

/* The split divider is a hairline, not a trough: two terminals side by side
 * should read as one surface with a seam. */
.delima-terminal-split > separator {
  background-color: @cr_border;
  min-width: 1px;
  min-height: 1px;
}

.delima-terminal-split > separator:hover {
  background-color: @cr_accent;
}

.delima-terminal-tabstrip {
  margin: 0;
}

/* The tab strip lives inside a horizontal scroller so a wall of tabs scrolls
 * instead of crowding the header buttons and the window controls. The scroller
 * is chrome, not a framed box: no fill, no border, no padding. */
.delima-terminal-tabstrip-scroller {
  background: transparent;
  border: none;
  box-shadow: none;
  padding: 0;
}

.delima-terminal-tabstrip-scroller > viewport {
  background: transparent;
}

/* Compact chrome: the tab strip lives inside the header bar, so its buttons
 * have to be smaller than the stock 5px-radius controls around them. */
.delima-terminal-tab {
  padding: 2px 7px;
  min-height: 18px;
  font-size: 0.86em;
}

.delima-terminal-tab .tupai-tab-close {
  min-width: 14px;
  min-height: 14px;
}

/* MenuButton wraps its own button. Apply the padding only once. */
button.delima-terminal-tool,
menubutton.delima-terminal-tool > button {
  min-width: 24px;
  min-height: 24px;
  padding: 0 4px;
}

button.delima-terminal-tool > image,
menubutton.delima-terminal-tool > button image {
  -gtk-icon-size: 16px;
}

/* Compact zoom cluster: minus / live readout / plus, grouped as one pill
 * next to the search button so it never crowds the window controls. */
.delima-terminal-zoom {
  border: 1px solid @cr_border;
  border-radius: 6px;
  padding: 0;
  background-color: transparent;
}

.delima-terminal-zoom > button {
  min-width: 24px;
  min-height: 24px;
  padding: 0 6px;
  border-radius: 0;
}

.delima-terminal-zoom-label {
  font-size: 0.86em;
  color: @cr_text_muted;
  min-width: 42px;
}

.delima-terminal-zoom-label:hover {
  color: @cr_text;
}

/* Split-pane close button: a small pill over the pane's top-right corner.
 * It only exists when the tab has more than one pane, so a lone terminal
 * stays completely unobstructed. */
.delima-terminal-pane-close {
  min-width: 18px;
  min-height: 18px;
  padding: 1px;
  border-radius: 999px;
  border: 1px solid @cr_border;
  background-color: alpha(@cr_glass, 0.72);
  color: @cr_text_muted;
  box-shadow: none;
  background-image: none;
  opacity: 0.72;
}

.delima-terminal-pane-close:hover {
  background-color: @cr_destructive;
  border-color: @cr_destructive;
  color: @cr_on_accent;
  opacity: 1;
}

.delima-terminal-pane-close:active {
  background-color: shade(@cr_destructive, 0.88);
  border-color: shade(@cr_destructive, 0.88);
  color: @cr_on_accent;
}

/* Terminal right-click menu rows use the shared Tupai menu chrome. */
.delima-terminal-window .tupai-context-menu .tupai-context-item {
  min-height: 24px;
  padding: 4px 10px;
}

/* A running command marks its tab with a dot in the accent color. */
.delima-terminal-running,
.delima-terminal-failed {
  font-size: 0.7em;
}

.delima-terminal-running {
  color: @cr_accent;
}

.delima-terminal-failed {
  color: @cr_destructive;
}

.delima-terminal-search {
  padding: 5px 8px;
  background-color: @cr_chrome;
  border-bottom: 1px solid @cr_border;
}

.delima-terminal-search entry {
  min-height: 22px;
}

.delima-terminal-search-status {
  color: @cr_text_muted;
  font-size: 0.86em;
  min-width: 42px;
}
"#;

/// Installs the terminal provider above Tupai's own priority.
///
/// Scoping is done with [`WINDOW_CLASS`] rather than per-widget classes: one
/// provider for the whole process, and no rule can leak into another app.
pub fn install() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = CssProvider::new();
    provider.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        // Above tupai and the shell, and above USER priority (800) where the
        // external-app stylesheet is loaded.
        gtk::STYLE_PROVIDER_PRIORITY_USER + 12,
    );
}

#[cfg(test)]
mod tests {
    use super::CSS;

    #[test]
    fn scrollbar_css_styles_visible_slider() {
        assert!(CSS.contains(".delima-terminal-scrollbar > range > trough > slider"));
        assert!(CSS.contains("min-width: 6px"));
        assert!(CSS.contains("min-height: 28px"));
        assert!(CSS.contains("alpha(@cr_text, 0.35)"));
        assert!(CSS.contains("alpha(@cr_text, 0.60)"));
        assert!(CSS.contains("background-color: @cr_accent"));
    }
}
