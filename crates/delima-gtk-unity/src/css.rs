//! Stylesheet generation and marker-bounded merging.
//!
//! Every external toolkit gets the same opaque palette and the same semi-boxy
//! geometry. GTK4/Libadwaita named colors and their GTK3 equivalents are both
//! emitted: each toolkit ignores the names it does not know, so one block
//! serves `gtk-4.0/gtk.css` and `gtk-3.0/gtk.css`.
//!
//! This block is loaded into *every* GTK process at `USER` priority (800), which
//! on a DELIMA desktop includes tupai, delima-shell and delima-terminal. Two
//! guards keep it off DELIMA's own chrome: every rule is scoped to
//! `:not(.delima-native)` (DELIMA tags its top-levels with that class), and the
//! palette is `@cu_*` rather than tupai's `@cr_*`.

use std::fmt::Write as _;

use crate::palette::Palette;

/// First line of the managed region.
pub const BEGIN: &str = "/* BEGIN DELIMA-GTK-UNITY */";
/// Last line of the managed region.
pub const END: &str = "/* END DELIMA-GTK-UNITY */";
const LEGACY_BEGIN: &str = "/* BEGIN CHERRY-GTK-UNITY */";
const LEGACY_END: &str = "/* END CHERRY-GTK-UNITY */";

/// Static geometry rules shared by GTK3 and GTK4.
///
/// Adwaita's oversized radii are capped at 6–8 px and every chrome surface
/// gets a crisp 1 px border. Pills, switches and avatars keep their fully
/// round shape: the cap is about window/card/control geometry, not about
/// deliberately circular widgets.
const RULES: &str = r#"
/* --- Tupai semi-boxy geometry, scoped to non-DELIMA windows ---
 *
 * This block is installed into *every* GTK process at USER priority (800) by
 * `~/.config/gtk-{3,4}.0/gtk.css`, which would otherwise outrank tupai (600),
 * delima-shell (601) and delima-terminal (601) — the providers that own DELIMA's
 * own chrome. So every selector here is gated on `:not(.delima-native)`:
 * DELIMA's top-levels are tagged `delima-native` and are left completely
 * untouched, while external GTK/Libadwaita apps (which never carry the class)
 * get the compact treatment.
 *
 * The palette is `@cu_*`, never tupai's `@cr_*`: both providers live on the
 * same display, and sharing a prefix let this block redefine tupai's tokens
 * for tupai's own widgets.
 */
window:not(.delima-native),
window.csd:not(.delima-native),
window.background:not(.delima-native),
window.maximized:not(.delima-native) {
  /* The compositor owns the outer Unified window shape (including radius 0 +
   * no border when maximized). GTK must not paint its own outer radius or
   * shadow: on GTK3 maximized windows those corners are clipped by the
   * compositor and read as dark wedges. */
  border-radius: 0;
  box-shadow: none;
  background-color: @cu_bg;
  color: @cu_text;
  outline: none;
  transition: none;
}

/* Outer shell nodes are inside the compositor's window clip. Square every
 * edge so no toolkit paints a second, smaller corner or an outer halo; the
 * same selectors cover GTK3 `decoration` and `headerbar` nodes. */
window:not(.delima-native) > decoration,
window.csd:not(.delima-native) > decoration,
window:not(.delima-native) decoration,
window:not(.delima-native) .titlebar {
  margin: 0;
  border-radius: 0;
  box-shadow: none;
}

window:not(.delima-native) toolbarview > .top-bar,
window:not(.delima-native) toolbarview > .bottom-bar {
  border-radius: 0;
  box-shadow: none;
}

/* Maximized, tiled and fullscreen windows sit flush against the screen edges.
 * The compositor already supplies those edges, so a radius, margin, border or
 * shadow here reads as a clipped corner or wedge with the desktop showing
 * through. `border-radius: 0; margin: 0` also keeps the maximized shell from
 * clipping any inner pane. Covers `window.csd`, GTK3's `decoration`, Libadwaita
 * `AdwToolbarView`/split-pane containers, and nested `scrolledwindow`/`overlay`. */
window:not(.delima-native).maximized,
window.csd:not(.delima-native).maximized,
window:not(.delima-native).tiled,
window.csd:not(.delima-native).tiled,
window:not(.delima-native).tiled-top,
window.csd:not(.delima-native).tiled-top,
window:not(.delima-native).tiled-bottom,
window.csd:not(.delima-native).tiled-bottom,
window:not(.delima-native).tiled-left,
window.csd:not(.delima-native).tiled-left,
window:not(.delima-native).tiled-right,
window.csd:not(.delima-native).tiled-right,
window:not(.delima-native).fullscreen,
window.csd:not(.delima-native).fullscreen {
  margin: 0;
  padding: 0;
  border-width: 0;
  border-radius: 0;
  outline: none;
  box-shadow: none;
  transition: none;
}

window:not(.delima-native).maximized decoration,
window:not(.delima-native).tiled decoration,
window:not(.delima-native).tiled-top decoration,
window:not(.delima-native).tiled-bottom decoration,
window:not(.delima-native).tiled-left decoration,
window:not(.delima-native).tiled-right decoration,
window:not(.delima-native).fullscreen decoration {
  margin: 0;
  padding: 0;
  border-width: 0;
  border-radius: 0;
  box-shadow: none;
}

/* The header bar and outer layout bins are inside the window's clip: if any of
 * them keeps a corner radius or outer margin when snapped or fullscreened, it
 * carves a dark wedge at the screen corners. */
window:not(.delima-native).maximized headerbar,
window:not(.delima-native).tiled headerbar,
window:not(.delima-native).tiled-top headerbar,
window:not(.delima-native).tiled-bottom headerbar,
window:not(.delima-native).tiled-left headerbar,
window:not(.delima-native).tiled-right headerbar,
window:not(.delima-native).fullscreen headerbar,
window:not(.delima-native).maximized headerbar.default-decoration,
window:not(.delima-native).tiled headerbar.default-decoration,
window:not(.delima-native).tiled-top headerbar.default-decoration,
window:not(.delima-native).tiled-bottom headerbar.default-decoration,
window:not(.delima-native).tiled-left headerbar.default-decoration,
window:not(.delima-native).tiled-right headerbar.default-decoration,
window:not(.delima-native).fullscreen headerbar.default-decoration,
window:not(.delima-native).maximized toolbarview > .top-bar,
window:not(.delima-native).tiled toolbarview > .top-bar,
window:not(.delima-native).tiled-top toolbarview > .top-bar,
window:not(.delima-native).tiled-bottom toolbarview > .top-bar,
window:not(.delima-native).tiled-left toolbarview > .top-bar,
window:not(.delima-native).tiled-right toolbarview > .top-bar,
window:not(.delima-native).fullscreen toolbarview > .top-bar,
window:not(.delima-native).maximized toolbarview > .bottom-bar,
window:not(.delima-native).tiled toolbarview > .bottom-bar,
window:not(.delima-native).tiled-top toolbarview > .bottom-bar,
window:not(.delima-native).tiled-bottom toolbarview > .bottom-bar,
window:not(.delima-native).tiled-left toolbarview > .bottom-bar,
window:not(.delima-native).tiled-right toolbarview > .bottom-bar,
window:not(.delima-native).fullscreen toolbarview > .bottom-bar,
window:not(.delima-native).maximized .titlebar,
window:not(.delima-native).tiled .titlebar,
window:not(.delima-native).tiled-top .titlebar,
window:not(.delima-native).tiled-bottom .titlebar,
window:not(.delima-native).tiled-left .titlebar,
window:not(.delima-native).tiled-right .titlebar,
window:not(.delima-native).fullscreen .titlebar,
window:not(.delima-native).maximized toolbarview,
window:not(.delima-native).tiled toolbarview,
window:not(.delima-native).tiled-top toolbarview,
window:not(.delima-native).tiled-bottom toolbarview,
window:not(.delima-native).tiled-left toolbarview,
window:not(.delima-native).tiled-right toolbarview,
window:not(.delima-native).fullscreen toolbarview,
window:not(.delima-native).maximized .sidebar-pane,
window:not(.delima-native).tiled .sidebar-pane,
window:not(.delima-native).tiled-top .sidebar-pane,
window:not(.delima-native).tiled-bottom .sidebar-pane,
window:not(.delima-native).tiled-left .sidebar-pane,
window:not(.delima-native).tiled-right .sidebar-pane,
window:not(.delima-native).fullscreen .sidebar-pane,
window:not(.delima-native).maximized .content-pane,
window:not(.delima-native).tiled .content-pane,
window:not(.delima-native).tiled-top .content-pane,
window:not(.delima-native).tiled-bottom .content-pane,
window:not(.delima-native).tiled-left .content-pane,
window:not(.delima-native).tiled-right .content-pane,
window:not(.delima-native).fullscreen .content-pane,
window:not(.delima-native).maximized overlay,
window:not(.delima-native).tiled overlay,
window:not(.delima-native).tiled-top overlay,
window:not(.delima-native).tiled-bottom overlay,
window:not(.delima-native).tiled-left overlay,
window:not(.delima-native).tiled-right overlay,
window:not(.delima-native).fullscreen overlay,
window:not(.delima-native).maximized scrolledwindow,
window:not(.delima-native).tiled scrolledwindow,
window:not(.delima-native).tiled-top scrolledwindow,
window:not(.delima-native).tiled-bottom scrolledwindow,
window:not(.delima-native).tiled-left scrolledwindow,
window:not(.delima-native).tiled-right scrolledwindow,
window:not(.delima-native).fullscreen scrolledwindow {
  margin: 0;
  border-radius: 0;
  box-shadow: none;
}

/* Height parity with `TupaiHeaderBar` (44px band). libadwaita 1.10 asks for
 * 47px on a bare `headerbar`, 46px on `window:not(.ssd-frame) > headerbar.titlebar`
 * and `toolbarview > .top-bar headerbar`, and pads the inner box by 6/7/7px —
 * which alone pushes the bar past 44px. The 28px window-control capsule with
 * its 8px centring margins already fills 44px, so the bottom hairline is
 * painted inside the content box as a 1px gradient: a CSS border would add
 * another pixel and push the bar to 45px.
 *
 * `min-height` is the *content* box in GTK: padding and border add on top. */
window:not(.delima-native) toolbarview > .top-bar,
window:not(.delima-native) toolbarview > .bottom-bar,
window:not(.delima-native) toolbarview > .top-bar.raised,
window:not(.delima-native) toolbarview > .bottom-bar.raised {
  padding: 0;
  margin: 0;
  min-height: 0;
  border-radius: 0;
  box-shadow: none;
}

window:not(.delima-native) headerbar,
window:not(.delima-native) headerbar.titlebar,
window:not(.delima-native):not(.ssd-frame) > headerbar.titlebar,
window:not(.delima-native) headerbar.default-decoration,
window:not(.delima-native) .titlebar headerbar,
window:not(.delima-native) toolbarview > .top-bar headerbar,
window:not(.delima-native) toolbarview > .top-bar .collapse-spacing headerbar,
window:not(.delima-native) toolbarview > .bottom-bar headerbar,
window:not(.delima-native) toolbarview > .bottom-bar .collapse-spacing headerbar,
window:not(.delima-native) headerbar.flat {
  min-height: 44px;
  padding: 0 8px;
  margin-left: 0;
  margin-right: 0;
  border: none;
  border-radius: 0;
  background-color: @cu_chrome;
  background-image: linear-gradient(to top, @cu_border 1px, transparent 1px);
  box-shadow: none;
  color: @cu_text;
}

window:not(.delima-native) headerbar:backdrop,
window:not(.delima-native) toolbarview > .top-bar headerbar:backdrop,
window:not(.delima-native) toolbarview > .bottom-bar headerbar:backdrop {
  background-color: @cu_chrome;
  color: @cu_text;
}

/* Split-pane headerbars meet at an inner seam rather than the window's top
 * corners; the compositor clips the outer window shape. */
window:not(.delima-native) .sidebar-pane headerbar,
window:not(.delima-native) .content-pane headerbar {
  border-radius: 0;
}

window:not(.delima-native) toolbarview > .top-bar.raised,
window:not(.delima-native) toolbarview > .bottom-bar.raised {
  background-color: @cu_chrome;
  color: @cu_text;
  box-shadow: none;
}

window:not(.delima-native) headerbar .title,
window:not(.delima-native) windowtitle .title {
  padding-left: 8px;
  padding-right: 8px;
  font-weight: bold;
  color: @cu_text;
}

window:not(.delima-native) headerbar .subtitle,
window:not(.delima-native) windowtitle .subtitle {
  font-size: 0.78em;
  padding-left: 8px;
  padding-right: 8px;
  color: @cu_text_muted;
}

window:not(.delima-native) windowtitle {
  margin-top: -4px;
  margin-bottom: -4px;
  min-height: 12px;
}

/* libadwaita pads the inner box by 6/7/7px and, on a window titlebar or
 * `toolbarview > .top-bar`, adds a 6px `padding-bottom` that pushes the title
 * and both control clusters up out of centre. GTK3 headerbars omit
 * `windowhandle` and pack directly into `headerbar > box`. */
window:not(.delima-native) > headerbar.titlebar > windowhandle > box,
window:not(.delima-native):not(.ssd-frame) > headerbar.titlebar > windowhandle > box,
window:not(.delima-native) > .titlebar headerbar > windowhandle > box,
window:not(.delima-native) toolbarview > .top-bar headerbar > windowhandle > box,
window:not(.delima-native) toolbarview > .top-bar .collapse-spacing headerbar > windowhandle > box,
window:not(.delima-native) toolbarview > .bottom-bar headerbar > windowhandle > box,
window:not(.delima-native) toolbarview > .bottom-bar .collapse-spacing headerbar > windowhandle > box,
window:not(.delima-native) headerbar > windowhandle > box,
window:not(.delima-native) headerbar.default-decoration > windowhandle > box,
window:not(.delima-native) headerbar > box:not(.left):not(.right) {
  padding: 0 4px;
  margin: 0;
  min-height: 0;
  border-spacing: 6px;
}

window:not(.delima-native) headerbar > windowhandle,
window:not(.delima-native) headerbar > windowhandle > box > box.start,
window:not(.delima-native) headerbar > windowhandle > box > box.end,
window:not(.delima-native) headerbar > windowhandle > box > widget > box.start,
window:not(.delima-native) headerbar > windowhandle > box > widget > box.end {
  border-spacing: 6px;
  padding: 0;
  margin: 0;
  min-height: 0;
}

/* GTK3 packs titlebutton clusters into `headerbar > box.left` and
 * `headerbar > box.right` (or nested `headerbar box.{left,right}`). Keep those
 * clusters flush with zero padding/spacing instead of inheriting the 6px gap. */
window:not(.delima-native) headerbar > box.left,
window:not(.delima-native) headerbar > box.right,
window:not(.delima-native) headerbar box.left,
window:not(.delima-native) headerbar box.right {
  border-spacing: 0;
  padding: 0;
  margin: 0;
}

/* Every headerbar control shares one compact 26–27px visual box (`20px`
 * min-height + `2px` padding + `1px` border per side) and `8px` vertical
 * centring margins inside the `44px` bar, matching `windowcontrols` without
 * stretching `windowcontrols` or `.image-button`s. */
window:not(.delima-native) headerbar button,
window:not(.delima-native) headerbar button.text-button,
window:not(.delima-native) headerbar button.image-text-button,
window:not(.delima-native) headerbar button.arrow-button,
window:not(.delima-native) headerbar button.flat,
window:not(.delima-native) headerbar button.raised,
window:not(.delima-native) headerbar button.pill,
window:not(.delima-native) headerbar button.circular,
window:not(.delima-native) headerbar entry,
window:not(.delima-native) headerbar searchentry,
window:not(.delima-native) headerbar entry.search,
window:not(.delima-native) headerbar spinbutton {
  min-height: 20px;
  padding: 2px 8px;
  margin-top: 8px;
  margin-bottom: 8px;
  border-radius: 6px;
}

/* Image/toggle/circular icon controls keep the same 26px outer box as a text
 * button: 24px content + 0px vertical padding + the 1px border. The 24px
 * content floor also absorbs a 24px app-icon image without inflating the
 * 43px headerbar content box past 44px total. */
window:not(.delima-native) headerbar button.image-button,
window:not(.delima-native) headerbar button.toggle,
window:not(.delima-native) headerbar button.circular {
  min-width: 20px;
  min-height: 24px;
  padding: 0 6px;
  margin: 8px 0;
  border-radius: 6px;
}

window:not(.delima-native) headerbar button image,
window:not(.delima-native) headerbar button > image,
window:not(.delima-native) headerbar button.image-button > image,
window:not(.delima-native) headerbar button.toggle > image,
window:not(.delima-native) headerbar button.circular > image,
window:not(.delima-native) headerbar menubutton image,
window:not(.delima-native) headerbar menubutton > button > box > image {
  -gtk-icon-size: 16px;
  min-width: 0;
  min-height: 0;
  margin: 0;
  padding: 0;
}

/* Wrappers (`menubutton`, `splitbutton`, `dropdown`, `combobox`) own the 8px
 * centring margins so the wrapper itself allocates ~27px in the 44px bar
 * rather than stretching; every inner `> button` variant carries `margin: 0`
 * so margins never double. */
window:not(.delima-native) headerbar menubutton,
window:not(.delima-native) headerbar splitbutton,
window:not(.delima-native) headerbar dropdown,
window:not(.delima-native) headerbar combobox {
  min-height: 20px;
  padding: 0;
  margin: 8px 0;
}

window:not(.delima-native) headerbar menubutton > button,
window:not(.delima-native) headerbar menubutton > button.image-button,
window:not(.delima-native) headerbar menubutton > button.toggle,
window:not(.delima-native) headerbar menubutton > button.text-button,
window:not(.delima-native) headerbar menubutton > button.image-text-button,
window:not(.delima-native) headerbar menubutton > button.flat,
window:not(.delima-native) headerbar menubutton > button.raised,
window:not(.delima-native) headerbar splitbutton > button,
window:not(.delima-native) headerbar splitbutton > button.image-button,
window:not(.delima-native) headerbar splitbutton > button.toggle,
window:not(.delima-native) headerbar splitbutton > button.text-button,
window:not(.delima-native) headerbar splitbutton > button.image-text-button,
window:not(.delima-native) headerbar splitbutton > button.flat,
window:not(.delima-native) headerbar splitbutton > button.raised,
window:not(.delima-native) headerbar splitbutton > menubutton > button,
window:not(.delima-native) headerbar splitbutton > menubutton > button.image-button,
window:not(.delima-native) headerbar splitbutton > menubutton > button.toggle,
window:not(.delima-native) headerbar splitbutton > menubutton > button.text-button,
window:not(.delima-native) headerbar splitbutton > menubutton > button.image-text-button,
window:not(.delima-native) headerbar dropdown > button,
window:not(.delima-native) headerbar dropdown > button.toggle,
window:not(.delima-native) headerbar dropdown > button.text-button,
window:not(.delima-native) headerbar combobox > button,
window:not(.delima-native) headerbar combobox > box > button.combo {
  min-height: 20px;
  padding: 2px 7px;
  margin: 0;
  border-radius: 6px;
}

window:not(.delima-native) headerbar splitbutton > menubutton {
  min-height: 0;
  margin: 0;
  padding: 0;
}

window:not(.delima-native) headerbar splitbutton > menubutton > button,
window:not(.delima-native) headerbar splitbutton > menubutton > button.image-button {
  padding: 2px 4px;
}

window:not(.delima-native) headerbar splitbutton > separator {
  margin: 4px 0;
  min-width: 1px;
  min-height: 0;
  background-color: @cu_border;
}

window:not(.delima-native) headerbar splitbutton > button {
  border-radius: 6px 0 0 6px;
}

window:not(.delima-native) headerbar splitbutton > menubutton > button {
  border-radius: 0 6px 6px 0;
}

/* Flat headerbar icons follow Tupai (`border: 1px solid transparent` idle,
 * `@cu_hover` / `@cu_border` on hover, `@cu_accent_soft` when checked) while
 * keeping the exact same 26px box geometry. App-icon/logo image buttons,
 * `.flat` controls, menu buttons and start-side icon wrappers deliberately
 * carry no frame at rest. Specificity stays at `(0, 1, 3)` / `(0, 2, 3)` so
 * `headerbar windowcontrols > button` and the state rules below still win;
 * `.linked` and `splitbutton` visual rules follow and keep their outlines. */
window:not(.delima-native) headerbar button,
window:not(.delima-native) headerbar button.image-button,
window:not(.delima-native) headerbar button.flat,
window:not(.delima-native) headerbar menubutton > button,
window:not(.delima-native) windowcontrols.start > button {
  background-color: transparent;
  background-image: none;
  border: 1px solid transparent;
  box-shadow: none;
  color: @cu_text;
}

window:not(.delima-native) headerbar button:hover {
  background-color: @cu_hover;
  border-color: @cu_border;
}

window:not(.delima-native) headerbar button:active {
  background-color: @cu_active;
  border-color: @cu_border;
}

window:not(.delima-native) headerbar button:checked {
  background-color: @cu_accent_soft;
  border-color: @cu_accent;
  color: @cu_accent;
}

window:not(.delima-native) headerbar button.raised {
  background-color: @cu_surface;
  border-color: @cu_border;
}

window:not(.delima-native) headerbar button.raised:hover {
  background-color: @cu_hover;
}

window:not(.delima-native) headerbar button.suggested-action {
  background-color: @cu_accent;
  border-color: @cu_accent;
  color: @cu_on_accent;
}

window:not(.delima-native) headerbar button.suggested-action:hover {
  background-color: @cu_accent_hover;
  border-color: @cu_accent_hover;
}

window:not(.delima-native) headerbar button.destructive-action {
  background-color: @cu_surface;
  border-color: @cu_border;
  color: @cu_destructive;
}

window:not(.delima-native) headerbar button.destructive-action:hover {
  background-color: @cu_destructive;
  border-color: @cu_destructive;
  color: #ffffff;
}

window:not(.delima-native) headerbar splitbutton:hover,
window:not(.delima-native) headerbar splitbutton:active,
window:not(.delima-native) headerbar splitbutton:checked {
  background-color: transparent;
  box-shadow: none;
}

window:not(.delima-native) headerbar splitbutton > button,
window:not(.delima-native) headerbar splitbutton > button.image-button,
window:not(.delima-native) headerbar splitbutton > button.text-button,
window:not(.delima-native) headerbar splitbutton > button.flat,
window:not(.delima-native) headerbar splitbutton > menubutton > button,
window:not(.delima-native) headerbar splitbutton > menubutton > button.image-button,
window:not(.delima-native) headerbar splitbutton > menubutton > button.text-button,
window:not(.delima-native) headerbar splitbutton > menubutton > button.toggle,
window:not(.delima-native) headerbar splitbutton > menubutton > button.flat {
  border: 1px solid @cu_border;
  background-color: @cu_surface;
}

window:not(.delima-native) headerbar splitbutton > button:hover,
window:not(.delima-native) headerbar splitbutton > menubutton > button:hover {
  background-color: @cu_hover;
}

/* Headerbar `dropdown` / `combobox` / `.linked` / `spinbutton` children stay
 * aligned on the exact same 26–27px height without stretching the bar. */
window:not(.delima-native) headerbar .linked {
  margin: 0;
  padding: 0;
}

window:not(.delima-native) headerbar .linked > button,
window:not(.delima-native) headerbar .linked > button.image-button,
window:not(.delima-native) headerbar .linked > button.toggle,
window:not(.delima-native) headerbar .linked > button.text-button,
window:not(.delima-native) headerbar .linked > button.image-text-button,
window:not(.delima-native) headerbar .linked > button.flat,
window:not(.delima-native) headerbar .linked > button.raised,
window:not(.delima-native) headerbar .linked > entry,
window:not(.delima-native) headerbar .linked > searchentry,
window:not(.delima-native) headerbar .linked > spinbutton {
  margin-top: 8px;
  margin-bottom: 8px;
}

window:not(.delima-native) headerbar .linked > button {
  border: 1px solid @cu_border;
  background-color: @cu_surface;
}

window:not(.delima-native) headerbar .linked > button:hover {
  background-color: @cu_hover;
}

window:not(.delima-native) headerbar .linked > button:checked {
  background-color: @cu_accent_soft;
  border-color: @cu_accent;
  color: @cu_accent;
}

window:not(.delima-native) headerbar .linked > menubutton,
window:not(.delima-native) headerbar .linked > splitbutton,
window:not(.delima-native) headerbar .linked > dropdown,
window:not(.delima-native) headerbar .linked > combobox {
  margin-top: 8px;
  margin-bottom: 8px;
}

window:not(.delima-native) headerbar .linked > menubutton > button,
window:not(.delima-native) headerbar .linked > menubutton > button.image-button,
window:not(.delima-native) headerbar .linked > menubutton > button.toggle,
window:not(.delima-native) headerbar .linked > menubutton > button.text-button,
window:not(.delima-native) headerbar .linked > dropdown > button,
window:not(.delima-native) headerbar .linked > dropdown > button.toggle,
window:not(.delima-native) headerbar .linked > combobox > box > button.combo {
  margin: 0;
  border: 1px solid @cu_border;
  background-color: @cu_surface;
}

window:not(.delima-native) headerbar spinbutton:not(.vertical) {
  min-height: 20px;
  padding: 0;
  margin-top: 8px;
  margin-bottom: 8px;
  border-radius: 6px;
}

window:not(.delima-native) headerbar spinbutton:not(.vertical) > text,
window:not(.delima-native) headerbar entry > text,
window:not(.delima-native) headerbar searchentry > text {
  min-height: 0;
  padding: 0;
  margin: 0;
}

window:not(.delima-native) headerbar spinbutton:not(.vertical) > button,
window:not(.delima-native) headerbar spinbutton:not(.vertical) > button.image-button.up,
window:not(.delima-native) headerbar spinbutton:not(.vertical) > button.image-button.down {
  min-height: 20px;
  min-width: 22px;
  padding: 2px 4px;
  margin: 0;
  border-radius: 0;
}

/* `AdwViewSwitcher`, `AdwViewSwitcherTitle`, and `AdwToggleGroup` inside
 * headerbars stay compact so they never push the bar past ~42px. */
window:not(.delima-native) headerbar viewswitcher {
  min-height: 20px;
  margin: 0;
  border-spacing: 4px;
}

window:not(.delima-native) headerbar viewswitchertitle {
  margin-top: 0;
  margin-bottom: 0;
}

window:not(.delima-native) headerbar viewswitchertitle viewswitcher.wide,
window:not(.delima-native) headerbar viewswitchertitle viewswitcher.narrow {
  margin-top: 0;
  margin-bottom: 0;
}

window:not(.delima-native) headerbar viewswitcher button,
window:not(.delima-native) headerbar viewswitcher > button,
window:not(.delima-native) headerbar viewswitcher button.toggle,
window:not(.delima-native) headerbar viewswitcher button.flat,
window:not(.delima-native) headerbar viewswitcher button.image-button {
  min-height: 20px;
  padding: 2px 8px;
  margin: 8px 0;
  border-radius: 6px;
}

window:not(.delima-native) headerbar viewswitcher.narrow button,
window:not(.delima-native) headerbar viewswitcher.narrow > button,
window:not(.delima-native) headerbar viewswitcher.narrow button.toggle,
window:not(.delima-native) headerbar viewswitcher.narrow button.flat,
window:not(.delima-native) headerbar viewswitcher.narrow button.image-button {
  padding: 1px 8px;
  margin: 3px 0;
}

/* Inner widgets of every view-switcher button must not add height: libadwaita
 * gives `stack`/`box.wide`/`box.narrow`/`indicatorbin` their own paddings. */
window:not(.delima-native) headerbar viewswitcher button > stack,
window:not(.delima-native) headerbar viewswitcher button > stack > box,
window:not(.delima-native) headerbar viewswitcher button > stack > box.wide,
window:not(.delima-native) headerbar viewswitcher button > stack > box.narrow,
window:not(.delima-native) headerbar viewswitcher indicatorbin,
window:not(.delima-native) headerbar viewswitcher button label,
window:not(.delima-native) headerbar viewswitcher button image,
window:not(.delima-native) headerbar viewswitcherbar,
window:not(.delima-native) headerbar viewswitchertitle > stack {
  margin: 0;
  padding: 0;
  min-height: 0;
}

window:not(.delima-native) headerbar viewswitcher button image {
  -gtk-icon-size: 16px;
  min-width: 0;
}

window:not(.delima-native) headerbar viewswitcher button.toggle > stack > box.wide {
  padding: 0 4px;
  border-spacing: 5px;
}

window:not(.delima-native) headerbar viewswitcher button.toggle > stack > box.narrow {
  padding-top: 0;
  border-spacing: 1px;
}

window:not(.delima-native) headerbar viewswitcher button.toggle > stack > box.narrow > label {
  min-height: 12px;
  padding: 0 2px;
  font-size: 0.72em;
}

window:not(.delima-native) headerbar toggle-group,
window:not(.delima-native) toggle-group {
  border-radius: 6px;
  padding: 2px;
  border: 1px solid @cu_border;
  background-color: @cu_surface;
  box-shadow: none;
}

window:not(.delima-native) headerbar toggle-group {
  margin: 8px 0;
  min-height: 18px;
}

window:not(.delima-native) toggle-group > toggle {
  min-height: 16px;
  min-width: 24px;
  padding: 1px 6px;
  margin: 0;
  border-radius: 4px;
  border: none;
  background-color: transparent;
  color: @cu_text_muted;
  box-shadow: none;
}

window:not(.delima-native) toggle-group > toggle:hover {
  background-color: @cu_hover;
  color: @cu_text;
}

window:not(.delima-native) toggle-group > toggle:checked {
  background-color: @cu_accent;
  color: @cu_on_accent;
  box-shadow: none;
}

/* Nautilus pathbar inside headerbars: Tupai 6px semi-boxy breadcrumbs.
 * Descendant buttons/menubuttons/entries carry `margin: 0` so `.nautilus-pathbar`
 * margins never stack with `headerbar button` margins. */
window:not(.delima-native) headerbar .nautilus-pathbar {
  margin: 8px 0;
  padding: 0 2px;
  min-height: 20px;
  border-radius: 6px;
  border: 1px solid @cu_border;
  background-color: @cu_content;
  box-shadow: none;
}

window:not(.delima-native) headerbar .nautilus-pathbar scrolledwindow,
window:not(.delima-native) headerbar .nautilus-pathbar viewport,
window:not(.delima-native) headerbar .nautilus-pathbar menubutton {
  margin: 0;
  padding: 0;
  min-height: 0;
}

window:not(.delima-native) headerbar .nautilus-pathbar button,
window:not(.delima-native) headerbar .nautilus-pathbar button.image-button,
window:not(.delima-native) headerbar .nautilus-pathbar button.toggle,
window:not(.delima-native) headerbar .nautilus-pathbar button.text-button,
window:not(.delima-native) headerbar .nautilus-pathbar button.nautilus-path-button,
window:not(.delima-native) headerbar .nautilus-pathbar menubutton > button,
window:not(.delima-native) headerbar .nautilus-pathbar menubutton > button.image-button,
window:not(.delima-native) headerbar .nautilus-pathbar menubutton > button.toggle {
  margin: 0;
  min-height: 20px;
  padding: 2px 6px;
  border: none;
  border-radius: 4px;
}

window:not(.delima-native) headerbar .nautilus-pathbar entry {
  margin: 0;
  min-height: 20px;
  padding: 1px 6px;
  border-radius: 4px;
}

window:not(.delima-native) headerbar windowcontrols.end {
  margin-right: 0;
}

window:not(.delima-native) headerbar windowcontrols.end > button:last-child {
  padding-right: 0;
}

window:not(.delima-native) .card {
  border-radius: 6px;
  border: 1px solid @cu_border;
  background-color: @cu_surface;
  background-image: none;
  box-shadow: none;
  color: @cu_text;
}

window:not(.delima-native) button {
  background-image: none;
  background-color: @cu_surface;
  color: @cu_text;
  min-height: 20px;
  padding: 4px 10px;
  border: 1px solid @cu_border;
  border-radius: 6px;
  box-shadow: none;
}

window:not(.delima-native) button:hover {
  background-image: none;
  background-color: @cu_hover;
}

window:not(.delima-native) button:active {
  background-image: none;
  background-color: @cu_active;
}

window:not(.delima-native) button.flat {
  background-color: transparent;
  border-color: transparent;
}

window:not(.delima-native) button.flat:hover {
  background-color: @cu_hover;
}

window:not(.delima-native) button.flat:checked,
window:not(.delima-native) togglebutton.flat:checked {
  background-color: @cu_accent_soft;
  color: @cu_accent;
}

window:not(.delima-native) button.suggested-action {
  background-color: @cu_accent;
  border-color: @cu_accent;
  color: @cu_on_accent;
}

window:not(.delima-native) button.suggested-action:hover {
  background-color: @cu_accent_hover;
  border-color: @cu_accent_hover;
}

window:not(.delima-native) button.suggested-action:active {
  background-color: @cu_accent_active;
  border-color: @cu_accent_active;
}

window:not(.delima-native) button.destructive-action {
  background-color: @cu_surface;
  border-color: @cu_border;
  color: @cu_destructive;
}

window:not(.delima-native) button.destructive-action:hover {
  background-color: @cu_destructive;
  border-color: @cu_destructive;
  color: #ffffff;
}

window:not(.delima-native) button:focus-visible {
  outline: 2px solid alpha(@cu_accent, 0.58);
  outline-offset: 1px;
}

window:not(.delima-native) button.link,
window:not(.delima-native) link {
  color: @cu_accent;
}

window:not(.delima-native) button.link:hover,
window:not(.delima-native) link:hover {
  color: @cu_accent_hover;
}

/* Pills stay one radius family with everything else: Adwaita's fully round
 * shape next to 6px buttons looks like a different toolkit. They keep their
 * wider horizontal padding (a pill is a label, not an icon button) but sit on
 * the same 30px row as every other button. */
window:not(.delima-native) .pill,
window:not(.delima-native) button.pill {
  border-radius: 6px;
  padding: 4px 14px;
  min-height: 20px;
}

window:not(.delima-native) entry,
window:not(.delima-native) searchentry {
  min-height: 22px;
  padding: 4px 8px;
  border-radius: 6px;
  border: 1px solid @cu_border;
  background-color: @cu_content;
  background-image: none;
  color: @cu_text;
  box-shadow: none;
}

window:not(.delima-native) entry:focus-within,
window:not(.delima-native) searchentry:focus-within {
  border-color: @cu_accent;
  outline: none;
  box-shadow: 0 0 0 2px alpha(@cu_accent, 0.22);
}

window:not(.delima-native) entry:disabled,
window:not(.delima-native) searchentry:disabled {
  color: @cu_text_muted;
  background-color: @cu_bg;
}

window:not(.delima-native) entry > progress > trough > progress,
window:not(.delima-native) searchentry > progress > trough > progress {
  border-color: @cu_accent;
}

window:not(.delima-native) text selection,
window:not(.delima-native) selection {
  background-color: @cu_accent;
  color: @cu_on_accent;
}

/* --- SearchBar & SpinButton --- */
window:not(.delima-native) searchbar > revealer > box {
  padding: 5px 8px;
  background-color: @cu_chrome;
  color: @cu_text;
  border-bottom: 1px solid @cu_border;
  box-shadow: none;
}

window:not(.delima-native) searchbar > revealer > box .close {
  min-width: 20px;
  min-height: 20px;
  padding: 2px;
  border-radius: 6px;
}

window:not(.delima-native) spinbutton:not(.vertical) {
  min-height: 22px;
  padding: 0;
  border-radius: 6px;
  border: 1px solid @cu_border;
  background-color: @cu_content;
  color: @cu_text;
  border-spacing: 0;
  box-shadow: none;
}

window:not(.delima-native) spinbutton:not(.vertical) > text {
  min-height: 22px;
  padding: 4px 8px;
}

window:not(.delima-native) spinbutton:not(.vertical) > button,
window:not(.delima-native) spinbutton:not(.vertical) > button.image-button.up,
window:not(.delima-native) spinbutton:not(.vertical) > button.image-button.down {
  min-width: 24px;
  min-height: 22px;
  padding: 2px 4px;
  margin: 0;
  border: none;
  border-left: 1px solid @cu_border;
  border-radius: 0;
  background-color: transparent;
  box-shadow: none;
}

window:not(.delima-native) spinbutton:not(.vertical) > button:last-child,
window:not(.delima-native) spinbutton:not(.vertical) > button.image-button.up:last-child,
window:not(.delima-native) spinbutton:not(.vertical) > button.image-button.down:last-child {
  border-radius: 0 5px 5px 0;
}

window:not(.delima-native) spinbutton:not(.vertical) > button:hover {
  background-color: @cu_hover;
}

window:not(.delima-native) spinbutton:focus-within {
  border-color: @cu_accent;
  outline: none;
  box-shadow: 0 0 0 2px alpha(@cu_accent, 0.22);
}

/* --- Linked controls: flush 1px seams, 6px outer corners --- */
window:not(.delima-native) .linked:not(.vertical) > button,
window:not(.delima-native) .linked:not(.vertical) > entry,
window:not(.delima-native) .linked:not(.vertical) > searchentry,
window:not(.delima-native) .linked:not(.vertical) > spinbutton,
window:not(.delima-native) .linked:not(.vertical) > menubutton > button,
window:not(.delima-native) .linked:not(.vertical) > dropdown > button,
window:not(.delima-native) .linked:not(.vertical) > combobox > box > button.combo {
  border-radius: 0;
  border: 1px solid @cu_border;
}

window:not(.delima-native) .linked:not(.vertical) > button:dir(ltr):not(:first-child),
window:not(.delima-native) .linked:not(.vertical) > button:dir(rtl):not(:last-child),
window:not(.delima-native) .linked:not(.vertical) > entry:dir(ltr):not(:first-child),
window:not(.delima-native) .linked:not(.vertical) > entry:dir(rtl):not(:last-child),
window:not(.delima-native) .linked:not(.vertical) > searchentry:dir(ltr):not(:first-child),
window:not(.delima-native) .linked:not(.vertical) > searchentry:dir(rtl):not(:last-child),
window:not(.delima-native) .linked:not(.vertical) > spinbutton:dir(ltr):not(:first-child),
window:not(.delima-native) .linked:not(.vertical) > spinbutton:dir(rtl):not(:last-child),
window:not(.delima-native) .linked:not(.vertical) > menubutton:dir(ltr):not(:first-child) > button,
window:not(.delima-native) .linked:not(.vertical) > menubutton:dir(rtl):not(:last-child) > button,
window:not(.delima-native) .linked:not(.vertical) > dropdown:dir(ltr):not(:first-child) > button,
window:not(.delima-native) .linked:not(.vertical) > dropdown:dir(rtl):not(:last-child) > button,
window:not(.delima-native) .linked:not(.vertical) > combobox:dir(ltr):not(:first-child) > box > button.combo,
window:not(.delima-native) .linked:not(.vertical) > combobox:dir(rtl):not(:last-child) > box > button.combo {
  margin-left: -1px;
}

window:not(.delima-native) .linked:not(.vertical) > button:dir(ltr):first-child,
window:not(.delima-native) .linked:not(.vertical) > button:dir(rtl):last-child,
window:not(.delima-native) .linked:not(.vertical) > entry:dir(ltr):first-child,
window:not(.delima-native) .linked:not(.vertical) > entry:dir(rtl):last-child,
window:not(.delima-native) .linked:not(.vertical) > searchentry:dir(ltr):first-child,
window:not(.delima-native) .linked:not(.vertical) > searchentry:dir(rtl):last-child,
window:not(.delima-native) .linked:not(.vertical) > spinbutton:dir(ltr):first-child,
window:not(.delima-native) .linked:not(.vertical) > spinbutton:dir(rtl):last-child,
window:not(.delima-native) .linked:not(.vertical) > menubutton:dir(ltr):first-child > button,
window:not(.delima-native) .linked:not(.vertical) > menubutton:dir(rtl):last-child > button,
window:not(.delima-native) .linked:not(.vertical) > dropdown:dir(ltr):first-child > button,
window:not(.delima-native) .linked:not(.vertical) > dropdown:dir(rtl):last-child > button,
window:not(.delima-native) .linked:not(.vertical) > combobox:dir(ltr):first-child > box > button.combo,
window:not(.delima-native) .linked:not(.vertical) > combobox:dir(rtl):last-child > box > button.combo {
  border-top-left-radius: 6px;
  border-bottom-left-radius: 6px;
}

window:not(.delima-native) .linked:not(.vertical) > button:dir(ltr):last-child,
window:not(.delima-native) .linked:not(.vertical) > button:dir(rtl):first-child,
window:not(.delima-native) .linked:not(.vertical) > entry:dir(ltr):last-child,
window:not(.delima-native) .linked:not(.vertical) > entry:dir(rtl):first-child,
window:not(.delima-native) .linked:not(.vertical) > searchentry:dir(ltr):last-child,
window:not(.delima-native) .linked:not(.vertical) > searchentry:dir(rtl):first-child,
window:not(.delima-native) .linked:not(.vertical) > spinbutton:dir(ltr):last-child,
window:not(.delima-native) .linked:not(.vertical) > spinbutton:dir(rtl):first-child,
window:not(.delima-native) .linked:not(.vertical) > menubutton:dir(ltr):last-child > button,
window:not(.delima-native) .linked:not(.vertical) > menubutton:dir(rtl):first-child > button,
window:not(.delima-native) .linked:not(.vertical) > dropdown:dir(ltr):last-child > button,
window:not(.delima-native) .linked:not(.vertical) > dropdown:dir(rtl):first-child > button,
window:not(.delima-native) .linked:not(.vertical) > combobox:dir(ltr):last-child > box > button.combo,
window:not(.delima-native) .linked:not(.vertical) > combobox:dir(rtl):first-child > box > button.combo {
  border-top-right-radius: 6px;
  border-bottom-right-radius: 6px;
}

window:not(.delima-native) .linked:not(.vertical) > button:only-child,
window:not(.delima-native) .linked:not(.vertical) > entry:only-child,
window:not(.delima-native) .linked:not(.vertical) > searchentry:only-child,
window:not(.delima-native) .linked:not(.vertical) > spinbutton:only-child,
window:not(.delima-native) .linked:not(.vertical) > menubutton:only-child > button,
window:not(.delima-native) .linked:not(.vertical) > dropdown:only-child > button,
window:not(.delima-native) .linked:not(.vertical) > combobox:only-child > box > button.combo {
  border-radius: 6px;
}

window:not(.delima-native) .linked.vertical > button,
window:not(.delima-native) .linked.vertical > entry,
window:not(.delima-native) .linked.vertical > searchentry,
window:not(.delima-native) .linked.vertical > spinbutton,
window:not(.delima-native) .linked.vertical > menubutton > button,
window:not(.delima-native) .linked.vertical > dropdown > button,
window:not(.delima-native) .linked.vertical > combobox > box > button.combo {
  border-radius: 0;
  border: 1px solid @cu_border;
}

window:not(.delima-native) .linked.vertical > button:not(:first-child),
window:not(.delima-native) .linked.vertical > entry:not(:first-child),
window:not(.delima-native) .linked.vertical > searchentry:not(:first-child),
window:not(.delima-native) .linked.vertical > spinbutton:not(:first-child),
window:not(.delima-native) .linked.vertical > menubutton:not(:first-child) > button,
window:not(.delima-native) .linked.vertical > dropdown:not(:first-child) > button,
window:not(.delima-native) .linked.vertical > combobox:not(:first-child) > box > button.combo {
  margin-top: -1px;
}

window:not(.delima-native) .linked.vertical > button:first-child,
window:not(.delima-native) .linked.vertical > entry:first-child,
window:not(.delima-native) .linked.vertical > searchentry:first-child,
window:not(.delima-native) .linked.vertical > spinbutton:first-child,
window:not(.delima-native) .linked.vertical > menubutton:first-child > button,
window:not(.delima-native) .linked.vertical > dropdown:first-child > button,
window:not(.delima-native) .linked.vertical > combobox:first-child > box > button.combo {
  border-top-left-radius: 6px;
  border-top-right-radius: 6px;
}

window:not(.delima-native) .linked.vertical > button:last-child,
window:not(.delima-native) .linked.vertical > entry:last-child,
window:not(.delima-native) .linked.vertical > searchentry:last-child,
window:not(.delima-native) .linked.vertical > spinbutton:last-child,
window:not(.delima-native) .linked.vertical > menubutton:last-child > button,
window:not(.delima-native) .linked.vertical > dropdown:last-child > button,
window:not(.delima-native) .linked.vertical > combobox:last-child > box > button.combo {
  border-bottom-left-radius: 6px;
  border-bottom-right-radius: 6px;
}

window:not(.delima-native) .linked.vertical > button:only-child,
window:not(.delima-native) .linked.vertical > entry:only-child,
window:not(.delima-native) .linked.vertical > searchentry:only-child,
window:not(.delima-native) .linked.vertical > spinbutton:only-child,
window:not(.delima-native) .linked.vertical > menubutton:only-child > button,
window:not(.delima-native) .linked.vertical > dropdown:only-child > button,
window:not(.delima-native) .linked.vertical > combobox:only-child > box > button.combo {
  border-radius: 6px;
}

/* --- DropDowns & ComboBoxes --- */
window:not(.delima-native) dropdown > button,
window:not(.delima-native) combobox > button,
window:not(.delima-native) combobox > box > button.combo {
  min-height: 20px;
  padding: 4px 10px;
  border-radius: 6px;
  border: 1px solid @cu_border;
  background-color: @cu_surface;
  background-image: none;
  color: @cu_text;
  box-shadow: none;
}

window:not(.delima-native) dropdown > button:hover,
window:not(.delima-native) combobox > button:hover,
window:not(.delima-native) combobox > box > button.combo:hover {
  background-color: @cu_hover;
}

/* Inside a closed `GtkDropDown`, the active row lives inside the button's
 * stack; prevent `row.activatable { min-height: 32px; }` from stretching the
 * dropdown (and any headerbar that holds it) to ~50px. */
window:not(.delima-native) dropdown > button row,
window:not(.delima-native) dropdown > button row.activatable,
window:not(.delima-native) combobox > button row,
window:not(.delima-native) combobox > button row.activatable {
  min-height: 0;
  padding: 0;
  border: none;
  border-radius: 0;
  background-color: transparent;
}

window:not(.delima-native) dropdown arrow,
window:not(.delima-native) combobox arrow {
  color: @cu_text_muted;
  min-width: 16px;
  min-height: 16px;
}

/* --- Popovers: a transparent shell, one painted contents box ---
 *
 * Adwaita paints the popover node itself *and* `> contents`, which produces a
 * double frame and a halo outside the visible menu: a popover's own allocation
 * includes its arrow/margin area, so a border or shadow on the shell draws a
 * faint jumbo rectangle around the menu. Every visual therefore lives on
 * `> contents`, and the shell stays a pure positioning node — the same split
 * `tupai` uses for `popover.tupai-context-menu`. */
window:not(.delima-native) popover,
window:not(.delima-native) popover.background,
window:not(.delima-native) popover.menu,
window:not(.delima-native) dropdown popover.menu,
window:not(.delima-native) combobox popover.menu {
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 0;
  margin: 0;
  outline: none;
}

window:not(.delima-native) popover > contents,
window:not(.delima-native) popover.menu > contents,
window:not(.delima-native) dropdown > popover > contents,
window:not(.delima-native) combobox > popover > contents {
  padding: 4px;
  border-radius: 6px;
  border: 1px solid @cu_border;
  background-color: @cu_surface;
  color: @cu_text;
  box-shadow: 0 8px 24px alpha(#000000, 0.28);
}

window:not(.delima-native) popover listview,
window:not(.delima-native) popover list {
  background-color: transparent;
  color: @cu_text;
}

/* Menu rows: Windows/KDE density. A popover is not a card, so its rows never
 * carry their own border or shadow; only hover/selection paints, and only
 * with a wash. Headerbar-qualified variants ensure `headerbar button` rules
 * never leak into a popover opened from a headerbar. */
window:not(.delima-native) popover modelbutton,
window:not(.delima-native) popover button,
window:not(.delima-native) popover button.image-button,
window:not(.delima-native) popover button.toggle,
window:not(.delima-native) headerbar popover modelbutton,
window:not(.delima-native) headerbar popover button,
window:not(.delima-native) headerbar popover button.image-button,
window:not(.delima-native) headerbar popover button.toggle,
window:not(.delima-native) popover list > row,
window:not(.delima-native) popover listview > row,
window:not(.delima-native) popover row.activatable {
  min-height: 22px;
  padding: 3px 10px;
  margin: 0;
  border: none;
  border-radius: 4px;
  box-shadow: none;
  background-image: none;
  background-color: transparent;
  color: @cu_text;
}

window:not(.delima-native) popover modelbutton:hover,
window:not(.delima-native) popover button:hover,
window:not(.delima-native) popover button.image-button:hover,
window:not(.delima-native) popover button.toggle:hover,
window:not(.delima-native) headerbar popover modelbutton:hover,
window:not(.delima-native) headerbar popover button:hover,
window:not(.delima-native) headerbar popover button.image-button:hover,
window:not(.delima-native) headerbar popover button.toggle:hover,
window:not(.delima-native) popover list > row:hover,
window:not(.delima-native) popover listview > row:hover,
window:not(.delima-native) popover row.activatable:hover {
  background-color: @cu_hover;
  color: @cu_text;
}

window:not(.delima-native) popover modelbutton:selected,
window:not(.delima-native) popover modelbutton:checked,
window:not(.delima-native) popover button:checked,
window:not(.delima-native) popover list > row:selected,
window:not(.delima-native) popover listview > row:selected,
window:not(.delima-native) popover row.activatable:selected {
  background-color: alpha(@cu_accent, 0.16);
  color: @cu_text;
}

window:not(.delima-native) popover separator {
  margin: 3px 6px;
  min-height: 1px;
  background-color: @cu_border;
}

/* --- Switches, Scales, Check/Radio, Progress, Scrollbars --- */
window:not(.delima-native) switch {
  background-image: none;
  background-color: @cu_switch_track;
  border: 1px solid @cu_border;
  border-radius: 9999px;
  box-shadow: none;
  color: transparent;
  padding: 3px;
  min-width: 32px;
  min-height: 12px;
}

window:not(.delima-native) headerbar switch {
  margin-top: 10px;
  margin-bottom: 10px;
}

window:not(.delima-native) switch:hover {
  background-color: shade(@cu_switch_track, 0.92);
}

window:not(.delima-native) switch:checked {
  background-image: none;
  background-color: @cu_accent;
  border-color: @cu_accent;
}

window:not(.delima-native) switch:checked:hover {
  background-image: none;
  background-color: @cu_accent_hover;
  border-color: @cu_accent_hover;
}

window:not(.delima-native) switch:disabled {
  background-color: alpha(@cu_switch_track, 0.45);
  border-color: @cu_border;
}

window:not(.delima-native) switch > image {
  opacity: 0;
  min-width: 1px;
  min-height: 1px;
}

window:not(.delima-native) switch > slider,
window:not(.delima-native) switch:checked > slider {
  min-width: 14px;
  min-height: 14px;
  margin: 0 1px;
  padding: 0;
  border: none;
  border-radius: 9999px;
  outline: none;
  background-image: none;
  background-color: #ffffff;
  box-shadow: 0 1px 1.5px alpha(#000000, 0.14);
}

window:not(.delima-native) switch:disabled > slider {
  background-color: @cu_text_muted;
}

window:not(.delima-native) switch:focus-visible {
  outline: 2px solid alpha(@cu_accent, 0.58);
  outline-offset: 2px;
}

window:not(.delima-native) scale {
  min-height: 10px;
  min-width: 10px;
  padding: 8px 6px;
}

window:not(.delima-native) scale > trough {
  min-height: 4px;
  min-width: 4px;
  border-radius: 9999px;
  background-color: @cu_switch_track;
  border: none;
  box-shadow: none;
}

window:not(.delima-native) scale > trough > highlight,
window:not(.delima-native) scale > trough > fill {
  background-color: @cu_accent;
  background-image: none;
  border-radius: 9999px;
  border: none;
}

window:not(.delima-native) scale > trough > slider {
  min-width: 14px;
  min-height: 14px;
  margin: -5px;
  padding: 0;
  border-radius: 9999px;
  background-color: @cu_on_accent;
  background-image: none;
  border: 1px solid @cu_accent;
  box-shadow: 0 1px 2px alpha(#000000, 0.24);
}

window:not(.delima-native) scale:hover > trough > slider,
window:not(.delima-native) scale:active > trough > slider {
  background-color: @cu_on_accent;
  border-color: @cu_accent_hover;
}

window:not(.delima-native) scale:disabled > trough > slider {
  background-color: @cu_surface;
  border-color: @cu_border;
}

window:not(.delima-native) scale:focus-visible > trough > slider {
  outline: 2px solid alpha(@cu_accent, 0.58);
  outline-offset: 1px;
}

window:not(.delima-native) scale > marks {
  color: @cu_text_muted;
}

window:not(.delima-native) scale > marks indicator {
  background-color: @cu_border_strong;
  min-height: 5px;
  min-width: 1px;
}

window:not(.delima-native) scale.vertical > marks indicator {
  min-height: 1px;
  min-width: 5px;
}

window:not(.delima-native) checkbutton,
window:not(.delima-native) radiobutton {
  padding: 2px;
  border-radius: 5px;
}

window:not(.delima-native) checkbutton check,
window:not(.delima-native) checkbutton radio,
window:not(.delima-native) radiobutton radio {
  min-width: 16px;
  min-height: 16px;
  padding: 0;
  border: 1px solid @cu_border_strong;
  background-color: @cu_surface;
  background-image: none;
  box-shadow: none;
}

window:not(.delima-native) checkbutton check {
  border-radius: 4px;
}

window:not(.delima-native) checkbutton radio,
window:not(.delima-native) radiobutton radio {
  border-radius: 9999px;
}

window:not(.delima-native) checkbutton check:hover,
window:not(.delima-native) checkbutton radio:hover,
window:not(.delima-native) radiobutton radio:hover {
  border-color: @cu_accent;
}

window:not(.delima-native) checkbutton check:checked,
window:not(.delima-native) checkbutton check:indeterminate,
window:not(.delima-native) checkbutton radio:checked,
window:not(.delima-native) checkbutton radio:indeterminate,
window:not(.delima-native) radiobutton radio:checked,
window:not(.delima-native) radiobutton radio:indeterminate {
  background-image: none;
  background-color: @cu_accent;
  border-color: @cu_accent;
  color: @cu_on_accent;
  box-shadow: none;
}

window:not(.delima-native) checkbutton:focus-visible,
window:not(.delima-native) radiobutton:focus-visible,
window:not(.delima-native) checkbutton check:focus-visible,
window:not(.delima-native) checkbutton radio:focus-visible,
window:not(.delima-native) radiobutton radio:focus-visible {
  outline: 2px solid alpha(@cu_accent, 0.58);
  outline-offset: 1px;
}

window:not(.delima-native) progressbar > trough,
window:not(.delima-native) progressbar.horizontal > trough {
  min-height: 5px;
  border-radius: 9999px;
  background-color: alpha(@cu_text, 0.16);
  border: none;
  box-shadow: none;
}

window:not(.delima-native) progressbar.vertical > trough {
  min-width: 5px;
}

window:not(.delima-native) progressbar > trough > progress,
window:not(.delima-native) progressbar.horizontal > trough > progress {
  min-height: 5px;
  border-radius: 9999px;
  background-color: @cu_accent;
  background-image: none;
  border: none;
  box-shadow: none;
}

window:not(.delima-native) progressbar.vertical > trough > progress {
  min-width: 5px;
}

window:not(.delima-native) levelbar > trough > block:not(.empty),
window:not(.delima-native) levelbar > trough > block.high {
  border-color: @cu_accent;
  background-color: @cu_accent;
}

window:not(.delima-native) scrollbar > range > trough {
  margin: 2px;
  background-color: transparent;
}

window:not(.delima-native) scrollbar > range > trough > slider {
  background-color: alpha(@cu_text_muted, 0.55);
  min-width: 6px;
  min-height: 6px;
  border-radius: 4px;
  border: none;
  box-shadow: none;
  outline: none;
  margin: 0;
  padding: 0;
}

window:not(.delima-native) scrollbar > range > trough > slider:hover {
  background-color: @cu_text_muted;
}

window:not(.delima-native) scrollbar > range > trough > slider:active {
  background-color: @cu_accent;
}

/* --- Dialogs: standalone windows paint, in-window modals do not ---
 *
 * libadwaita 1.10 presents an in-window `AdwDialog`/`AdwAboutDialog` as
 * `dialog-host > dialog.background`, sized to the FULL parent window, holding
 * `floating-sheet > dimming` and `floating-sheet > sheet`. A bare `dialog`
 * selector therefore painted the whole parent window solid, hiding the
 * application behind the dimming scrim. Only a standalone dialog *window* may
 * paint a background: the in-window host nodes are forced transparent, the
 * scrim keeps showing the window underneath, and `sheet` carries the frame.
 */
/* `window.dialog` is GTK3's message dialog; libadwaita 1.10 tags a standalone
 * `AdwDialog` toplevel `window.dialog-window` (verified in the node dump). Both
 * are real windows and may paint. */
window.dialog:not(.delima-native),
window.dialog-window:not(.delima-native) {
  border-radius: 0;
  box-shadow: none;
  background-color: @cu_bg;
  color: @cu_text;
}

window:not(.delima-native) dialog-host > dialog,
window:not(.delima-native) dialog-host > dialog.background {
  background: none;
  background-color: transparent;
  border: none;
  box-shadow: none;
}

/* Adwaita's sheet is a 15px lozenge with a white 1px inner outline; the
 * semi-boxy family is 8px with the palette hairline. */
window:not(.delima-native) floating-sheet > sheet,
window:not(.delima-native) dialog-host > dialog sheet {
  border-radius: 8px;
  border: 1px solid @cu_border;
  background-color: @cu_bg;
  color: @cu_text;
}

window:not(.delima-native) .response-area > button,
window:not(.delima-native) .dialog-action-area > button {
  min-height: 22px;
  padding: 5px 14px;
  border-radius: 6px;
}

window:not(.delima-native) list > row,
window:not(.delima-native) row.activatable {
  min-height: 32px;
  border-radius: 6px;
}

window:not(.delima-native) row:selected,
window:not(.delima-native) row:selected:hover,
window:not(.delima-native) flowbox > flowboxchild:selected,
window:not(.delima-native) gridview > child:selected {
  background-color: @cu_accent_soft;
  color: @cu_text;
  border-radius: 6px;
}

window:not(.delima-native) flowbox > flowboxchild,
window:not(.delima-native) gridview > child {
  border-radius: 6px;
}

/* --- Boxed lists, EntryRow, SpinRow & Preferences ---
 *
 * libadwaita gives `list.boxed-list`, `list.content` and a separate
 * `list.boxed-list-separate > row` a 12px radius with a layered shadow, and
 * pads every action row to 50px of content. An external preference page or an
 * about dialog's "What's New"/"Website" links then reads as oversized next to
 * tupai's 6px cards, so the card and its rows take the same radius family and
 * a Windows/KDE row height. */
window:not(.delima-native) list.boxed-list,
window:not(.delima-native) list.content,
window:not(.delima-native) list.boxed-list-separate > row {
  border-radius: 6px;
  border: 1px solid @cu_border;
  background-color: @cu_surface;
  color: @cu_text;
  box-shadow: none;
}

/* Measured: this literal is the row's rendered allocation (34px), against
 * Adwaita's ~50px. The inner header box below renders 29px, so this floor is
 * what decides the row, not the content. */
window:not(.delima-native) list.boxed-list > row,
window:not(.delima-native) list.content > row {
  min-height: 34px;
  border-radius: 0;
  border-bottom: 1px solid @cu_border;
}

/* Rows nest inside the 6px card outline: 6 - 1px border = 5px on the ends. */
window:not(.delima-native) list.boxed-list > row:first-child,
window:not(.delima-native) list.content > row:first-child {
  border-radius: 5px 5px 0 0;
}

window:not(.delima-native) list.boxed-list > row:last-child,
window:not(.delima-native) list.content > row:last-child {
  border-radius: 0 0 5px 5px;
  border-bottom: none;
}

window:not(.delima-native) list.boxed-list > row:first-child:last-child,
window:not(.delima-native) list.content > row:first-child:last-child {
  border-radius: 5px;
  border-bottom: none;
}

/* Adwaita's action-row box is 50px of content with 6px of margin around the
 * title stack. `min-height` is the *content* box in GTK, so the row's 34px is
 * reached as 29 (this box: 21 content + 4+4 padding) + 2+2 row padding + the
 * 1px separator. Asking for 32px of content would render a 45px row and leave
 * the row's own `min-height` inert. */
window:not(.delima-native) row.activatable > box.header,
window:not(.delima-native) list.boxed-list > row > box.header,
window:not(.delima-native) list.content > row > box.header {
  min-height: 21px;
  padding-top: 4px;
  padding-bottom: 4px;
}

/* Adwaita stacks 6px of margin above and below the title/subtitle box, which
 * alone adds 12px to a one-line row and pushes the header box past the row's
 * 29px content floor. The 4px header padding already keeps the text off the
 * row edge. */
window:not(.delima-native) row.activatable > box.header > box.title,
window:not(.delima-native) list.boxed-list > row > box.header > box.title,
window:not(.delima-native) list.content > row > box.header > box.title {
  margin-top: 0;
  margin-bottom: 0;
}

window:not(.delima-native) row.entry > box.header,
window:not(.delima-native) row.spin > box.header {
  min-height: 24px;
  padding-top: 3px;
  padding-bottom: 3px;
}

window:not(.delima-native) row.entry > box.header > .editable-area {
  padding: 0 4px;
  min-height: 24px;
}

window:not(.delima-native) row.entry > box.header > .editable-area > .edit-icon,
window:not(.delima-native) row.entry > box.header > .editable-area > .indicator {
  min-width: 18px;
  min-height: 18px;
  padding: 2px;
}

window:not(.delima-native) row.entry.focused,
window:not(.delima-native) row.spin.focused {
  outline: 2px solid alpha(@cu_accent, 0.58);
  outline-offset: -2px;
}

/* Adwaita gives `row.spin spinbutton > button` `min-height: 30px; margin: 10px 2px`
 * (50px tall!). Compacting the +/- buttons keeps `AdwSpinRow` aligned with
 * the 34–36px `boxed-list` row height. */
window:not(.delima-native) row.spin spinbutton {
  min-height: 24px;
  padding: 0;
  border: none;
  background-color: transparent;
  box-shadow: none;
}

window:not(.delima-native) row.spin spinbutton > text {
  min-height: 20px;
  padding: 0 4px;
}

window:not(.delima-native) row.spin spinbutton > button,
window:not(.delima-native) row.spin spinbutton > button.image-button.up,
window:not(.delima-native) row.spin spinbutton > button.image-button.down,
window:not(.delima-native) row.spin spinbutton > button.image-button.up:last-child,
window:not(.delima-native) row.spin spinbutton > button.image-button.down:last-child {
  min-width: 24px;
  min-height: 24px;
  padding: 2px;
  margin: 2px;
  border-radius: 5px;
  border: 1px solid @cu_border;
  background-color: @cu_content;
  color: @cu_text;
}

window:not(.delima-native) row.button > box {
  min-height: 28px;
}

window:not(.delima-native) preferencespage > scrolledwindow > viewport > clamp > box {
  margin: 14px 12px;
  border-spacing: 14px;
}

window:not(.delima-native) preferencesgroup > box {
  border-spacing: 6px;
}

window:not(.delima-native) preferencesgroup > box > box.header {
  margin-bottom: 4px;
}

window:not(.delima-native) preferencesgroup > box > box.single-line {
  min-height: 26px;
}

window:not(.delima-native) preferencesgroup > box > box.header .title {
  font-weight: bold;
  color: @cu_text;
}

window:not(.delima-native) preferencesgroup > box > box.header .description {
  color: @cu_text_muted;
}

/* --- Sidebars & ActionBars --- */
window:not(.delima-native) .sidebar-pane {
  background-color: @cu_chrome;
  color: @cu_text;
}

window:not(.delima-native) .navigation-sidebar > row,
window:not(.delima-native) .navigation-sidebar row {
  min-height: 26px;
  padding: 4px 8px;
  margin: 1px 6px;
  border-radius: 6px;
}

window:not(.delima-native) .navigation-sidebar > row:selected,
window:not(.delima-native) .navigation-sidebar row:selected {
  background-color: @cu_accent;
  color: @cu_on_accent;
}

window:not(.delima-native) actionbar > revealer > box {
  background-color: @cu_chrome;
  color: @cu_text;
  border-top: 1px solid @cu_border;
  box-shadow: none;
  padding: 4px 8px;
}

/* --- Tabs: `AdwTabBar` and GTK3/GTK4 `GtkNotebook` --- */
window:not(.delima-native) tabbar .box {
  background-color: @cu_chrome;
  color: @cu_text;
  border-bottom: 1px solid @cu_border;
  box-shadow: none;
  padding: 0;
}

window:not(.delima-native) tabbar tabbox {
  min-height: 28px;
  padding: 3px 6px;
}

window:not(.delima-native) tabbar tabbox > tabboxchild {
  border-radius: 6px;
}

window:not(.delima-native) tabbar tab {
  min-height: 22px;
  padding: 2px 8px;
  border-radius: 6px;
  border: 1px solid transparent;
  background-color: transparent;
  color: @cu_text_muted;
}

window:not(.delima-native) tabbar tab:hover {
  background-color: @cu_hover;
  color: @cu_text;
}

window:not(.delima-native) tabbar tab:selected {
  background-color: @cu_surface;
  border-color: @cu_border;
  color: @cu_text;
  box-shadow: inset 0 -2px 0 @cu_accent;
}

window:not(.delima-native) tabbar tab indicator,
window:not(.delima-native) tabbar tabbox > revealer > indicator {
  min-height: 2px;
  border-radius: 2px;
  background-color: @cu_accent;
  background-image: none;
}

window:not(.delima-native) tabbar tab button.image-button {
  min-width: 16px;
  min-height: 16px;
  padding: 1px;
  margin: 0;
  border: none;
  border-radius: 6px;
  background-color: transparent;
}

window:not(.delima-native) tabbar tab button.image-button:hover {
  background-color: @cu_hover;
}

window:not(.delima-native) tabbar .start-action,
window:not(.delima-native) tabbar .end-action {
  padding: 3px 5px;
}

window:not(.delima-native) tabbar .start-action button,
window:not(.delima-native) tabbar .end-action button {
  min-height: 20px;
  padding: 2px 6px;
  margin: 0;
}

window:not(.delima-native) notebook,
window:not(.delima-native) notebook > stack {
  background-color: transparent;
  background-image: none;
  border: none;
}

window:not(.delima-native) notebook > header {
  background-color: @cu_chrome;
  border-bottom: 1px solid @cu_border;
  padding: 0 4px;
}

window:not(.delima-native) notebook > header > tabs > tab {
  min-height: 22px;
  padding: 4px 10px;
  border-radius: 5px;
  border: 1px solid transparent;
  background-color: transparent;
  color: @cu_text_muted;
}

window:not(.delima-native) notebook > header > tabs > tab:hover {
  background-color: @cu_hover;
  color: @cu_text;
}

window:not(.delima-native) notebook > header > tabs > tab:checked {
  background-color: @cu_surface;
  color: @cu_text;
  box-shadow: inset 0 -2px 0 @cu_accent;
}

window:not(.delima-native) notebook > header > tabs > tab button {
  min-width: 16px;
  min-height: 16px;
  padding: 1px;
  margin: 0;
  border: none;
  border-radius: 6px;
  background-color: transparent;
}

window:not(.delima-native) notebook > header > tabs > tab button:hover {
  background-color: @cu_hover;
}

/* --- Banners, Toasts, Floating Bars, Tooltips --- */
window:not(.delima-native) banner > revealer > widget {
  background-color: @cu_accent_soft;
  color: @cu_text;
  border-bottom: 1px solid @cu_border;
  padding: 4px 10px;
}

window:not(.delima-native) banner button {
  min-height: 20px;
  padding: 2px 10px;
  border-radius: 6px;
}

window:not(.delima-native) toast {
  background-color: @cu_surface;
  color: @cu_text;
  border: 1px solid @cu_border;
  border-radius: 6px;
  box-shadow: 0 6px 18px alpha(#000000, 0.28);
  padding: 4px 10px;
  margin: 10px;
}

window:not(.delima-native) toast button {
  min-height: 20px;
  padding: 2px 8px;
  border-radius: 5px;
}

window:not(.delima-native) .floating-bar {
  background-color: @cu_surface;
  color: @cu_text;
  border: 1px solid @cu_border;
  border-radius: 6px;
  box-shadow: none;
  padding: 2px 6px;
}

window:not(.delima-native) tooltip,
window:not(.delima-native) tooltip.background {
  background-color: @cu_surface;
  color: @cu_text;
  border: 1px solid @cu_border;
  border-radius: 6px;
  box-shadow: 0 4px 12px alpha(#000000, 0.28);
  padding: 4px 8px;
}

/* --- GTK3 Specifics: TreeView, ColumnView, MenuBar, Menu, Paned --- */
window:not(.delima-native) treeview.view,
window:not(.delima-native) columnview.view {
  background-color: @cu_content;
  color: @cu_text;
}

window:not(.delima-native) treeview.view > header > button,
window:not(.delima-native) columnview > header > button {
  min-height: 22px;
  padding: 3px 8px;
  border-radius: 0;
  border: none;
  border-bottom: 1px solid @cu_border;
  border-right: 1px solid @cu_border;
  background-color: @cu_chrome;
  color: @cu_text_muted;
  box-shadow: none;
}

window:not(.delima-native) treeview.view > header > button:last-child,
window:not(.delima-native) columnview > header > button:last-child {
  border-right: none;
}

window:not(.delima-native) treeview.view > header > button:hover,
window:not(.delima-native) columnview > header > button:hover {
  background-color: @cu_hover;
  color: @cu_text;
}

window:not(.delima-native) treeview.view:selected,
window:not(.delima-native) treeview.view:selected:focus,
window:not(.delima-native) treeview.view row:selected,
window:not(.delima-native) columnview > listview > row:selected {
  background-color: @cu_accent_soft;
  color: @cu_text;
}

window:not(.delima-native) menubar {
  background-color: @cu_chrome;
  color: @cu_text;
  border-bottom: 1px solid @cu_border;
  padding: 2px 4px;
  box-shadow: none;
}

window:not(.delima-native) menubar > menuitem {
  min-height: 20px;
  padding: 3px 8px;
  border-radius: 4px;
  color: @cu_text;
  background-color: transparent;
}

window:not(.delima-native) menubar > menuitem:hover {
  background-color: @cu_hover;
  color: @cu_text;
}

window:not(.delima-native) menu {
  background-color: @cu_surface;
  color: @cu_text;
  border: 1px solid @cu_border;
  border-radius: 6px;
  padding: 4px;
}

window:not(.delima-native) menu > menuitem {
  min-height: 22px;
  padding: 3px 10px;
  border-radius: 4px;
  color: @cu_text;
}

window:not(.delima-native) menu > menuitem:hover {
  background-color: @cu_hover;
  color: @cu_text;
}

window:not(.delima-native) menu > separator {
  min-height: 1px;
  margin: 3px 6px;
  background-color: @cu_border;
}

window:not(.delima-native) paned > separator {
  min-width: 1px;
  min-height: 1px;
  background-color: @cu_border;
  background-image: none;
}

window:not(.delima-native) paned > separator.wide {
  min-width: 4px;
  min-height: 4px;
  background-color: @cu_border;
}

/* --- Window controls (GTK4/Libadwaita `windowcontrols`, GTK3 titlebuttons) ---
 *
 * Adwaita draws each of Min/Max/Close as its own gray disc: a 9999px
 * `background-color` on the button in older themes, and in libadwaita 1.4+ a
 * `border-radius: 100%` pill behind the icon (`windowcontrols > button >
 * image`). Three floating blobs next to tupai's single outlined segmented
 * group is exactly the mismatch this block removes. Both layers are reset
 * below, so the segments read as one control.
 *
 * Adwaita's rules are class selectors (`.circular`, `.image-button`,
 * `.titlebutton`), so the reset repeats the class-qualified forms: a bare
 * `windowcontrols > button` loses the specificity contest. `.circular` is only
 * reset under `windowcontrols`/`titlebutton`, never globally, so avatars and
 * round badges keep their shape. `border-spacing: 0` removes libadwaita's 3px
 * gap so the segments are flush inside the single outline. */
window:not(.delima-native) windowcontrols {
  background-image: none;
  background-color: transparent;
  border: 1px solid @cu_border;
  border-radius: 6px;
  border-spacing: 0;
  padding: 0;
  box-shadow: none;
}

/* libadwaita always instantiates both sides and tags the unused one `.empty`
 * (`start empty` in the node dump); that placeholder must not draw a stray
 * 1px box next to the real group. `:empty` is not a GTK pseudo-class. */
window:not(.delima-native) windowcontrols.empty {
  margin: 0;
  border: none;
  border-spacing: 0;
}

/* On the start side, `icon:minimize,maximize,close` places only the app logo
 * (`image.icon`) inside `windowcontrols.start`: drop its group border so the
 * app icon sits cleanly without a box, and override libadwaita's 9px `.icon`
 * margin which otherwise stretches the headerbar past 44px. */
window:not(.delima-native) windowcontrols.start {
  border: none;
  border-radius: 0;
}

window:not(.delima-native) windowcontrols > .icon,
window:not(.delima-native) headerbar windowcontrols > .icon,
window:not(.delima-native) windowcontrols > image.icon,
window:not(.delima-native) headerbar windowcontrols > image.icon {
  margin: 0;
  padding: 3px 6px 3px 2px;
  min-width: 16px;
  min-height: 16px;
  -gtk-icon-size: 16px;
}

/* Adwaita lets the group fill the headerbar's full height, so a 22px outline
 * stretches into a tall slab. Equal 9px top/bottom margins keep the segments
 * centred and <= 28px even when a third-party bar grows slightly taller. */
window:not(.delima-native) headerbar > windowhandle > box > windowcontrols,
window:not(.delima-native) headerbar > windowhandle > box > box.start > windowcontrols,
window:not(.delima-native) headerbar > windowhandle > box > box.end > windowcontrols,
window:not(.delima-native) headerbar windowcontrols {
  margin-top: 8px;
  margin-bottom: 8px;
}

/* The `headerbar windowcontrols > button` forms exist for specificity alone.
 * The calm `headerbar button` margins above are `(0,1,3)`; a bare
 * `windowcontrols > button` is also `(0,1,3)` and would only win on source
 * order, while the four-element form is `(0,1,4)` and wins outright. Without it
 * the segments get a 10px vertical gap and stop nesting in the group outline.
 *
 * Keep every segment at Tupai's 30x26 hit box on a flat 0px base radius:
 * the outer 1px windowcontrols border supplies the 6px capsule, first/last
 * segments round themselves to 5px inside it, and dividers stay straight.
 * libadwaita 1.10 leaves `windowcontrols > button > image` with 4px padding
 * and `border-radius: 100%`, which inflates the group past 28px. The image
 * override below zeroes all of that. */
window:not(.delima-native) windowcontrols > button,
window:not(.delima-native) windowcontrols > button.circular,
window:not(.delima-native) windowcontrols > button.titlebutton,
window:not(.delima-native) windowcontrols > button.image-button,
window:not(.delima-native) headerbar windowcontrols > button,
window:not(.delima-native) headerbar windowcontrols > button.circular,
window:not(.delima-native) headerbar windowcontrols > button.titlebutton,
window:not(.delima-native) headerbar windowcontrols > button.image-button,
window:not(.delima-native) headerbar button.titlebutton,
window:not(.delima-native) headerbar button.titlebutton.circular,
window:not(.delima-native) headerbar button.titlebutton.image-button,
window:not(.delima-native) headerbar button.titlebutton.minimize,
window:not(.delima-native) headerbar button.titlebutton.maximize,
window:not(.delima-native) headerbar button.titlebutton.close {
  background-image: none;
  background-color: transparent;
  border: none;
  border-radius: 0;
  box-shadow: none;
  min-width: 30px;
  min-height: 26px;
  padding: 0;
  margin: 0;
  color: @cu_text_muted;
  transition: background-color 120ms ease-out, color 120ms ease-out;
}

/* GTK4 windowcontrols segments live inside the 6px outer capsule, so their
 * corner radius is 5px (6px radius - 1px border). Inner segments stay flat. */
window:not(.delima-native) windowcontrols > button:first-child,
window:not(.delima-native) windowcontrols > button.circular:first-child,
window:not(.delima-native) windowcontrols > button.titlebutton:first-child,
window:not(.delima-native) windowcontrols > button.image-button:first-child,
window:not(.delima-native) headerbar windowcontrols > button:first-child,
window:not(.delima-native) headerbar windowcontrols > button.circular:first-child,
window:not(.delima-native) headerbar windowcontrols > button.titlebutton:first-child,
window:not(.delima-native) headerbar windowcontrols > button.image-button:first-child {
  border-radius: 5px 0 0 5px;
}

window:not(.delima-native) windowcontrols > button:last-child,
window:not(.delima-native) windowcontrols > button.circular:last-child,
window:not(.delima-native) windowcontrols > button.titlebutton:last-child,
window:not(.delima-native) windowcontrols > button.image-button:last-child,
window:not(.delima-native) headerbar windowcontrols > button:last-child,
window:not(.delima-native) headerbar windowcontrols > button.circular:last-child,
window:not(.delima-native) headerbar windowcontrols > button.titlebutton:last-child,
window:not(.delima-native) headerbar windowcontrols > button.image-button:last-child {
  border-radius: 0 5px 5px 0;
}

window:not(.delima-native) windowcontrols > button:only-child,
window:not(.delima-native) windowcontrols > button.circular:only-child,
window:not(.delima-native) windowcontrols > button.titlebutton:only-child,
window:not(.delima-native) windowcontrols > button.image-button:only-child,
window:not(.delima-native) headerbar windowcontrols > button:only-child,
window:not(.delima-native) headerbar windowcontrols > button.circular:only-child,
window:not(.delima-native) headerbar windowcontrols > button.titlebutton:only-child,
window:not(.delima-native) headerbar windowcontrols > button.image-button:only-child {
  border-radius: 5px;
}

/* GTK3 packs `button.titlebutton` without a `windowcontrols` border wrapper;
 * give it the matching 8px vertical centring, zero horizontal margin, and
 * top/bottom hairline across direct and nested `box.left` / `box.right`.
 * Minimal GTK3 `GtkBox` spacing is 6px in C, so adjacent titlebuttons pull
 * together with a -6px inline margin below; the endpoints carry the capsule
 * radius and outer vertical borders while middle segments stay flat and
 * divided by a single 1px left hairline. */
window:not(.delima-native) headerbar > button.titlebutton,
window:not(.delima-native) headerbar > button.titlebutton.minimize,
window:not(.delima-native) headerbar > button.titlebutton.maximize,
window:not(.delima-native) headerbar > button.titlebutton.close,
window:not(.delima-native) headerbar > button.titlebutton.image-button,
window:not(.delima-native) headerbar > button.titlebutton.circular,
window:not(.delima-native) headerbar > box > button.titlebutton,
window:not(.delima-native) headerbar > box > button.titlebutton.minimize,
window:not(.delima-native) headerbar > box > button.titlebutton.maximize,
window:not(.delima-native) headerbar > box > button.titlebutton.close,
window:not(.delima-native) headerbar > box > button.titlebutton.image-button,
window:not(.delima-native) headerbar > box > button.titlebutton.circular,
window:not(.delima-native) headerbar > box.left > button.titlebutton,
window:not(.delima-native) headerbar > box.left > button.titlebutton.minimize,
window:not(.delima-native) headerbar > box.left > button.titlebutton.maximize,
window:not(.delima-native) headerbar > box.left > button.titlebutton.close,
window:not(.delima-native) headerbar > box.left > button.titlebutton.image-button,
window:not(.delima-native) headerbar > box.left > button.titlebutton.circular,
window:not(.delima-native) headerbar > box.right > button.titlebutton,
window:not(.delima-native) headerbar > box.right > button.titlebutton.minimize,
window:not(.delima-native) headerbar > box.right > button.titlebutton.maximize,
window:not(.delima-native) headerbar > box.right > button.titlebutton.close,
window:not(.delima-native) headerbar > box.right > button.titlebutton.image-button,
window:not(.delima-native) headerbar > box.right > button.titlebutton.circular,
window:not(.delima-native) headerbar box.left > button.titlebutton,
window:not(.delima-native) headerbar box.left > button.titlebutton.minimize,
window:not(.delima-native) headerbar box.left > button.titlebutton.maximize,
window:not(.delima-native) headerbar box.left > button.titlebutton.close,
window:not(.delima-native) headerbar box.left > button.titlebutton.image-button,
window:not(.delima-native) headerbar box.left > button.titlebutton.circular,
window:not(.delima-native) headerbar box.right > button.titlebutton,
window:not(.delima-native) headerbar box.right > button.titlebutton.minimize,
window:not(.delima-native) headerbar box.right > button.titlebutton.maximize,
window:not(.delima-native) headerbar box.right > button.titlebutton.close,
window:not(.delima-native) headerbar box.right > button.titlebutton.image-button,
window:not(.delima-native) headerbar box.right > button.titlebutton.circular,
window:not(.delima-native) headerbar box.left button.titlebutton,
window:not(.delima-native) headerbar box.left button.titlebutton.minimize,
window:not(.delima-native) headerbar box.left button.titlebutton.maximize,
window:not(.delima-native) headerbar box.left button.titlebutton.close,
window:not(.delima-native) headerbar box.left button.titlebutton.image-button,
window:not(.delima-native) headerbar box.left button.titlebutton.circular,
window:not(.delima-native) headerbar box.right button.titlebutton,
window:not(.delima-native) headerbar box.right button.titlebutton.minimize,
window:not(.delima-native) headerbar box.right button.titlebutton.maximize,
window:not(.delima-native) headerbar box.right button.titlebutton.close,
window:not(.delima-native) headerbar box.right button.titlebutton.image-button,
window:not(.delima-native) headerbar box.right button.titlebutton.circular {
  margin-top: 8px;
  margin-bottom: 8px;
  margin-left: 0;
  margin-right: 0;
  border-top: 1px solid @cu_border;
  border-bottom: 1px solid @cu_border;
  border-radius: 0;
}

/* GTK3 titlebuttons carry the 1px capsule border themselves (there is no
 * `windowcontrols` wrapper), so their outer corners use the full 6px radius:
 * left end `6px 0 0 6px`, right end `0 6px 6px 0`, lone button `6px`. */
window:not(.delima-native) headerbar > button.titlebutton:first-child,
window:not(.delima-native) headerbar > box > button.titlebutton:first-child,
window:not(.delima-native) headerbar > box.left > button.titlebutton:first-child,
window:not(.delima-native) headerbar > box.right > button.titlebutton:first-child,
window:not(.delima-native) headerbar box.left > button.titlebutton:first-child,
window:not(.delima-native) headerbar box.right > button.titlebutton:first-child,
window:not(.delima-native) headerbar box.left button.titlebutton:first-child,
window:not(.delima-native) headerbar box.right button.titlebutton:first-child,
window:not(.delima-native) headerbar > separator + button.titlebutton:not(:last-child),
window:not(.delima-native) headerbar > box > separator + button.titlebutton:not(:last-child),
window:not(.delima-native) headerbar box.left > separator + button.titlebutton:not(:last-child),
window:not(.delima-native) headerbar box.right > separator + button.titlebutton:not(:last-child),
window:not(.delima-native) headerbar box.left separator + button.titlebutton:not(:last-child),
window:not(.delima-native) headerbar box.right separator + button.titlebutton:not(:last-child) {
  border-left: 1px solid @cu_border;
  border-radius: 6px 0 0 6px;
}

window:not(.delima-native) headerbar > button.titlebutton:last-child,
window:not(.delima-native) headerbar > box > button.titlebutton:last-child,
window:not(.delima-native) headerbar > box.left > button.titlebutton:last-child,
window:not(.delima-native) headerbar > box.right > button.titlebutton:last-child,
window:not(.delima-native) headerbar box.left > button.titlebutton:last-child,
window:not(.delima-native) headerbar box.right > button.titlebutton:last-child,
window:not(.delima-native) headerbar box.left button.titlebutton:last-child,
window:not(.delima-native) headerbar box.right button.titlebutton:last-child {
  border-right: 1px solid @cu_border;
  border-radius: 0 6px 6px 0;
}

window:not(.delima-native) headerbar > button.titlebutton:only-child,
window:not(.delima-native) headerbar > button.titlebutton:first-child:last-child,
window:not(.delima-native) headerbar > box > button.titlebutton:only-child,
window:not(.delima-native) headerbar > box > button.titlebutton:first-child:last-child,
window:not(.delima-native) headerbar > box.left > button.titlebutton:only-child,
window:not(.delima-native) headerbar > box.left > button.titlebutton:first-child:last-child,
window:not(.delima-native) headerbar > box.right > button.titlebutton:only-child,
window:not(.delima-native) headerbar > box.right > button.titlebutton:first-child:last-child,
window:not(.delima-native) headerbar box.left > button.titlebutton:only-child,
window:not(.delima-native) headerbar box.left > button.titlebutton:first-child:last-child,
window:not(.delima-native) headerbar box.right > button.titlebutton:only-child,
window:not(.delima-native) headerbar box.right > button.titlebutton:first-child:last-child,
window:not(.delima-native) headerbar box.left button.titlebutton:only-child,
window:not(.delima-native) headerbar box.left button.titlebutton:first-child:last-child,
window:not(.delima-native) headerbar box.right button.titlebutton:only-child,
window:not(.delima-native) headerbar box.right button.titlebutton:first-child:last-child,
window:not(.delima-native) headerbar > separator + button.titlebutton:last-child,
window:not(.delima-native) headerbar > box > separator + button.titlebutton:last-child,
window:not(.delima-native) headerbar box.left > separator + button.titlebutton:last-child,
window:not(.delima-native) headerbar box.right > separator + button.titlebutton:last-child,
window:not(.delima-native) headerbar box.left separator + button.titlebutton:last-child,
window:not(.delima-native) headerbar box.right separator + button.titlebutton:last-child {
  border-left: 1px solid @cu_border;
  border-right: 1px solid @cu_border;
  border-radius: 6px;
}

/* One hairline between flush segments, exactly like tupai's
 * `.tupai-control-divider`: a 1px left edge painted only between neighbours,
 * so the group keeps its single outer outline and never grows stray borders
 * on its ends. */
window:not(.delima-native) windowcontrols > button + button,
window:not(.delima-native) windowcontrols > button.circular + button,
window:not(.delima-native) windowcontrols > button.titlebutton + button,
window:not(.delima-native) windowcontrols > button.image-button + button,
window:not(.delima-native) windowcontrols > button.titlebutton + button.titlebutton,
window:not(.delima-native) windowcontrols > button.image-button + button.image-button,
window:not(.delima-native) headerbar button.titlebutton + button.titlebutton {
  border-left: 1px solid @cu_border;
}

/* GTK3's `GtkHeaderBar` creates `box.left` and `box.right` with hardcoded
 * `GtkBox` spacing of 6px in C and ignores CSS `border-spacing`. Pull
 * adjacent GTK3 titlebuttons together by 6px so segments touch flush. */
window:not(.delima-native) headerbar > button.titlebutton + button.titlebutton:dir(ltr),
window:not(.delima-native) headerbar > box > button.titlebutton + button.titlebutton:dir(ltr),
window:not(.delima-native) headerbar > box.left > button.titlebutton + button.titlebutton:dir(ltr),
window:not(.delima-native) headerbar > box.right > button.titlebutton + button.titlebutton:dir(ltr),
window:not(.delima-native) headerbar box.left > button.titlebutton + button.titlebutton:dir(ltr),
window:not(.delima-native) headerbar box.right > button.titlebutton + button.titlebutton:dir(ltr),
window:not(.delima-native) headerbar box.left button.titlebutton + button.titlebutton:dir(ltr),
window:not(.delima-native) headerbar box.right button.titlebutton + button.titlebutton:dir(ltr) {
  margin-left: -6px;
}

window:not(.delima-native) headerbar > button.titlebutton + button.titlebutton:dir(rtl),
window:not(.delima-native) headerbar > box > button.titlebutton + button.titlebutton:dir(rtl),
window:not(.delima-native) headerbar > box.left > button.titlebutton + button.titlebutton:dir(rtl),
window:not(.delima-native) headerbar > box.right > button.titlebutton + button.titlebutton:dir(rtl),
window:not(.delima-native) headerbar box.left > button.titlebutton + button.titlebutton:dir(rtl),
window:not(.delima-native) headerbar box.right > button.titlebutton + button.titlebutton:dir(rtl),
window:not(.delima-native) headerbar box.left button.titlebutton + button.titlebutton:dir(rtl),
window:not(.delima-native) headerbar box.right button.titlebutton + button.titlebutton:dir(rtl) {
  margin-right: -6px;
}

/* The disc Adwaita paints behind the icon glyph. */
window:not(.delima-native) windowcontrols > button > image,
window:not(.delima-native) windowcontrols > button.circular > image,
window:not(.delima-native) windowcontrols > button.image-button > image,
window:not(.delima-native) headerbar windowcontrols > button > image,
window:not(.delima-native) headerbar windowcontrols > button.circular > image,
window:not(.delima-native) headerbar windowcontrols > button.image-button > image,
window:not(.delima-native) headerbar button.titlebutton > image,
window:not(.delima-native) headerbar button.titlebutton.minimize > image,
window:not(.delima-native) headerbar button.titlebutton.maximize > image,
window:not(.delima-native) headerbar button.titlebutton.close > image {
  background-image: none;
  background-color: transparent;
  border-radius: 0;
  box-shadow: none;
  -gtk-icon-size: 12px;
  min-height: 0;
  min-width: 0;
  margin: 0;
  padding: 0;
}

window:not(.delima-native) windowcontrols > button:hover,
window:not(.delima-native) windowcontrols > button.circular:hover,
window:not(.delima-native) windowcontrols > button.titlebutton:hover,
window:not(.delima-native) headerbar button.titlebutton:hover,
window:not(.delima-native) headerbar button.titlebutton.minimize:hover,
window:not(.delima-native) headerbar button.titlebutton.maximize:hover,
window:not(.delima-native) headerbar button.titlebutton.image-button:hover,
window:not(.delima-native) headerbar button.titlebutton.circular:hover {
  background-color: @cu_hover;
  color: @cu_text;
}

window:not(.delima-native) windowcontrols > button:hover > image,
window:not(.delima-native) windowcontrols > button.circular:hover > image,
window:not(.delima-native) headerbar button.titlebutton:hover > image,
window:not(.delima-native) headerbar button.titlebutton.minimize:hover > image,
window:not(.delima-native) headerbar button.titlebutton.maximize:hover > image,
window:not(.delima-native) headerbar button.titlebutton.close:hover > image {
  background-color: transparent;
}

window:not(.delima-native) windowcontrols > button:active,
window:not(.delima-native) windowcontrols > button.circular:active,
window:not(.delima-native) windowcontrols > button.titlebutton:active,
window:not(.delima-native) headerbar button.titlebutton:active,
window:not(.delima-native) headerbar button.titlebutton.minimize:active,
window:not(.delima-native) headerbar button.titlebutton.maximize:active,
window:not(.delima-native) headerbar button.titlebutton.image-button:active,
window:not(.delima-native) headerbar button.titlebutton.circular:active {
  background-color: @cu_active;
  color: @cu_text;
}

window:not(.delima-native) windowcontrols > button.close:hover,
window:not(.delima-native) windowcontrols > button.circular.close:hover,
window:not(.delima-native) windowcontrols > button.titlebutton.close:hover,
window:not(.delima-native) headerbar button.titlebutton.close:hover,
window:not(.delima-native) headerbar button.titlebutton.image-button.close:hover,
window:not(.delima-native) headerbar button.titlebutton.circular.close:hover {
  background-color: @cu_destructive;
  color: #ffffff;
}

window:not(.delima-native) windowcontrols > button.close:active,
window:not(.delima-native) windowcontrols > button.circular.close:active,
window:not(.delima-native) windowcontrols > button.titlebutton.close:active,
window:not(.delima-native) headerbar button.titlebutton.close:active,
window:not(.delima-native) headerbar button.titlebutton.image-button.close:active,
window:not(.delima-native) headerbar button.titlebutton.circular.close:active {
  background-color: @cu_destructive;
  color: #ffffff;
}

/* Deliberately round widgets keep their shape. Scoped like everything else so
 * DELIMA's own switches and avatars are decided by tupai, not here. */
window:not(.delima-native) .circular,
window:not(.delima-native) image.circular,
window:not(.delima-native) avatar,
window:not(.delima-native) switch,
window:not(.delima-native) switch > slider,
window:not(.delima-native) checkbutton radio,
window:not(.delima-native) radiobutton radio {
  border-radius: 9999px;
}
"#;

/// Builds the marker-bounded block for one palette.
#[must_use]
pub fn block(palette: &Palette) -> String {
    let mut css = String::with_capacity(RULES.len() + 2048);
    css.push_str(BEGIN);
    css.push('\n');
    css.push_str("/* Generated by delima-gtk-unity from appearance.conf.\n");
    css.push_str(" * Opaque by design: external GTK apps cannot draw DELIMA glass. */\n");

    // `@cu_*`, not `@cr_*`: `cr_*` belongs to tupai's own provider. Both are
    // loaded into the same display, so sharing the prefix let this block
    // redefine tupai's tokens for its own widgets.
    let _ = writeln!(css, "@define-color cu_bg {};", palette.bg);
    let _ = writeln!(css, "@define-color cu_content {};", palette.content);
    let _ = writeln!(css, "@define-color cu_chrome {};", palette.chrome);
    let _ = writeln!(css, "@define-color cu_surface {};", palette.surface);
    let _ = writeln!(css, "@define-color cu_text {};", palette.text);
    let _ = writeln!(css, "@define-color cu_text_muted {};", palette.text_muted);
    let _ = writeln!(css, "@define-color cu_border {};", palette.border);
    let _ = writeln!(
        css,
        "@define-color cu_border_strong {};",
        palette.border_strong
    );
    let _ = writeln!(css, "@define-color cu_hover {};", palette.hover);
    let _ = writeln!(css, "@define-color cu_active {};", palette.active);
    let _ = writeln!(
        css,
        "@define-color cu_switch_track {};",
        palette.switch_track
    );
    let _ = writeln!(css, "@define-color cu_destructive {};", palette.destructive);
    let _ = writeln!(css, "@define-color cu_accent {};", palette.accent);
    let _ = writeln!(
        css,
        "@define-color cu_accent_hover {};",
        palette.accent_hover
    );
    let _ = writeln!(
        css,
        "@define-color cu_accent_active {};",
        palette.accent_active
    );
    let _ = writeln!(css, "@define-color cu_on_accent {};", palette.on_accent);
    let _ = writeln!(css, "@define-color cu_accent_soft {};", palette.accent_soft);

    css.push_str("\n/* GTK4 / Libadwaita named colors. */\n");
    for (name, value) in [
        ("accent_color", &palette.accent),
        ("accent_bg_color", &palette.accent),
        ("accent_fg_color", &palette.on_accent),
        ("window_bg_color", &palette.bg),
        ("window_fg_color", &palette.text),
        ("view_bg_color", &palette.content),
        ("view_fg_color", &palette.text),
        ("headerbar_bg_color", &palette.chrome),
        ("headerbar_fg_color", &palette.text),
        ("headerbar_border_color", &palette.border),
        ("card_bg_color", &palette.surface),
        ("card_fg_color", &palette.text),
        ("popover_bg_color", &palette.surface),
        ("popover_fg_color", &palette.text),
        ("dialog_bg_color", &palette.bg),
        ("dialog_fg_color", &palette.text),
        ("sidebar_bg_color", &palette.chrome),
        ("sidebar_fg_color", &palette.text),
        ("destructive_color", &palette.destructive),
    ] {
        let _ = writeln!(css, "@define-color {name} {value};");
    }

    css.push_str("\n/* GTK3 named colors. */\n");
    for (name, value) in [
        ("theme_bg_color", &palette.bg),
        ("theme_fg_color", &palette.text),
        ("theme_base_color", &palette.content),
        ("theme_text_color", &palette.text),
        ("theme_selected_bg_color", &palette.accent),
        ("theme_selected_fg_color", &palette.on_accent),
        ("borders", &palette.border),
    ] {
        let _ = writeln!(css, "@define-color {name} {value};");
    }

    css.push_str(RULES);
    css.push_str(END);
    css
}

/// Replaces the managed region of `existing`, preserving everything outside it.
///
/// An unclosed `BEGIN` marker means the rest of the file is already inside the
/// managed region (a previous write was interrupted), so it is replaced up to
/// the end instead of appending a second, ambiguous marker pair.
#[must_use]
pub fn merge(existing: &str, block: &str) -> String {
    let without_legacy;
    let (existing, begin, end_marker) =
        if existing.contains(BEGIN) && existing.contains(LEGACY_BEGIN) {
            without_legacy = strip_region(existing, LEGACY_BEGIN, LEGACY_END);
            (without_legacy.as_str(), BEGIN, END)
        } else if existing.contains(BEGIN) {
            (existing, BEGIN, END)
        } else {
            (existing, LEGACY_BEGIN, LEGACY_END)
        };
    let block = block.trim_end_matches('\n');
    if let Some(start) = existing.find(begin) {
        let after_start = &existing[start..];
        let end = after_start
            .find(end_marker)
            .map(|offset| start + offset + end_marker.len());
        let mut merged = String::with_capacity(existing.len() + block.len());
        merged.push_str(&existing[..start]);
        merged.push_str(block);
        if let Some(end) = end {
            merged.push_str(&existing[end..]);
        }
        if !merged.ends_with('\n') {
            merged.push('\n');
        }
        return merged;
    }
    let mut merged = String::with_capacity(existing.len() + block.len() + 2);
    if !existing.is_empty() {
        merged.push_str(existing);
        if !existing.ends_with('\n') {
            merged.push('\n');
        }
    }
    merged.push_str(block);
    merged.push('\n');
    merged
}

/// Removes the managed region from `existing`, preserving everything outside it.
///
/// Used when the user turns the external GTK theme off: only the
/// `BEGIN … END` block and the blank separator lines around it disappear, so
/// hand-written CSS above or below the markers survives byte for byte. A
/// `BEGIN` without its `END` (an interrupted write) is stripped to the end of
/// the file, mirroring [`merge`].
///
/// The result is `""` when nothing but the managed block was in the file; the
/// caller deletes such a file instead of leaving an empty `gtk.css`.
#[must_use]
pub fn strip_managed_block(existing: &str) -> String {
    let current = strip_region(existing, BEGIN, END);
    strip_region(&current, LEGACY_BEGIN, LEGACY_END)
}

pub(crate) fn has_managed_block(existing: &str) -> bool {
    existing.contains(BEGIN) || existing.contains(LEGACY_BEGIN)
}

fn strip_region(existing: &str, begin: &str, end_marker: &str) -> String {
    let Some(start) = existing.find(begin) else {
        return existing.to_string();
    };
    let after_start = &existing[start..];
    let end = after_start
        .find(end_marker)
        .map(|offset| start + offset + end_marker.len())
        .unwrap_or(existing.len());

    let before = trim_trailing_blank_lines(&existing[..start]);
    let after = trim_leading_blank_lines(&existing[end..]);
    if before.is_empty() && after.is_empty() {
        return String::new();
    }
    let mut stripped = String::with_capacity(before.len() + after.len() + 2);
    stripped.push_str(before);
    if !before.is_empty() && !after.is_empty() {
        stripped.push('\n');
    }
    stripped.push_str(after);
    if !stripped.ends_with('\n') {
        stripped.push('\n');
    }
    stripped
}

/// Drops the blank lines a removed managed block leaves behind.
///
/// Only the trailing run of newlines/indentation goes: the last line of user
/// CSS keeps its content, and a file that was *only* separators becomes empty
/// so [`strip_managed_block`] can report it for deletion.
fn trim_trailing_blank_lines(text: &str) -> &str {
    let mut end = text.len();
    for (index, character) in text.char_indices().rev() {
        if matches!(character, '\n' | '\r' | ' ' | '\t') {
            end = index;
        } else {
            break;
        }
    }
    &text[..end]
}

/// Drops the leading blank lines left by a removed managed block.
fn trim_leading_blank_lines(text: &str) -> &str {
    let mut start = 0;
    for (index, character) in text.char_indices() {
        if matches!(character, '\n' | '\r' | ' ' | '\t') {
            start = index + character.len_utf8();
        } else {
            break;
        }
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::{
        BEGIN, END, LEGACY_BEGIN, LEGACY_END, block, has_managed_block, merge, strip_managed_block,
    };
    use crate::palette::Palette;
    use tupai::{AccentColor, Appearance, ColorScheme};

    fn palette(dark: bool, tinted: bool) -> Palette {
        Palette::resolve_with_system(
            &Appearance {
                color_scheme: if dark {
                    ColorScheme::Dark
                } else {
                    ColorScheme::Light
                },
                tinted_surfaces: tinted,
                ..Appearance::default()
            },
            dark,
        )
    }

    fn value<'a>(css: &'a str, token: &str) -> &'a str {
        css.lines()
            .find_map(|line| {
                let line = line.trim();
                let rest = line.strip_prefix("@define-color ")?;
                let (name, value) = rest.split_once(' ')?;
                (name == token).then(|| value.trim_end_matches(';'))
            })
            .unwrap_or_else(|| panic!("missing @define-color {token}"))
    }

    #[test]
    fn every_surface_is_an_opaque_hex_color() {
        for dark in [false, true] {
            for tinted in [false, true] {
                let css = block(&palette(dark, tinted));
                for token in [
                    "cu_bg",
                    "cu_content",
                    "cu_chrome",
                    "cu_surface",
                    "cu_hover",
                    "cu_active",
                ] {
                    let value = value(&css, token);
                    assert!(
                        value.len() == 7
                            && value.starts_with('#')
                            && value[1..].chars().all(|c| c.is_ascii_hexdigit()),
                        "{token} is not opaque hex: {value}"
                    );
                }
                // No *palette* color may be translucent: external apps cannot
                // draw DELIMA glass, so a translucent surface would composite against
                // whatever happens to be behind it. Shadows and hover washes
                // are the only alpha in the file and are not colors.
                for line in css.lines().filter(|line| line.contains("@define-color")) {
                    assert!(!line.contains("rgba("), "rgba color hole: {line}");
                    assert!(!line.contains("alpha("), "alpha color hole: {line}");
                }
            }
        }
    }

    #[test]
    fn surface_mode_never_makes_external_surfaces_translucent() {
        // External apps cannot draw DELIMA glass, so both surface modes must
        // produce the exact same opaque palette.
        let base = Appearance {
            color_scheme: ColorScheme::Dark,
            ..Appearance::default()
        };
        let mut rendered = Vec::new();
        for mode in tupai::SurfaceMode::ALL {
            let appearance = Appearance {
                surface_mode: mode,
                ..base.clone()
            };
            rendered.push(block(&Palette::resolve_with_system(&appearance, true)));
        }
        assert_eq!(rendered[0], rendered[1]);
    }

    #[test]
    fn emits_both_libadwaita_and_gtk3_named_colors() {
        let css = block(&palette(true, false));
        for token in [
            "accent_color",
            "accent_bg_color",
            "accent_fg_color",
            "window_bg_color",
            "window_fg_color",
            "view_bg_color",
            "view_fg_color",
            "headerbar_bg_color",
            "headerbar_fg_color",
            "headerbar_border_color",
            "card_bg_color",
            "card_fg_color",
            "popover_bg_color",
            "popover_fg_color",
            "dialog_bg_color",
            "dialog_fg_color",
            "sidebar_bg_color",
            "sidebar_fg_color",
            "destructive_color",
            "theme_bg_color",
            "theme_fg_color",
            "theme_base_color",
            "theme_text_color",
            "theme_selected_bg_color",
            "theme_selected_fg_color",
            "borders",
        ] {
            assert!(
                css.lines().any(|line| line
                    .trim_start()
                    .starts_with(&format!("@define-color {token} "))),
                "missing named color {token}"
            );
        }
    }

    #[test]
    fn named_colors_are_literal_opaque_values() {
        let css = block(&palette(true, true));
        for token in ["window_bg_color", "view_bg_color", "headerbar_bg_color"] {
            let value = value(&css, token);
            assert_eq!(value.len(), 7);
            assert!(value.starts_with('#'));
        }
        assert_eq!(value(&css, "window_bg_color"), value(&css, "cu_bg"));
        assert_eq!(value(&css, "view_bg_color"), value(&css, "cu_content"));
        assert_eq!(value(&css, "headerbar_bg_color"), value(&css, "cu_chrome"));
    }

    #[test]
    fn geometry_is_semi_boxy_and_preserves_round_widgets() {
        let css = block(&palette(true, false));
        for selector in [
            "window:not(.delima-native),",
            "window:not(.delima-native) headerbar,",
            "window:not(.delima-native) .card {",
            "window:not(.delima-native) button {",
            "window:not(.delima-native) entry,",
            "window:not(.delima-native) popover,",
            "dialog:not(.delima-native),",
            "window:not(.delima-native) list > row,",
        ] {
            assert!(css.contains(selector), "missing rule {selector}");
        }
        assert!(css.contains("border-radius: 8px;"));
        assert!(css.contains("border-radius: 6px;"));
        assert!(css.contains("border: 1px solid @cu_border;"));
        assert!(css.contains("border-bottom: 1px solid @cu_border;"));
        assert!(css.contains("window:not(.delima-native) .circular,"));
        assert!(css.contains("border-radius: 9999px;"));
    }

    #[test]
    fn chrome_geometry_is_compact() {
        let css = block(&palette(true, false));
        for rule in [
            "min-height: 44px;",
            "padding: 0 8px;",
            "padding: 4px 10px;",
            "padding: 4px 14px;",
            "padding: 4px 8px;",
            "-gtk-icon-size: 16px;",
            "-gtk-icon-size: 12px;",
            "min-width: 30px;",
            "min-height: 26px;",
            "margin-top: 8px;",
            "headerbar.default-decoration",
            "row.activatable",
            ".pill,",
            "button.pill",
            // libadwaita's inner box padding alone is 20px tall and would push
            // the bar past 44px, and its `padding-bottom: 6px` on a window
            // titlebar would lift the title out of centre.
            "headerbar > windowhandle > box,",
            "> headerbar.titlebar > windowhandle > box,",
            "headerbar windowcontrols.end {",
            "headerbar windowcontrols {",
        ] {
            assert!(css.contains(rule), "missing compact rule {rule}");
        }
    }

    /// Maximized, tiled and fullscreen windows own the screen edges: every
    /// corner of the `window` box and of its header bars must be square.
    #[test]
    fn maximized_and_fullscreen_windows_square_their_corners() {
        let css = block(&palette(true, false));
        let rule_after = |needle: &str| {
            let start = css
                .find(needle)
                .unwrap_or_else(|| panic!("missing rule {needle}"));
            let body = css[start..]
                .find('}')
                .unwrap_or_else(|| panic!("unterminated rule {needle}"));
            &css[start..start + body]
        };
        for state in [
            "maximized",
            "tiled",
            "tiled-top",
            "tiled-bottom",
            "tiled-left",
            "tiled-right",
            "fullscreen",
        ] {
            let window = format!("window:not(.delima-native).{state}");
            let body = rule_after(&window);
            assert!(
                body.contains("border-radius: 0;"),
                ".{state} keeps a rounded window corner"
            );
            assert!(
                body.contains("margin: 0;"),
                ".{state} keeps a window margin"
            );

            let bar = format!("window:not(.delima-native).{state} headerbar");
            let body = rule_after(&bar);
            assert!(
                body.contains("border-radius: 0;"),
                ".{state} carves its header bar corners"
            );
            assert!(
                body.contains("margin: 0;"),
                ".{state} offsets its header bar"
            );

            let decoration =
                format!("window:not(.delima-native).{state} headerbar.default-decoration");
            let body = rule_after(&decoration);
            assert!(
                body.contains("border-radius: 0;"),
                ".{state} carves its default decoration corners"
            );
        }
    }

    /// Unified compositor clipping owns the outer window shape; GTK paints no
    /// outer radius or shadow, while internal buttons stay rounded.
    #[test]
    fn outer_shell_is_square_while_inner_controls_keep_radius() {
        let css = block(&palette(true, false));
        let rule_body = |needle: &str| {
            let start = css
                .find(needle)
                .unwrap_or_else(|| panic!("missing rule {needle}"));
            let open = css[start..]
                .find('{')
                .unwrap_or_else(|| panic!("missing body {needle}"));
            let close = css[start + open..]
                .find('}')
                .unwrap_or_else(|| panic!("unterminated body {needle}"));
            &css[start + open..start + open + close]
        };

        let outer = rule_body(
            "window:not(.delima-native),\n\
             window.csd:not(.delima-native),\n\
             window.background:not(.delima-native),\n\
             window.maximized:not(.delima-native) {",
        );
        assert!(outer.contains("border-radius: 0;"));
        assert!(outer.contains("box-shadow: none;"));
        assert!(!outer.contains("border-radius: 8px;"));

        for selector in [
            "window:not(.delima-native) > decoration,\n\
             window.csd:not(.delima-native) > decoration,\n\
             window:not(.delima-native) decoration,\n\
             window:not(.delima-native) .titlebar {",
            "window:not(.delima-native) toolbarview > .top-bar,\n\
             window:not(.delima-native) toolbarview > .bottom-bar {",
            "window:not(.delima-native) headerbar,\n\
             window:not(.delima-native) headerbar.titlebar,",
        ] {
            let body = rule_body(selector);
            assert!(
                body.contains("border-radius: 0;"),
                "{selector} must square its outer corners"
            );
            assert!(
                body.contains("box-shadow: none;"),
                "{selector} must drop its outer shadow"
            );
        }

        // Internal controls keep a non-zero 6px radius.
        let button = rule_body("window:not(.delima-native) button {");
        assert!(button.contains("border-radius: 6px;"));
        assert!(!button.contains("border-radius: 0;"));

        let window_controls = rule_body("window:not(.delima-native) windowcontrols > button,");
        assert!(window_controls.contains("min-width: 30px;"));
        assert!(window_controls.contains("min-height: 26px;"));
        assert!(window_controls.contains("padding: 0;"));
        assert!(window_controls.contains("margin: 0;"));
        assert!(window_controls.contains("border: none;"));
        assert!(window_controls.contains("border-radius: 0;"));

        let window_control_image =
            rule_body("window:not(.delima-native) windowcontrols > button > image,");
        assert!(window_control_image.contains("padding: 0;"));
        assert!(window_control_image.contains("margin: 0;"));
        assert!(window_control_image.contains("border-radius: 0;"));
        assert!(window_control_image.contains("min-width: 0;"));
        assert!(window_control_image.contains("min-height: 0;"));

        // Flat headerbar app-icon/logo/menu controls have no frame at rest.
        for selector in [
            "window:not(.delima-native) headerbar button.image-button,",
            "window:not(.delima-native) headerbar button.flat,",
            "window:not(.delima-native) headerbar menubutton > button,",
            "window:not(.delima-native) windowcontrols.start > button {",
        ] {
            assert!(css.contains(selector), "missing flat selector {selector}");
        }
        let flat = rule_body("window:not(.delima-native) windowcontrols.start > button {");
        assert!(flat.contains("border: 1px solid transparent;"));
        assert!(flat.contains("background-color: transparent;"));
        assert!(flat.contains("box-shadow: none;"));
    }

    /// `[+]`, `[≡]`, `[>_]` and `- | □ | ×` must share one header height.
    #[test]
    fn header_controls_share_one_height() {
        let css = block(&palette(true, false));
        let body = {
            let start = css
                .find("window:not(.delima-native) headerbar button.image-button,")
                .expect("image-button parity rule");
            let end = css[start..].find('}').expect("terminated parity rule");
            &css[start..start + end]
        };
        assert!(body.contains("headerbar button.image-button"));
        assert!(body.contains("headerbar button.toggle"));
        assert!(body.contains("headerbar button.circular"));
        assert!(body.contains("min-height: 24px;"));
        assert!(body.contains("padding: 0 6px;"));
        assert!(body.contains("margin: 8px 0;"));
        let icon_rule = {
            let start = css
                .find("window:not(.delima-native) headerbar button > image,")
                .expect("headerbar icon size rule");
            let end = css[start..].find('}').expect("terminated icon size rule");
            &css[start..start + end]
        };
        assert!(icon_rule.contains("headerbar button.image-button > image"));
        assert!(icon_rule.contains("-gtk-icon-size: 16px;"));
        assert!(icon_rule.contains("min-width: 0;"));
        assert!(icon_rule.contains("min-height: 0;"));
        // The wrappers carry the 6px centring margin so they stay compact;
        // their inner buttons carry `margin: 0` so margins never double.
        let wrapper = {
            let start = css
                .find("window:not(.delima-native) headerbar menubutton,")
                .expect("menubutton wrapper rule");
            let end = css[start..].find('}').expect("terminated wrapper rule");
            &css[start..start + end]
        };
        assert!(wrapper.contains("margin: 8px 0;"));
        assert!(wrapper.contains("headerbar splitbutton,"));
        let inner = {
            let start = css
                .find("window:not(.delima-native) headerbar menubutton > button,")
                .expect("menubutton inner rule");
            let end = css[start..].find('}').expect("terminated inner rule");
            &css[start..start + end]
        };
        for selector in [
            "headerbar menubutton > button",
            "headerbar splitbutton > button",
            "headerbar dropdown > button",
        ] {
            assert!(
                inner.contains(selector),
                "missing header parity selector {selector}"
            );
        }
        assert!(inner.contains("margin: 0;"));
    }

    /// Every selector that paints is scoped away from DELIMA's own chrome.
    ///
    /// The block is installed at USER priority into every GTK process on a
    /// DELIMA desktop, so an unscoped rule would repaint tupai's transparent
    /// layer surfaces. This is a whole-file invariant, not a spot check: any
    /// rule at all that escapes `:not(.delima-native)` is a bug.
    #[test]
    fn every_rule_is_scoped_with_not_delima_native() {
        let css = block(&palette(true, false));
        // The generated block is flat (no `@media`, no nesting), so a selector
        // may span lines until `{` and its declarations run to the next `}`.
        let mut selector_count = 0;
        let mut pending = String::new();
        let mut in_block = false;
        let mut in_comment = false;
        for line in css.lines() {
            let line = line.trim();
            if in_comment {
                in_comment = !line.ends_with("*/");
                continue;
            }
            if line.starts_with("/*") {
                in_comment = !line.ends_with("*/");
                continue;
            }
            if line.starts_with("@define-color") || line.is_empty() {
                continue;
            }
            if in_block {
                in_block = !line.ends_with('}');
                continue;
            }
            if !pending.is_empty() {
                pending.push(' ');
            }
            pending.push_str(line);
            if !line.ends_with('{') {
                continue;
            }
            let head = pending
                .split_once('{')
                .map_or(pending.as_str(), |(head, _)| head);
            for part in head.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                selector_count += 1;
                assert!(
                    part.contains(":not(.delima-native)"),
                    "unscoped selector would leak into DELIMA's own chrome: {part}"
                );
                assert!(
                    part.starts_with("window:not(.delima-native)")
                        || part.starts_with("window.csd:not(.delima-native)")
                        || part.starts_with("window.background:not(.delima-native)")
                        || part.starts_with("window.maximized:not(.delima-native)")
                        || part.starts_with("window.dialog:not(.delima-native)")
                        || part.starts_with("window.dialog-window:not(.delima-native)"),
                    "selector is not rooted at an external window: {part}"
                );
            }
            pending.clear();
            in_block = !line.ends_with('}');
        }
        assert!(pending.is_empty(), "unterminated selector: {pending}");
        assert!(
            selector_count > 40,
            "parsed too few selectors: {selector_count}"
        );
    }

    #[test]
    fn dialogs_only_paint_standalone_windows() {
        let css = block(&palette(true, false));
        // A standalone dialog window may paint.
        assert!(css.contains(
            "window.dialog:not(.delima-native),\nwindow.dialog-window:not(.delima-native) {"
        ));

        // The in-window host is transparent, or the full-window
        // `dialog.background` node hides the app behind a solid slab.
        assert!(
            css.contains(
                "window:not(.delima-native) dialog-host > dialog,\n\
                 window:not(.delima-native) dialog-host > dialog.background {"
            ),
            "in-window dialog host must be reset"
        );
        assert!(css.contains("background-color: transparent;"));
        // The sheet is what paints, in the semi-boxy 8px family.
        assert!(css.contains(
            "window:not(.delima-native) floating-sheet > sheet,\n\
             window:not(.delima-native) dialog-host > dialog sheet {"
        ));
        assert!(css.contains("border-radius: 8px;"));
        // The old catch-all `dialog` selector is what caused the black window.
        assert!(
            !css.contains("\ndialog:not(.delima-native),"),
            "a bare `dialog` rule paints the full-window in-window host"
        );
    }

    #[test]
    fn boxed_lists_are_compact_cards() {
        let css = block(&palette(true, false));
        assert!(css.contains(
            "window:not(.delima-native) list.boxed-list,\n\
             window:not(.delima-native) list.content,\n\
             window:not(.delima-native) list.boxed-list-separate > row {"
        ));
        assert!(css.contains(
            "window:not(.delima-native) list.boxed-list > row,\n\
             window:not(.delima-native) list.content > row {"
        ));
        assert!(css.contains("box-shadow: none;"));
        // Nested radii inside the 6px card outline.
        assert!(css.contains("border-radius: 5px 5px 0 0;"));
        assert!(css.contains("border-radius: 0 0 5px 5px;"));
        assert!(css.contains(
            "window:not(.delima-native) list.boxed-list > row:first-child:last-child,\n\
             window:not(.delima-native) list.content > row:first-child:last-child {"
        ));
        assert!(css.contains("border-radius: 5px;"));
        assert!(css.contains("min-height: 34px;"));
    }

    /// The stylesheet parses cleanly *and* renders compact chrome.
    ///
    /// One test, not two: GTK is thread-affine, so a second test calling
    /// `gtk::init()` on another test thread panics regardless of locking.
    ///
    /// The rendered heights, not the `min-height` literals, are what a user
    /// sees: GTK's `min-height` is the content box, so padding and border are
    /// added on top. Measuring real widgets is the only way to catch a
    /// "compact" stylesheet that actually renders bigger than Adwaita.
    #[test]
    fn gtk4_parses_the_stylesheet_and_renders_compact_chrome() {
        use gtk::prelude::*;

        // CSS parsing needs GTK initialized; a headless build host has no
        // display, so the test reports the skip instead of failing.
        if gtk::init().is_err() {
            eprintln!("no display; skipping the GTK4 stylesheet test");
            return;
        }
        let errors = Rc::new(RefCell::new(Vec::new()));
        let provider = gtk::CssProvider::new();
        let collected = errors.clone();
        provider.connect_parsing_error(move |_, section, error| {
            collected.borrow_mut().push(format!("{section:?}: {error}"));
        });
        for dark in [false, true] {
            for tinted in [false, true] {
                provider.load_from_string(&block(&palette(dark, tinted)));
            }
        }
        assert!(
            errors.borrow().is_empty(),
            "GTK4 rejected the generated stylesheet: {:?}",
            errors.borrow()
        );

        // Above USER priority: GTK loads `$XDG_CONFIG_HOME/gtk-4.0/gtk.css`
        // (on a DELIMA desktop, this very stylesheet) at that priority, and the
        // measured geometry must come from *this* build, not from whatever the
        // developer last synced.
        let display = gtk::gdk::Display::default().expect("display");
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
        );

        let window = gtk::Window::new();
        window.set_default_size(500, 470);
        let bar = gtk::HeaderBar::new();
        window.set_titlebar(Some(&bar));
        let header_button = gtk::Button::from_icon_name("open-menu-symbolic");
        header_button.add_css_class("image-button");
        bar.pack_start(&header_button);
        let header_entry = gtk::Entry::new();
        header_entry.set_width_chars(8);
        bar.pack_end(&header_entry);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let entry = gtk::Entry::new();
        let button = gtk::Button::with_label("Go");
        let pill = gtk::Button::with_label("Pill");
        pill.add_css_class("pill");
        let list = gtk::ListBox::new();
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&gtk::Label::new(Some("row"))));
        list.append(&row);
        for widget in [
            entry.clone().upcast::<gtk::Widget>(),
            button.clone().upcast(),
            pill.clone().upcast(),
            list.clone().upcast(),
        ] {
            body.append(&widget);
        }
        window.set_child(Some(&body));
        window.present();

        let height = |widget: &gtk::Widget| widget.measure(gtk::Orientation::Vertical, -1).1;
        let measured = (
            height(bar.as_ref()),
            height(header_button.as_ref()),
            height(entry.as_ref()),
            height(button.as_ref()),
            height(pill.as_ref()),
            height(row.as_ref()),
        );
        let (bar_h, header_button_h, entry_h, button_h, pill_h, row_h) = measured;

        // Adwaita measures 47 / 34 / 34 / 34 / 44 / 22 on the same widgets.
        // The bar stays compact at 44px (43px content + 1px border).
        assert_eq!(bar_h, 44, "headerbar height (43px content + 1px border)");
        assert_eq!(
            header_button_h, 42,
            "headerbar image-button measured height with 8px margins"
        );
        assert_eq!(entry_h, 32, "entry height");
        assert_eq!(button_h, 30, "button height");
        assert_eq!(pill_h, 30, "pill height");
        assert_eq!(row_h, 36, "list row height");

        // Outer headerbar chrome is square (compositor clipping owns the
        // shape), while an ordinary internal button keeps its 6px radius.
        let (bar_w, _, bar_pixels) = render_widget(&bar).expect("headerbar renders");
        let bar_alpha = |x: usize, y: usize| bar_pixels[(y * bar_w + x) * 4 + 3];
        assert_eq!(bar_alpha(0, 0), 255, "headerbar top-left is square");
        assert_eq!(
            bar_alpha(bar_w - 1, 0),
            255,
            "headerbar top-right is square"
        );
        let (button_w, button_h_px, button_pixels) =
            render_widget(&button).expect("button renders");
        let button_alpha = |x: usize, y: usize| button_pixels[(y * button_w + x) * 4 + 3];
        assert!(
            button_alpha(0, 0) < 32,
            "internal buttons keep a non-zero 6px radius"
        );
        assert_eq!(
            button_alpha(button_w / 2, button_h_px / 2),
            255,
            "internal button body still paints"
        );

        // Window controls: three flush 30x26 segments inside one 28px outline,
        // flat inner joins, 5px outer corners, and a 1px divider per seam.
        // The desktop may default to a close-only layout.
        let three_buttons = || {
            let group = gtk::WindowControls::new(gtk::PackType::End);
            group.set_decoration_layout(Some(":minimize,maximize,close"));
            group
        };
        let controls = three_buttons();
        let control_window = gtk::Window::new();
        control_window.set_default_size(400, 200);
        let control_bar = gtk::HeaderBar::new();
        control_bar.pack_end(&controls);
        control_window.set_titlebar(Some(&control_bar));
        control_window.present();
        settle_gtk();
        let segments: Vec<gtk::Widget> = {
            let mut found = Vec::new();
            let mut child = controls.first_child();
            while let Some(current) = child {
                found.push(current.clone());
                child = current.next_sibling();
            }
            found
        };
        assert_eq!(segments.len(), 3, "minimize, maximize and close");
        // 30px of content plus the 1px divider on every segment but the first:
        // exactly one hairline per seam and none on the outer edges.
        let widths: Vec<i32> = segments
            .iter()
            .map(|segment| segment.measure(gtk::Orientation::Horizontal, -1).1)
            .collect();
        assert_eq!(widths, vec![30, 31, 31], "one divider per seam");
        for segment in &segments {
            assert_eq!(
                segment.measure(gtk::Orientation::Vertical, -1).1,
                26,
                "window control segment height"
            );
        }
        // Measure the border box. GTK's preferred width also includes the
        // theme's outer margin between the group and its headerbar siblings.
        let group_width = |group: &gtk::WindowControls| {
            group.compute_bounds(group).expect("control bounds").width()
        };
        // 30 + 31 + 31 + 1px outline on each side.
        assert_eq!(
            group_width(&controls),
            94.0,
            "the group is flush: no gaps, one divider per seam"
        );
        // 26px of content + 2px outline, plus the 8px centring margins above
        // and below (44px total).
        assert_eq!(
            controls.measure(gtk::Orientation::Vertical, -1).1,
            44,
            "the group is a single 28px outline with 8px centring margins"
        );
        // Vertically centred, not stretched: the outline sits 8px down the
        // 43px bar (8px margin + border). Adwaita would fill the bar.
        let controls_y = controls
            .compute_point(&control_bar, &gtk::graphene::Point::new(0.0, 0.0))
            .expect("controls are in the bar")
            .y();
        assert!(
            (7.0..=10.0).contains(&controls_y),
            "window controls are vertically centred (got {controls_y})"
        );
        assert!(
            (26..=28).contains(&controls.height()),
            "the group allocation stays on the 28px capsule (got {})",
            controls.height()
        );
        // --- Headerbar height parity: `[+]` / `[≡]` / `[>_]` vs `- | □ | ×` ---
        //
        // The group is one 28px outline with 8px margins. A menubutton and a
        // splitbutton are the two controls libadwaita pads differently, which
        // is what made GNOME Console and Ptyxis look taller than the window
        // controls; all stay compact within the 44px bar.
        let parity_menu = gtk::MenuButton::new();
        parity_menu.set_icon_name("open-menu-symbolic");
        parity_menu.set_direction(gtk::ArrowType::None);
        control_bar.pack_start(&parity_menu);
        let split = gtk::Box::builder()
            .css_name("splitbutton")
            .orientation(gtk::Orientation::Horizontal)
            .build();
        for icon in ["go-next-symbolic", "pan-down-symbolic"] {
            let half = gtk::Button::from_icon_name(icon);
            half.add_css_class("image-button");
            split.append(&half);
        }
        control_bar.pack_start(&split);
        settle_gtk();
        let group_h = controls.measure(gtk::Orientation::Vertical, -1).1;
        let menu_h = parity_menu.measure(gtk::Orientation::Vertical, -1).1;
        let split_h = split.measure(gtk::Orientation::Vertical, -1).1;
        assert_eq!(
            (menu_h, split_h, group_h, header_button_h),
            (42, 42, 44, 42),
            "every header control fits compactly inside the 44px bar"
        );

        // Adwaita's `padding-bottom: 6px` on a window titlebar box would push
        // this off-centre and add 6px to the bar.
        let inner_box = {
            let handle = control_bar.first_child().expect("windowhandle");
            handle.first_child().expect("box")
        };
        assert_eq!(
            inner_box.css_name(),
            "box",
            "the inner box is what libadwaita pads"
        );
        assert_eq!(
            inner_box.height(),
            44,
            "the inner box fills the 44px content bar"
        );

        // The headerbar's bottom hairline is painted inside the 44px box so
        // the 28px capsule + 8px margins do not push it to 45px.
        assert_eq!(
            control_bar.measure(gtk::Orientation::Vertical, -1).1,
            44,
            "headerbar with 28px capsule stays 44px tall"
        );
        // A lone segment (About's single `[×]`, a fixed-size window) keeps the
        // same 30x26 capsule box and 5px rounding as every other close button.
        let single = gtk::WindowControls::new(gtk::PackType::End);
        single.set_decoration_layout(Some(":close"));
        let single_window = gtk::Window::new();
        single_window.set_default_size(300, 200);
        let single_bar = gtk::HeaderBar::new();
        single_bar.pack_end(&single);
        single_window.set_titlebar(Some(&single_bar));
        single_window.present();
        settle_gtk();
        let only_segment = single.first_child().expect("the close button");
        assert!(
            only_segment.prev_sibling().is_none() && only_segment.next_sibling().is_none(),
            "a single-button group has one segment"
        );
        assert_eq!(
            group_width(&single),
            32.0,
            "30px segment + 1px outline per side"
        );
        assert_eq!(
            only_segment.measure(gtk::Orientation::Vertical, -1).1,
            26,
            "the lone segment keeps the 26px segment height"
        );
        // Painted corners: the segment itself is transparent, so a probe
        // provider fills the node it is drawn into. The radius under test is
        // still this stylesheet's: the probe sets only `background-color`.
        let probe = gtk::CssProvider::new();
        probe.load_from_string(
            "windowcontrols > button { background-color: #ff0000; }\
             windowcontrols > button > image { background-color: transparent; }",
        );
        gtk::style_context_add_provider_for_display(
            &display,
            &probe,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 2,
        );
        settle_gtk();
        let corner_alpha = |widget: &gtk::Widget| {
            let (width, height, data) = render_widget(widget).expect("segment renders");
            let alpha_at = |x: usize, y: usize| data[(y * width + x) * 4 + 3];
            (
                alpha_at(0, 0),
                alpha_at(width - 1, 0),
                alpha_at(0, height - 1),
                alpha_at(width - 1, height - 1),
            )
        };
        // The two end segments round only their outer edge (5px inside the
        // 6px capsule); the middle segment is completely flat.
        let expected_corners = [(0, 255, 0, 255), (255, 255, 255, 255), (255, 0, 255, 0)];
        for (index, segment) in segments.iter().enumerate() {
            assert_eq!(
                corner_alpha(segment),
                expected_corners[index],
                "segment {index} has flat inner and 5px outer corners"
            );
        }
        let single_corners = corner_alpha(&only_segment);
        assert_eq!(
            single_corners,
            (0, 0, 0, 0),
            "a single-button group rounds all four corners"
        );
        gtk::style_context_remove_provider_for_display(&display, &probe);

        // Popover menu: Adwaita's rows are 34px boxes with a 1px border each.
        // The compact rule drops the border entirely (22px content + 3+3
        // padding = 28 rendered) and paints only hover/selection.
        let model = gtk::gio::Menu::new();
        model.append(Some("Cut"), Some("app.cut"));
        model.append(Some("Copy"), Some("app.copy"));
        let menu_popover = gtk::PopoverMenu::from_model(Some(&model));
        menu_popover.set_parent(&button);
        menu_popover.popup();
        let menu_contents = menu_popover.first_child().expect("contents");
        let mut modelbuttons = Vec::new();
        fn collect_modelbuttons(widget: &gtk::Widget, found: &mut Vec<gtk::Widget>) {
            if widget.css_name() == "modelbutton" {
                found.push(widget.clone());
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                collect_modelbuttons(&current, found);
                child = current.next_sibling();
            }
        }
        collect_modelbuttons(&menu_contents, &mut modelbuttons);
        assert_eq!(modelbuttons.len(), 2, "one modelbutton per menu item");
        for row in &modelbuttons {
            assert_eq!(
                row.measure(gtk::Orientation::Vertical, -1).1,
                28,
                "menu row is 22px of content + 3px padding, with no border box"
            );
        }
        // `> contents` carries the frame: 4px padding + 1px border per side.
        let menu_scroller = menu_contents.first_child().expect("menu scroller");
        assert_eq!(
            menu_contents.measure(gtk::Orientation::Vertical, -1).1
                - menu_scroller.measure(gtk::Orientation::Vertical, -1).1,
            10,
            "popover contents insets its menu by 4px padding + 1px border"
        );

        // The shell paints nothing at all: a transparent positioning node
        // whose visible frame is exactly `> contents`. Rendering the whole
        // allocation (arrow margin included) and finding transparent corners
        // is what proves the jumbo frame is gone.
        let pixels = render_widget(&menu_popover);
        menu_popover.popdown();
        let (width, height, data) = pixels.expect("popover renders");
        let alpha_at = |x: usize, y: usize| data[(y * width + x) * 4 + 3];
        for (x, y) in [
            (0, 0),
            (width - 1, 0),
            (0, height - 1),
            (width - 1, height - 1),
        ] {
            assert_eq!(
                alpha_at(x, y),
                0,
                "the popover shell must be transparent at ({x}, {y})"
            );
        }
        assert!(
            data.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 200),
            "the menu itself still paints"
        );

        // --- In-window modal: the parent window must stay visible ---
        //
        // libadwaita 1.10 presents `AdwDialog`/`AdwAboutDialog` as
        // `dialog-host > dialog.background`, sized to the FULL parent window,
        // holding `floating-sheet > dimming` + `floating-sheet > sheet`. A rule
        // on the bare `dialog` node painted that whole slab opaque and the app
        // behind it turned pitch black.
        // Plain GTK lacks libadwaita’s dimming style. Supply it below the
        // stylesheet under test so an opaque dialog would still fail.
        let adw_base = gtk::CssProvider::new();
        adw_base
            .load_from_string("floating-sheet > dimming { background-color: rgba(0,0,0,0.5); }");
        gtk::style_context_add_provider_for_display(
            &display,
            &adw_base,
            gtk::STYLE_PROVIDER_PRIORITY_THEME,
        );
        let dialog_window = gtk::Window::new();
        dialog_window.set_default_size(400, 300);
        let host = gtk::Box::builder()
            .css_name("dialog-host")
            .orientation(gtk::Orientation::Vertical)
            .build();
        let dialog = gtk::Box::builder()
            .css_name("dialog")
            .orientation(gtk::Orientation::Vertical)
            .build();
        dialog.add_css_class("background");
        dialog.set_vexpand(true);
        let floating = gtk::Box::builder()
            .css_name("floating-sheet")
            .orientation(gtk::Orientation::Vertical)
            .build();
        let dimming = gtk::Box::builder()
            .css_name("dimming")
            .orientation(gtk::Orientation::Vertical)
            .build();
        dimming.set_vexpand(true);
        let sheet = gtk::Box::builder()
            .css_name("sheet")
            .orientation(gtk::Orientation::Vertical)
            .build();
        sheet.add_css_class("background");
        sheet.set_size_request(200, 120);
        floating.append(&dimming);
        floating.append(&sheet);
        dialog.append(&floating);
        host.append(&dialog);
        dialog_window.set_child(Some(&host));
        dialog_window.present();
        settle_gtk();

        // With both the scrim and the sheet hidden, the host and dialog nodes
        // paint nothing at all: the parent window shows through where the
        // dialog is. The sheet is hidden too, because it is a child of this
        // same subtree and would otherwise supply the corner pixel.
        dimming.set_visible(false);
        sheet.set_visible(false);
        settle_gtk();
        // A fully transparent subtree produces no render node at all, which is
        // the strongest form of "it paints nothing"; only a node that exists
        // can be checked pixel by pixel.
        if let Some((width, height, data)) = render_widget(&dialog) {
            let alpha_at = |x: usize, y: usize| data[(y * width + x) * 4 + 3];
            for (x, y) in [
                (0, 0),
                (width - 1, 0),
                (0, height - 1),
                (width - 1, height - 1),
                (width / 2, height / 2),
            ] {
                assert_eq!(
                    alpha_at(x, y),
                    0,
                    "the in-window dialog node must not paint at ({x}, {y})"
                );
            }
        }
        // The scrim is what paints it, and only as a wash: half-transparent,
        // so the parent window keeps showing underneath.
        dimming.set_visible(true);
        settle_gtk();
        let (width, height, data) = render_widget(&dialog).expect("dialog renders");
        gtk::style_context_remove_provider_for_display(&display, &adw_base);
        let scrim = data[((height / 2) * width + width / 2) * 4 + 3];
        assert!(
            (1..255).contains(&scrim),
            "the dimming scrim is a translucent wash, got alpha {scrim}"
        );

        // The sheet itself is opaque `@cu_bg` with the semi-boxy 8px radius:
        // a cut corner, opaque from 5px in.
        sheet.set_visible(true);
        settle_gtk();
        let (width, height, data) = render_widget(&sheet).expect("sheet renders");
        let alpha_at = |x: usize, y: usize| data[(y * width + x) * 4 + 3];
        assert!(alpha_at(0, 0) < 32, "the sheet's 8px corner is cut");
        assert_eq!(alpha_at(width / 2, height / 2), 255, "the sheet is opaque");
        assert_eq!(alpha_at(5, 5), 255, "opaque inside the 8px corner");
        let centre = &data[((height / 2) * width + width / 2) * 4..][..4];
        // The provider holds the last palette the parse loop loaded:
        // dark + tinted.
        let dark_css = block(&palette(true, true));
        let bg = value(&dark_css, "cu_bg");
        let expected: Vec<u8> = (1..7)
            .step_by(2)
            .map(|i| u8::from_str_radix(&bg[i..i + 2], 16).expect("hex"))
            .collect();
        assert_eq!(
            &centre[..3],
            expected.as_slice(),
            "the sheet paints @cu_bg ({bg}), not Adwaita's window color"
        );

        // --- Boxed lists: compact cards, not Adwaita's 12px blobs ---
        let boxed_window = gtk::Window::new();
        boxed_window.set_default_size(400, 400);
        let boxed = gtk::ListBox::new();
        boxed.add_css_class("boxed-list");
        for index in 0..3 {
            let action_row = gtk::ListBoxRow::new();
            action_row.add_css_class("activatable");
            let header = gtk::Box::builder()
                .css_name("header")
                .orientation(gtk::Orientation::Horizontal)
                .build();
            header.append(&gtk::Label::new(Some(&format!("Row {index}"))));
            action_row.set_child(Some(&header));
            boxed.append(&action_row);
        }
        boxed_window.set_child(Some(&boxed));
        boxed_window.present();
        settle_gtk();
        let action_rows: Vec<gtk::Widget> = {
            let mut found = Vec::new();
            let mut child = boxed.first_child();
            while let Some(current) = child {
                found.push(current.clone());
                child = current.next_sibling();
            }
            found
        };
        assert_eq!(action_rows.len(), 3);
        for action_row in &action_rows {
            assert_eq!(
                action_row.height(),
                34,
                "a boxed-list row is 34px, not Adwaita's ~50px"
            );
        }
        // The card keeps its 6px radius: opaque from 3px in, cut at the corner.
        let (width, height, data) = render_widget(&boxed).expect("boxed list renders");
        let alpha_at = |x: usize, y: usize| data[(y * width + x) * 4 + 3];
        assert!(alpha_at(0, 0) < 32, "the 6px card corner is cut");
        assert_eq!(alpha_at(width / 2, height / 2), 255, "the card is opaque");
        assert_eq!(alpha_at(4, 4), 255, "opaque inside the 6px corner");

        // --- Maximized / fullscreen: no clipped corners ---
        //
        // The compositor owns the screen edges for those states. A floating
        // window keeps the 8px radius; `maximized` and `fullscreen` must paint
        // every corner of their allocation, or the desktop shows through a
        // clipped triangle at each corner.
        let corner_probe = |window: &gtk::Window| {
            let (width, height, data) = render_widget(window).expect("window renders");
            let alpha = |x: usize, y: usize| data[(y * width + x) * 4 + 3];
            [
                alpha(0, 0),
                alpha(width - 1, 0),
                alpha(0, height - 1),
                alpha(width - 1, height - 1),
            ]
        };
        let edge_window = gtk::Window::new();
        edge_window.set_default_size(200, 150);
        edge_window.set_child(Some(&gtk::Label::new(Some("edge"))));
        edge_window.present();
        settle_gtk();
        // Unified compositor clipping owns the outer window shape: GTK paints
        // square corners in every state, floating and maximized alike.
        for state in [
            None,
            Some("maximized"),
            Some("fullscreen"),
            Some("tiled"),
            Some("tiled-left"),
        ] {
            if let Some(state) = state {
                edge_window.add_css_class(state);
            }
            settle_gtk();
            assert_eq!(
                corner_probe(&edge_window),
                [255, 255, 255, 255],
                "outer window corners stay square for state {state:?}"
            );
            if let Some(state) = state {
                edge_window.remove_css_class(state);
            }
        }
        settle_gtk();

        // --- AdwHeaderBar / AdwToolbarView / AdwApplicationWindow parity ---
        let adw_win = gtk::Window::new();
        adw_win.add_css_class("csd");
        adw_win.add_css_class("background");
        adw_win.set_default_size(920, 540);
        let toolbarview = gtk::Box::builder()
            .css_name("toolbarview")
            .orientation(gtk::Orientation::Vertical)
            .build();
        let top_bar = gtk::Box::builder()
            .css_name("widget")
            .orientation(gtk::Orientation::Vertical)
            .build();
        top_bar.add_css_class("top-bar");
        let adw_bar = gtk::HeaderBar::new();
        let adw_img = gtk::Button::from_icon_name("sidebar-show-symbolic");
        adw_img.add_css_class("image-button");
        let adw_tog = gtk::ToggleButton::new();
        adw_tog.set_icon_name("edit-find-symbolic");
        adw_tog.add_css_class("image-button");
        let adw_txt = gtk::Button::with_label("Save");
        let adw_menu = gtk::MenuButton::new();
        adw_menu.set_icon_name("open-menu-symbolic");
        let adw_split = gtk::Box::builder()
            .css_name("splitbutton")
            .orientation(gtk::Orientation::Horizontal)
            .build();
        let adw_split_act = gtk::Button::from_icon_name("document-new-symbolic");
        adw_split_act.add_css_class("image-button");
        let adw_split_menu = gtk::MenuButton::new();
        adw_split_menu.set_icon_name("pan-down-symbolic");
        adw_split.append(&adw_split_act);
        adw_split.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        adw_split.append(&adw_split_menu);
        let adw_dd = gtk::DropDown::from_strings(&["All", "Images"]);
        let adw_linked = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        adw_linked.add_css_class("linked");
        let adw_l_btn = gtk::Button::from_icon_name("go-previous-symbolic");
        let adw_l_ent = gtk::Entry::new();
        adw_l_ent.set_width_chars(6);
        adw_linked.append(&adw_l_btn);
        adw_linked.append(&adw_l_ent);

        let adw_vs = gtk::Box::builder()
            .css_name("viewswitcher")
            .orientation(gtk::Orientation::Horizontal)
            .build();
        adw_vs.add_css_class("wide");
        for title in ["Files", "Prefs"] {
            let tab_btn = gtk::ToggleButton::new();
            let stack = gtk::Stack::new();
            let wide = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            wide.add_css_class("wide");
            wide.append(&gtk::Image::from_icon_name("folder-symbolic"));
            wide.append(&gtk::Label::new(Some(title)));
            stack.add_child(&wide);
            tab_btn.set_child(Some(&stack));
            adw_vs.append(&tab_btn);
        }
        adw_bar.set_title_widget(Some(&adw_vs));
        for widget in [
            adw_img.clone().upcast::<gtk::Widget>(),
            adw_tog.clone().upcast(),
            adw_txt.clone().upcast(),
            adw_menu.clone().upcast(),
            adw_split.clone().upcast(),
            adw_dd.clone().upcast(),
            adw_linked.clone().upcast(),
        ] {
            adw_bar.pack_start(&widget);
        }
        let adw_wc = three_buttons();
        adw_bar.pack_end(&adw_wc);
        top_bar.append(&adw_bar);

        // AdwTabBar CSS tree
        let tabbar = gtk::Box::builder()
            .css_name("tabbar")
            .orientation(gtk::Orientation::Vertical)
            .build();
        let tab_outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        tab_outer.add_css_class("box");
        let tabbox = gtk::Box::builder()
            .css_name("tabbox")
            .orientation(gtk::Orientation::Horizontal)
            .build();
        for (idx, title) in ["Tab 1", "Tab 2"].iter().enumerate() {
            let child = gtk::Box::builder()
                .css_name("tabboxchild")
                .orientation(gtk::Orientation::Horizontal)
                .build();
            let tab = gtk::Box::builder()
                .css_name("tab")
                .orientation(gtk::Orientation::Horizontal)
                .build();
            if idx == 0 {
                tab.set_state_flags(gtk::StateFlags::SELECTED, false);
            }
            tab.append(&gtk::Label::new(Some(title)));
            let close = gtk::Button::from_icon_name("window-close-symbolic");
            close.add_css_class("image-button");
            tab.append(&close);
            child.append(&tab);
            tabbox.append(&child);
        }
        tab_outer.append(&tabbox);
        tabbar.append(&tab_outer);
        top_bar.append(&tabbar);
        toolbarview.append(&top_bar);

        // Content inside overlay + scrolledwindow (like AdwApplicationWindow)
        let adw_overlay = gtk::Overlay::new();
        let adw_scroller = gtk::ScrolledWindow::new();
        let adw_content = gtk::Box::new(gtk::Orientation::Vertical, 8);

        let sw = gtk::Switch::new();
        sw.set_active(true);
        sw.set_halign(gtk::Align::Start);
        let sc = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 5.0);
        sc.set_value(50.0);
        let dd = gtk::DropDown::from_strings(&["One", "Two"]);
        dd.set_halign(gtk::Align::Start);

        let body_linked = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        body_linked.add_css_class("linked");
        body_linked.set_halign(gtk::Align::Start);
        let bl_prev = gtk::Button::with_label("Prev");
        let bl_entry = gtk::Entry::new();
        bl_entry.set_text("https://example.org");
        let bl_go = gtk::Button::with_label("Go");
        bl_go.add_css_class("suggested-action");
        body_linked.append(&bl_prev);
        body_linked.append(&bl_entry);
        body_linked.append(&bl_go);

        // AdwEntryRow + AdwSpinRow inside boxed-list
        let adw_list = gtk::ListBox::new();
        adw_list.add_css_class("boxed-list");
        let entry_row = gtk::ListBoxRow::new();
        entry_row.add_css_class("entry");
        let er_header = gtk::Box::builder()
            .css_name("header")
            .orientation(gtk::Orientation::Horizontal)
            .build();
        let er_area = gtk::Box::new(gtk::Orientation::Vertical, 0);
        er_area.add_css_class("editable-area");
        er_area.append(&gtk::Text::new());
        er_header.append(&er_area);
        entry_row.set_child(Some(&er_header));

        let spin_row = gtk::ListBoxRow::new();
        spin_row.add_css_class("spin");
        let sr_header = gtk::Box::builder()
            .css_name("header")
            .orientation(gtk::Orientation::Horizontal)
            .build();
        sr_header.append(&gtk::Label::new(Some("Spin")));
        let sr_spin = gtk::SpinButton::with_range(0.0, 100.0, 1.0);
        sr_header.append(&sr_spin);
        spin_row.set_child(Some(&sr_header));
        adw_list.append(&entry_row);
        adw_list.append(&spin_row);

        for widget in [
            sw.clone().upcast::<gtk::Widget>(),
            sc.clone().upcast(),
            dd.clone().upcast(),
            body_linked.clone().upcast(),
            adw_list.clone().upcast(),
        ] {
            adw_content.append(&widget);
        }
        adw_scroller.set_child(Some(&adw_content));
        adw_scroller.set_vexpand(true);
        adw_overlay.set_child(Some(&adw_scroller));
        toolbarview.append(&adw_overlay);
        adw_win.set_child(Some(&toolbarview));
        adw_win.present();
        settle_gtk();

        // Headerbar + control vertical alignment checks
        let measure_h = |widget: &gtk::Widget| widget.measure(gtk::Orientation::Vertical, -1).1;
        assert_eq!(
            measure_h(adw_bar.as_ref()),
            44,
            "AdwHeaderBar stays compact at 44px"
        );
        assert!(
            (26..=28).contains(&adw_wc.height()),
            "windowcontrols stays compact inside AdwHeaderBar (got {})",
            adw_wc.height()
        );
        assert!(
            (25..=28).contains(&adw_menu.height()),
            "menubutton aligns at {}px",
            adw_menu.height()
        );
        assert!(
            (25..=28).contains(&adw_split.height()),
            "splitbutton aligns at {}px",
            adw_split.height()
        );
        assert!(
            (25..=28).contains(&adw_dd.height()),
            "headerbar dropdown aligns at {}px",
            adw_dd.height()
        );
        let bar_box_h = |w: &gtk::Widget| {
            w.compute_bounds(&adw_bar)
                .expect("headerbar control bounds")
                .height()
        };
        assert!(
            (24.0..=28.0).contains(&bar_box_h(adw_img.upcast_ref()))
                && (24.0..=28.0).contains(&bar_box_h(adw_tog.upcast_ref()))
                && (24.0..=28.0).contains(&bar_box_h(adw_txt.upcast_ref())),
            "headerbar buttons stay compact (img={}, tog={}, txt={})",
            bar_box_h(adw_img.upcast_ref()),
            bar_box_h(adw_tog.upcast_ref()),
            bar_box_h(adw_txt.upcast_ref())
        );
        assert!(
            (24.0..=28.0).contains(&bar_box_h(adw_l_btn.upcast_ref()))
                && (24.0..=28.0).contains(&bar_box_h(adw_l_ent.upcast_ref())),
            "headerbar .linked children align (btn={}, ent={})",
            bar_box_h(adw_l_btn.upcast_ref()),
            bar_box_h(adw_l_ent.upcast_ref())
        );
        assert!(
            adw_vs.height() <= 44,
            "viewswitcher must fit inside the 44px headerbar (got {})",
            adw_vs.height()
        );

        // Real-app regressions: GNOME System Monitor (AdwViewSwitcher) and An
        // Anime Game Launcher (24px icon button left of the title).
        let real_app = |name: &str, build: &dyn Fn(&gtk::HeaderBar)| {
            let win = gtk::Window::new();
            win.add_css_class("csd");
            win.add_css_class("background");
            win.set_default_size(900, 300);
            let tv = gtk::Box::builder()
                .css_name("toolbarview")
                .orientation(gtk::Orientation::Vertical)
                .build();
            let top = gtk::Box::builder()
                .css_name("widget")
                .orientation(gtk::Orientation::Vertical)
                .build();
            top.add_css_class("top-bar");
            let hb = gtk::HeaderBar::new();
            build(&hb);
            let wc = three_buttons();
            wc.set_valign(gtk::Align::Fill);
            hb.pack_end(&wc);
            top.append(&hb);
            tv.append(&top);
            tv.append(&gtk::Label::new(Some("body")));
            win.set_child(Some(&tv));
            win.present();
            settle_gtk();
            assert!(hb.height() <= 45, "{name}: headerbar {}px", hb.height());
            assert!(
                wc.height() <= 28,
                "{name}: windowcontrols {}px",
                wc.height()
            );
            let mut child = wc.first_child();
            let mut buttons = 0;
            while let Some(b) = child {
                if b.is::<gtk::Button>() && b.is_visible() {
                    buttons += 1;
                    assert!(b.width() >= 28, "{name}: control width {}", b.width());
                    assert!(b.height() <= 28, "{name}: control height {}", b.height());
                    assert!(b.width() > b.height(), "{name}: control is not landscape");
                }
                child = b.next_sibling();
            }
            let _ = buttons;
            win.close();
        };
        real_app("system-monitor", &|hb| {
            let vs = gtk::Box::builder()
                .css_name("viewswitcher")
                .orientation(gtk::Orientation::Horizontal)
                .build();
            vs.add_css_class("wide");
            for title in ["Processes", "Resources", "File Systems"] {
                let btn = gtk::ToggleButton::new();
                let stack = gtk::Stack::new();
                // libadwaita sizes the button from the visible page only.
                stack.set_hhomogeneous(false);
                stack.set_vhomogeneous(false);
                let wide = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                wide.add_css_class("wide");
                wide.append(&gtk::Image::from_icon_name("folder-symbolic"));
                wide.append(&gtk::Label::new(Some(title)));
                stack.add_named(&wide, Some("wide"));
                let narrow = gtk::Box::new(gtk::Orientation::Vertical, 0);
                narrow.add_css_class("narrow");
                narrow.append(&gtk::Image::from_icon_name("folder-symbolic"));
                narrow.append(&gtk::Label::new(Some(title)));
                stack.add_named(&narrow, Some("narrow"));
                btn.set_child(Some(&stack));
                vs.append(&btn);
            }
            hb.set_title_widget(Some(&vs));
            hb.pack_end(&gtk::MenuButton::new());
        });
        real_app("anime-launcher", &|hb| {
            let icon = gtk::Button::new();
            icon.add_css_class("image-button");
            let img = gtk::Image::from_icon_name("applications-games-symbolic");
            img.set_pixel_size(24);
            icon.set_child(Some(&img));
            hb.pack_start(&icon);
            hb.set_title_widget(Some(&gtk::Label::new(Some("Launcher"))));
            let menu = gtk::MenuButton::new();
            menu.set_icon_name("open-menu-symbolic");
            hb.pack_end(&menu);
        });
        real_app("system-monitor-narrow", &|hb| {
            let vs = gtk::Box::builder()
                .css_name("viewswitcher")
                .orientation(gtk::Orientation::Horizontal)
                .build();
            vs.add_css_class("narrow");
            for title in ["Processes", "Resources", "File Systems"] {
                let btn = gtk::ToggleButton::new();
                let stack = gtk::Stack::new();
                let narrow = gtk::Box::new(gtk::Orientation::Vertical, 0);
                narrow.add_css_class("narrow");
                narrow.append(&gtk::Image::from_icon_name("folder-symbolic"));
                narrow.append(&gtk::Label::new(Some(title)));
                stack.add_named(&narrow, Some("narrow"));
                btn.set_child(Some(&stack));
                vs.append(&btn);
            }
            hb.set_title_widget(Some(&vs));
        });
        real_app("icon-start-layout", &|hb| {
            let start_wc = gtk::WindowControls::new(gtk::PackType::Start);
            start_wc.set_decoration_layout(Some("icon:"));
            start_wc.set_valign(gtk::Align::Fill);
            hb.pack_start(&start_wc);
            hb.set_title_widget(Some(&gtk::Label::new(Some("Files"))));
        });

        // AdwHeaderBar parity with Nautilus/Libadwaita controls: `.linked` pathbar,
        // `.nautilus-pathbar`, `AdwSplitButton` with `.text-button`, `button.pill`,
        // and `windowcontrols` (which defaults to `valign = FILL` in GTK4).
        let app_win = gtk::Window::new();
        app_win.add_css_class("csd");
        app_win.add_css_class("background");
        app_win.set_default_size(960, 320);
        let app_tv = gtk::Box::builder()
            .css_name("toolbarview")
            .orientation(gtk::Orientation::Vertical)
            .build();
        let app_top = gtk::Box::builder()
            .css_name("widget")
            .orientation(gtk::Orientation::Vertical)
            .build();
        app_top.add_css_class("top-bar");
        let app_bar = gtk::HeaderBar::new();

        // Top-left app icon image-button (An Anime Game Launcher style): a
        // 24px icon must not inflate the 44px headerbar.
        let app_icon = gtk::Button::new();
        app_icon.add_css_class("image-button");
        let app_icon_image = gtk::Image::from_icon_name("applications-games-symbolic");
        app_icon_image.set_pixel_size(24);
        app_icon.set_child(Some(&app_icon_image));
        app_bar.pack_start(&app_icon);

        let app_back_fwd = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        app_back_fwd.add_css_class("linked");
        let app_back = gtk::Button::from_icon_name("go-previous-symbolic");
        app_back.add_css_class("image-button");
        let app_fwd = gtk::Button::from_icon_name("go-next-symbolic");
        app_fwd.add_css_class("image-button");
        app_back_fwd.append(&app_back);
        app_back_fwd.append(&app_fwd);
        app_bar.pack_start(&app_back_fwd);

        let app_pathbar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        app_pathbar.add_css_class("nautilus-pathbar");
        let app_pb_scroller = gtk::ScrolledWindow::new();
        let app_pb_inner = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let app_pb_home = gtk::Button::with_label("Home");
        app_pb_home.add_css_class("nautilus-path-button");
        let app_pb_dir = gtk::Button::with_label("Projects");
        app_pb_dir.add_css_class("text-button");
        let app_pb_menu = gtk::MenuButton::new();
        app_pb_menu.set_icon_name("view-more-symbolic");
        app_pb_inner.append(&app_pb_home);
        app_pb_inner.append(&app_pb_dir);
        app_pb_inner.append(&app_pb_menu);
        app_pb_scroller.set_child(Some(&app_pb_inner));
        app_pb_scroller.set_min_content_width(180);
        app_pathbar.append(&app_pb_scroller);
        app_bar.set_title_widget(Some(&app_pathbar));

        let app_split_text = gtk::Box::builder()
            .css_name("splitbutton")
            .orientation(gtk::Orientation::Horizontal)
            .build();
        let app_split_lbl = gtk::Button::with_label("New");
        app_split_lbl.add_css_class("text-button");
        let app_split_drop = gtk::MenuButton::new();
        app_split_drop.set_icon_name("pan-down-symbolic");
        app_split_text.append(&app_split_lbl);
        app_split_text.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        app_split_text.append(&app_split_drop);
        app_bar.pack_end(&app_split_text);

        let app_pill = gtk::Button::with_label("Share");
        app_pill.add_css_class("pill");
        app_bar.pack_end(&app_pill);

        let app_circ = gtk::Button::from_icon_name("edit-find-symbolic");
        app_circ.add_css_class("circular");
        app_bar.pack_end(&app_circ);

        let app_search = gtk::SearchEntry::new();
        app_search.set_width_chars(8);
        app_bar.pack_end(&app_search);

        let app_spin = gtk::SpinButton::with_range(0.0, 100.0, 1.0);
        app_bar.pack_end(&app_spin);

        let app_wc = three_buttons();
        app_wc.set_valign(gtk::Align::Fill);
        app_bar.pack_end(&app_wc);

        app_top.append(&app_bar);
        app_tv.append(&app_top);
        app_tv.append(&gtk::Label::new(Some("body")));
        app_win.set_child(Some(&app_tv));
        app_win.present();
        settle_gtk();

        let app_bar_h = measure_h(app_bar.as_ref());
        let app_wc_bounds = app_wc
            .compute_bounds(&app_bar)
            .expect("app windowcontrols bounds");
        assert!(
            app_bar_h <= 45 && app_bar.height() <= 45,
            "AdwHeaderBar with app icon/pathbar/splitbutton/pill/search stays <= 45px (measure={app_bar_h}, height={})",
            app_bar.height()
        );
        assert!(
            app_bar_h <= 44,
            "the 43px content + 1px border bar measures <= 44px (got {app_bar_h})"
        );
        assert!(
            app_wc_bounds.height() <= 28.0 && app_wc.height() <= 28,
            "windowcontrols stays <= 28px tall (bounds={}, height={})",
            app_wc_bounds.height(),
            app_wc.height()
        );
        let mut wc_images = Vec::new();
        collect_widgets_by_css_name(app_wc.upcast_ref(), "image", &mut wc_images);
        assert!(
            wc_images.len() >= 3,
            "windowcontrols exposes its button images (got {})",
            wc_images.len()
        );
        for image in &wc_images {
            assert!(
                image.height() <= 22 && measure_h(image) <= 22,
                "windowcontrols image stays <= 22px (height={}, measure={})",
                image.height(),
                measure_h(image)
            );
        }
        // Rendered outer headerbar corners are square.
        let (hb_w, _, hb_pixels) = render_widget(&app_bar).expect("adw headerbar renders");
        let hb_alpha = |x: usize, y: usize| hb_pixels[(y * hb_w + x) * 4 + 3];
        assert_eq!(hb_alpha(0, 0), 255, "AdwHeaderBar top-left is square");
        assert_eq!(
            hb_alpha(hb_w - 1, 0),
            255,
            "AdwHeaderBar top-right is square"
        );
        let top_gap = app_wc_bounds.y();
        let bottom_gap = app_bar.height() as f32 - (app_wc_bounds.y() + app_wc_bounds.height());
        assert!(
            (top_gap - bottom_gap).abs() <= 1.0 && top_gap >= 8.0,
            "windowcontrols stays vertically centred (top={top_gap}, bottom={bottom_gap}, bar_inner={})",
            app_bar.height()
        );
        for (name, widget) in [
            ("app-icon", app_icon.upcast_ref::<gtk::Widget>()),
            ("linked-back", app_back.upcast_ref::<gtk::Widget>()),
            ("linked-fwd", app_fwd.upcast_ref()),
            ("pathbar-home", app_pb_home.upcast_ref()),
            ("pathbar-dir", app_pb_dir.upcast_ref()),
            ("pathbar-menu", app_pb_menu.upcast_ref()),
            ("split-text", app_split_text.upcast_ref()),
            ("pill", app_pill.upcast_ref()),
            ("circular", app_circ.upcast_ref()),
            ("search", app_search.upcast_ref()),
            ("spin", app_spin.upcast_ref()),
        ] {
            let h = widget.height();
            assert!(h <= 30, "headerbar control {name} stays <= 30px (got {h})");
        }

        // Expanded GTK4 / Libadwaita widget bounding-box checks
        assert!(
            measure_h(sw.as_ref()) <= 24 && sw.measure(gtk::Orientation::Horizontal, -1).1 <= 44,
            "switch stays compact (w={}, h={})",
            sw.measure(gtk::Orientation::Horizontal, -1).1,
            measure_h(sw.as_ref())
        );
        assert!(
            measure_h(sc.as_ref()) <= 32,
            "scale stays compact (h={})",
            measure_h(sc.as_ref())
        );
        assert_eq!(measure_h(dd.as_ref()), 30, "dropdown stays compact at 30px");
        assert!(
            tabbar.height() <= 38,
            "tabbar strip stays compact (got {})",
            tabbar.height()
        );
        assert!(
            entry_row.height() <= 44 && spin_row.height() <= 44,
            "AdwEntryRow ({}) and AdwSpinRow ({}) stay compact",
            entry_row.height(),
            spin_row.height()
        );
        assert_eq!(
            bl_prev.height(),
            bl_entry.height(),
            ".linked button and entry share one height"
        );
        assert_eq!(
            bl_entry.height(),
            bl_go.height(),
            ".linked entry and suggested button share one height"
        );

        // Offscreen snapshot verification for `.linked` outer 6px corners
        let (lw, lh, ldata) = render_widget(&body_linked).expect("linked box renders");
        let l_alpha = |x: usize, y: usize| ldata[(y * lw + x) * 4 + 3];
        assert!(
            l_alpha(0, 0) < 32,
            ".linked outer top-left corner is 6px rounded"
        );
        assert!(
            l_alpha(lw - 1, lh - 1) < 32,
            ".linked outer bottom-right corner is 6px rounded"
        );
        assert_eq!(l_alpha(lw / 2, lh / 2), 255, ".linked interior is opaque");

        // Maximized/fullscreen/tiled corner geometry on AdwApplicationWindow tree
        for state in ["maximized", "fullscreen", "tiled", "tiled-right"] {
            adw_win.add_css_class(state);
            settle_gtk();
            assert_eq!(
                corner_probe(&adw_win),
                [255, 255, 255, 255],
                "AdwApplicationWindow .{state} must not clip corners or leave wedges"
            );
            adw_win.remove_css_class(state);
            settle_gtk();
        }

        // GTK is thread-affine: the delima-native isolation checks run on this
        // same initialized thread instead of in a second test that would race
        // `gtk::init()` or panic on another thread.
        delima_native_windows_keep_their_own_chrome_inner();
    }

    /// Collects every visible or hidden descendant with the given CSS node
    /// name, used by layout tests to reach `button > image` descendants.
    fn collect_widgets_by_css_name(
        widget: &gtk::Widget,
        css_name: &str,
        found: &mut Vec<gtk::Widget>,
    ) {
        use gtk::prelude::*;
        if widget.css_name() == css_name {
            found.push(widget.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_widgets_by_css_name(&current, css_name, found);
            child = current.next_sibling();
        }
    }

    /// Runs the main loop until GTK has allocated what was just built.
    fn settle_gtk() {
        let context = gtk::glib::MainContext::default();
        for _ in 0..25 {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Renders a widget's whole allocation as straight RGBA8.
    ///
    /// GTK hands back a render node; the Cairo renderer turns it into a
    /// texture whose byte order follows the memory format (BGRA on little
    /// endian), so the channels are reordered here.
    fn render_widget(
        widget: &impl gtk::prelude::IsA<gtk::Widget>,
    ) -> Option<(usize, usize, Vec<u8>)> {
        use gtk::prelude::*;
        let widget = widget.upcast_ref::<gtk::Widget>();

        let context = gtk::glib::MainContext::default();
        for _ in 0..10 {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (width, height) = if widget.width() > 0 && widget.height() > 0 {
            (widget.width(), widget.height())
        } else {
            (
                widget.measure(gtk::Orientation::Horizontal, -1).1,
                widget.measure(gtk::Orientation::Vertical, -1).1,
            )
        };
        // A popover maps late and, under a parallel `cargo test` run, can miss
        // a frame; retry the snapshot until the node exists instead of failing
        // on the first empty one.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let node = loop {
            let paintable = gtk::WidgetPaintable::new(Some(widget));
            let snapshot = gtk::Snapshot::new();
            paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
            if let Some(node) = snapshot.to_node() {
                break node;
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };

        let renderer = gtk::gsk::CairoRenderer::new();
        renderer.realize(None).ok()?;
        let texture = renderer.render_texture(
            &node,
            Some(&gtk::graphene::Rect::new(
                0.0,
                0.0,
                width as f32,
                height as f32,
            )),
        );
        renderer.unrealize();

        let stride = texture.width() as usize * 4;
        let mut data = vec![0u8; stride * texture.height() as usize];
        texture.download(&mut data, stride);
        let bgra = matches!(
            texture.format(),
            gtk::gdk::MemoryFormat::B8g8r8a8 | gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied
        );
        if bgra {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Some((width as usize, height as usize, data))
    }

    #[test]
    fn window_controls_lose_adwaitas_circular_discs() {
        let css = block(&palette(true, false));
        assert!(css.contains("window:not(.delima-native) windowcontrols {"));
        assert!(css.contains("window:not(.delima-native) windowcontrols.empty {"));
        assert!(css.contains("windowcontrols > button.circular,"));
        assert!(css.contains("headerbar button.titlebutton"));
        // libadwaita 1.4+ paints the disc on the icon, not the button.
        assert!(css.contains("headerbar windowcontrols > button > image,"));
        assert!(css.contains("border-spacing: 0;"));
        // The segmented group: one 6px outline, flush 30x26 segments, flat
        // inner joins and 5px outer corners nested inside the 1px border.
        assert!(css.contains("border: 1px solid @cu_border;"));
        assert!(css.contains("min-width: 30px;"));
        assert!(css.contains("min-height: 26px;"));
        assert!(css.contains("border-radius: 6px;"));
        let control_rule = css
            .find("window:not(.delima-native) windowcontrols > button,\n")
            .expect("windowcontrols segment rule");
        let control_body =
            &css[control_rule..control_rule + css[control_rule..].find('}').expect("body")];
        assert!(control_body.contains("border-radius: 0;"));
        assert!(!control_body.contains("border-radius: 6px;"));
        assert!(css.contains("windowcontrols > button:first-child,"));
        assert!(css.contains("border-radius: 5px 0 0 5px;"));
        assert!(css.contains("windowcontrols > button:last-child,"));
        assert!(css.contains("border-radius: 0 5px 5px 0;"));
        assert!(css.contains("windowcontrols > button:only-child,"));
        assert!(css.contains("border-radius: 5px;"));
        assert!(css.contains(
            "window:not(.delima-native) headerbar box.left > separator + button.titlebutton:not(:last-child),"
        ));
        // Close turns destructive only on hover/active, like tupai.
        assert!(css.contains("background-color: @cu_destructive;"));
        assert!(css.contains("color: #ffffff;"));
        // The reset must stay scoped: `.circular` keeps its round shape for
        // avatars and badges.
        assert!(css.contains("image.circular,"));
        assert!(css.contains("border-radius: 9999px;"));
    }

    #[test]
    fn gtk3_titlebutton_clusters_are_flush_and_rounded() {
        let css = block(&palette(true, false));
        let rule_body = |needle: &str| {
            let start = css
                .find(needle)
                .unwrap_or_else(|| panic!("missing selector {needle}"));
            let open = css[start..]
                .find('{')
                .unwrap_or_else(|| panic!("unopened rule for {needle}"));
            let close = css[start + open..]
                .find('}')
                .unwrap_or_else(|| panic!("unterminated rule for {needle}"));
            &css[start + open..start + open + close]
        };

        // Non-titlebutton `headerbar > box` keeps 6px spacing, while GTK3's
        // `box.left` / `box.right` titlebutton containers restore zero spacing
        // and zero padding.
        let generic_box =
            rule_body("window:not(.delima-native) headerbar > box:not(.left):not(.right)");
        assert!(generic_box.contains("border-spacing: 6px;"));

        for selector in [
            "window:not(.delima-native) headerbar > box.left,",
            "window:not(.delima-native) headerbar > box.right,",
            "window:not(.delima-native) headerbar box.left,",
            "window:not(.delima-native) headerbar box.right {",
        ] {
            let body = rule_body(selector);
            assert!(
                body.contains("border-spacing: 0;"),
                "{selector} must set border-spacing: 0"
            );
            assert!(
                body.contains("padding: 0;"),
                "{selector} must set padding: 0"
            );
        }

        // GTK3 `button.titlebutton` containers get 8px vertical centring,
        // zero horizontal margin, and flush outer borders.
        let gtk3_btn =
            rule_body("window:not(.delima-native) headerbar > box.right > button.titlebutton,");
        assert!(gtk3_btn.contains("margin-top: 8px;"));
        assert!(gtk3_btn.contains("margin-bottom: 8px;"));
        assert!(gtk3_btn.contains("margin-left: 0;"));
        assert!(gtk3_btn.contains("margin-right: 0;"));
        assert!(gtk3_btn.contains("border-top: 1px solid @cu_border;"));
        assert!(gtk3_btn.contains("border-bottom: 1px solid @cu_border;"));
        assert!(gtk3_btn.contains("border-radius: 0;"));

        let titlebutton_base =
            rule_body("window:not(.delima-native) headerbar button.titlebutton,");
        assert!(titlebutton_base.contains("min-width: 30px;"));
        assert!(titlebutton_base.contains("min-height: 26px;"));
        assert!(titlebutton_base.contains("padding: 0;"));
        assert!(titlebutton_base.contains("margin: 0;"));
        assert!(titlebutton_base.contains("border: none;"));
        assert!(titlebutton_base.contains("border-radius: 0;"));

        let first =
            rule_body("window:not(.delima-native) headerbar > button.titlebutton:first-child,");
        assert!(first.contains("border-left: 1px solid @cu_border;"));
        assert!(first.contains("border-radius: 6px 0 0 6px;"));
        let last =
            rule_body("window:not(.delima-native) headerbar > button.titlebutton:last-child,");
        assert!(last.contains("border-right: 1px solid @cu_border;"));
        assert!(last.contains("border-radius: 0 6px 6px 0;"));
        let only =
            rule_body("window:not(.delima-native) headerbar > button.titlebutton:only-child,");
        assert!(only.contains("border-radius: 6px;"));
        assert!(only.contains("border-left: 1px solid @cu_border;"));
        assert!(only.contains("border-right: 1px solid @cu_border;"));
        // Separator-prefixed and wrapped clusters still close their left end.
        assert!(css.contains(
            "window:not(.delima-native) headerbar box.left separator + button.titlebutton:not(:last-child)"
        ));
        // Adjacent GTK3 titlebuttons pull together across the hardcoded 6px
        // GtkBox spacing in both directions.
        assert!(css.contains(
            "window:not(.delima-native) headerbar box.left > button.titlebutton + button.titlebutton:dir(ltr)"
        ));
        assert!(css.contains(
            "window:not(.delima-native) headerbar box.right > button.titlebutton + button.titlebutton:dir(rtl)"
        ));

        // Hover/close variants still cover GTK3 `.titlebutton` classes
        // (`.minimize`, `.maximize`, `.close`) and keep endpoint rounding.
        for expected in [
            "window:not(.delima-native) headerbar button.titlebutton.minimize,",
            "window:not(.delima-native) headerbar button.titlebutton.maximize,",
            "window:not(.delima-native) headerbar button.titlebutton.close {",
            "window:not(.delima-native) headerbar button.titlebutton.minimize:hover,",
            "window:not(.delima-native) headerbar button.titlebutton.close:hover,",
        ] {
            assert!(
                css.contains(expected),
                "missing GTK3 titlebutton rule: {expected}"
            );
        }
    }

    /// The whole point of the scoping: an external window gets the compact
    /// treatment, a `delima-native` window keeps its own chrome untouched.
    ///
    /// `delima-gtk-unity` is installed at USER priority into every GTK process
    /// via `~/.config/gtk-4.0/gtk.css`, so it would otherwise outrank tupai and
    /// delima-shell — repainting the transparent `delima-overlay` layer surface
    /// and re-padding tupai's own buttons.
    ///
    /// Both windows are measured in the same process, so whatever the
    /// developer's own `gtk.css` says affects them equally; the *difference*
    /// between them is exactly what this stylesheet's scoping decides.
    // GTK4 deprecated `StyleContext` in 4.10 without a replacement for reading
    // a resolved `color`: the alternatives (`Snapshot`, `WidgetPaintable`) hand
    // back a rendered node, not a computed value. This is a test-only read.
    #[allow(deprecated)]
    fn delima_native_windows_keep_their_own_chrome_inner() {
        use gtk::prelude::*;

        if gtk::init().is_err() {
            eprintln!("no display; skipping the delima-native isolation test");
            return;
        }
        let display = gtk::gdk::Display::default().expect("display");

        // Stands in for tupai/shell/terminal: transparent window, borderless
        // button, at the priority those crates now use. The sentinel foreground
        // makes "the native provider still wins" observable, since GTK4 exposes
        // the resolved `color` but no computed `background-color`.
        let native = gtk::CssProvider::new();
        native.load_from_string(
            "window.delima-native {\
                 background-color: transparent;\
                 color: #ff0000;\
             }\
             window.delima-native button {\
                 border: none;\
                 padding: 0;\
                 min-height: 0;\
             }",
        );
        gtk::style_context_add_provider_for_display(
            &display,
            &native,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 10,
        );

        let unity = gtk::CssProvider::new();
        let errors = Rc::new(RefCell::new(Vec::new()));
        let collected = errors.clone();
        unity.connect_parsing_error(move |_, section, error| {
            collected.borrow_mut().push(format!("{section:?}: {error}"));
        });
        unity.load_from_string(&block(&palette(true, false)));
        assert!(
            errors.borrow().is_empty(),
            "GTK4 rejected the generated stylesheet: {:?}",
            errors.borrow()
        );
        // USER priority: exactly how `~/.config/gtk-4.0/gtk.css` is loaded.
        gtk::style_context_add_provider_for_display(
            &display,
            &unity,
            gtk::STYLE_PROVIDER_PRIORITY_USER,
        );

        let build = |native: bool| {
            let window = gtk::Window::new();
            if native {
                window.add_css_class("delima-native");
            }
            window.set_default_size(400, 300);
            let bar = gtk::HeaderBar::new();
            window.set_titlebar(Some(&bar));
            let button = gtk::Button::with_label("Go");
            let label = gtk::Label::new(Some("hello"));
            let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
            body.append(&button);
            body.append(&label);
            window.set_child(Some(&body));
            window.present();
            (window, bar, button, label)
        };
        let (_external, external_bar, external_button, external_label) = build(false);
        let (_native_window, _native_bar, native_button, native_label) = build(true);

        let bar_h = |bar: &gtk::HeaderBar| bar.measure(gtk::Orientation::Vertical, -1).1;
        let button_h = |button: &gtk::Button| button.measure(gtk::Orientation::Vertical, -1).1;
        let label_h = |label: &gtk::Label| label.measure(gtk::Orientation::Vertical, -1).1;

        // External: this stylesheet's chrome. Adwaita's own baseline already
        // measures 40/30 here, so the 1px palette border is the discriminator:
        // the compact block is the only thing that sets it.
        assert_eq!(bar_h(&external_bar), 44, "external headerbar is compact");
        // 30 = 20 content box + 4+4 padding + 1+1 border: the border is only
        // there because this stylesheet applies to the external window.
        assert_eq!(
            button_h(&external_button),
            30,
            "external button gets the compact geometry and its 1px border"
        );

        // Native: the scoping kept this stylesheet away entirely, so the
        // native provider's values survive. A label reads the same inherited
        // `color` cascade without the deprecated `Widget::style_context`.
        let external_color = external_label.style_context().color();
        assert!(
            external_color.red() > 0.8 && external_color.blue() > 0.8,
            "the external window keeps this stylesheet's foreground, got {external_color:?}"
        );
        let native_color = native_label.style_context().color();
        assert!(
            native_color.red() > 0.9 && native_color.green() < 0.1,
            "a delima-native window must keep the native provider's styling, got {native_color:?}"
        );
        // The native provider zeroes the button's box, so its height must be
        // just the label's text height; anything taller (30px for the compact
        // rule, or any added padding/border) proves stylesheet leakage. Read
        // the label height instead of hardcoding pixels: font metrics vary by
        // host and that is not what this test guards.
        assert_eq!(
            button_h(&native_button),
            label_h(&native_label),
            "a delima-native button must keep its own padding/border, not the compact one"
        );
        assert!(
            button_h(&native_button) < button_h(&external_button),
            "a delima-native button must be shorter than the compact one"
        );
    }

    #[test]
    fn markers_wrap_the_generated_block() {
        let css = block(&palette(true, false));
        assert!(css.starts_with(BEGIN));
        assert!(css.ends_with(END));
        assert_eq!(css.matches(BEGIN).count(), 1);
        assert_eq!(css.matches(END).count(), 1);
    }

    #[test]
    fn legacy_cherry_block_is_replaced_or_removed_without_losing_user_css() {
        let legacy = format!("{LEGACY_BEGIN}\n.old {{ color: red; }}\n{LEGACY_END}");
        let existing = format!("/* Before */\n{legacy}\n/* After */\n");
        let generated = block(&palette(false, false));
        let merged = merge(&existing, &generated);
        assert_eq!(merged, format!("/* Before */\n{generated}\n/* After */\n"));
        assert!(has_managed_block(&existing));
        assert_eq!(
            strip_managed_block(&existing),
            "/* Before */\n/* After */\n"
        );

        let duplicate = format!("{existing}{generated}\n");
        let merged = merge(&duplicate, &generated);
        assert!(!merged.contains(LEGACY_BEGIN));
        assert_eq!(merged.matches(BEGIN).count(), 1);
    }

    #[test]
    fn merge_preserves_user_css_before_and_after_the_markers() {
        let before = "/* my theme */\n@define-color mine #123456;\n";
        let after = "\n/* trailing user rules */\nwindow { opacity: 0.9; }\n";
        let existing = format!("{before}{}{after}", block(&palette(true, false)));
        let updated = merge(&existing, &block(&palette(false, false)));
        assert!(updated.starts_with(before), "prefix was rewritten");
        assert!(updated.ends_with(after), "suffix was rewritten");
        assert_eq!(updated.matches(BEGIN).count(), 1);
        assert_eq!(updated.matches(END).count(), 1);
        assert!(updated.contains("@define-color cu_bg #f6f6f7;"));
        assert!(!updated.contains("@define-color cu_bg #19191c;"));
    }

    #[test]
    fn merge_appends_to_a_user_file_without_markers() {
        let existing = "/* user */\n@define-color mine #123456;\n";
        let merged = merge(existing, &block(&palette(true, false)));
        assert!(merged.starts_with(existing));
        assert_eq!(merged.matches(BEGIN).count(), 1);
        assert!(merged.ends_with(&format!("{END}\n")));
    }

    #[test]
    fn merge_is_idempotent() {
        let generated = block(&palette(true, true));
        let once = merge("", &generated);
        let twice = merge(&once, &generated);
        assert_eq!(once, twice);
    }

    #[test]
    fn an_unclosed_marker_region_is_replaced_to_the_end() {
        let existing = "/* keep me */\n/* BEGIN DELIMA-GTK-UNITY */\nbroken { color: red; }\n";
        let merged = merge(existing, &block(&palette(true, false)));
        assert!(merged.starts_with("/* keep me */\n"));
        assert!(!merged.contains("broken { color: red; }"));
        assert_eq!(merged.matches(BEGIN).count(), 1);
        assert_eq!(merged.matches(END).count(), 1);
    }

    #[test]
    fn stripping_removes_only_the_managed_block() {
        let generated = block(&palette(true, false));
        let before = "/* my theme */\n@define-color mine #123456;\n";
        let after = "/* trailing user rules */\nwindow { opacity: 0.9; }\n";
        let existing = format!("{before}{generated}\n{after}");
        let stripped = strip_managed_block(&existing);
        assert!(!stripped.contains(BEGIN), "{stripped}");
        assert!(!stripped.contains(END), "{stripped}");
        assert!(stripped.contains("/* my theme */"));
        assert!(stripped.contains("@define-color mine #123456;"));
        assert!(stripped.contains("window { opacity: 0.9; }"));
        // The blank separator the removed block left behind is gone too, so a
        // resync does not slowly grow the file.
        assert!(!stripped.contains("\n\n\n"), "{stripped:?}");
        // Re-enabling appends a fresh block; the user's CSS still survives and
        // exactly one marker pair exists.
        let restored = merge(&stripped, &generated);
        assert!(restored.starts_with("/* my theme */"));
        assert!(restored.contains("/* trailing user rules */"));
        assert_eq!(restored.matches(BEGIN).count(), 1);
        assert_eq!(restored.matches(END).count(), 1);
    }

    #[test]
    fn stripping_an_empty_managed_file_reports_nothing_left() {
        // A `gtk.css` that only ever held the injected block: the caller
        // deletes it, so the result must be empty, not a lone newline.
        assert_eq!(strip_managed_block(&block(&palette(true, false))), "");
        assert_eq!(
            strip_managed_block(&format!("{}\n", block(&palette(false, true)))),
            ""
        );
        // Leading whitespace from an interrupted write counts as nothing.
        assert_eq!(
            strip_managed_block(&format!("\n\n{}\n\n", block(&palette(true, false)))),
            ""
        );
    }

    #[test]
    fn stripping_leaves_user_css_before_and_after_byte_identical() {
        let before = "/* my theme */\n@define-color mine #123456;\n";
        let after = "\n/* trailing user rules */\nwindow { opacity: 0.9; }\n";
        let existing = format!("{before}{}{after}", block(&palette(true, false)));
        let stripped = strip_managed_block(&existing);
        assert_eq!(
            stripped,
            format!("{before}{}", after.trim_start_matches('\n'))
        );
    }

    #[test]
    fn stripping_a_file_without_markers_is_a_no_op() {
        let plain = "/* user only */\nwindow { color: red; }\n";
        assert_eq!(strip_managed_block(plain), plain);
        assert_eq!(strip_managed_block(""), "");
    }

    #[test]
    fn stripping_an_unclosed_marker_region_drops_the_tail() {
        let existing = "/* keep me */\n/* BEGIN DELIMA-GTK-UNITY */\nbroken { color: red; }\n";
        let stripped = strip_managed_block(existing);
        assert_eq!(stripped, "/* keep me */\n");
    }

    #[test]
    fn accent_changes_only_rewrite_the_managed_region() {
        let mut appearance = Appearance {
            color_scheme: ColorScheme::Dark,
            ..Appearance::default()
        };
        let first = merge(
            "/* user */\n",
            &block(&Palette::resolve_with_system(&appearance, true)),
        );
        appearance.accent = AccentColor::DELIMA;
        let second = merge(
            &first,
            &block(&Palette::resolve_with_system(&appearance, true)),
        );
        assert!(second.starts_with("/* user */\n"));
        assert!(second.contains(&AccentColor::DELIMA.to_hex()));
        assert!(!second.contains(&AccentColor::OCEAN.to_hex()));
    }
}
