//! Tupai — a compact GTK4 design system for the DELIMA desktop environment.
//!
//! Tupai pairs a neutral desktop light/dark palette with semi-boxy geometry
//! (8px windows, 6px cards, 5px controls, 1px borders) and opt-in glass chrome
//! for header bars, sidebars and popovers. It deliberately stays on plain
//! `gtk4`: one CSS provider, no extra runtimes.

mod app;
pub mod app_icons;
mod card;
mod color_wheel;
pub mod context_menu;
mod css;
mod dialog;
mod drawing_color;
pub mod file_dialog;
mod headerbar;
pub mod i18n;
mod icons;
mod inspector;
pub mod mounts;
mod number_field;
mod palette;
mod sidebar;
mod switch;
#[cfg(test)]
mod test_support;
mod theme;
mod tool_rail;
mod window;

pub use app::TupaiApplication;
pub use card::TupaiCard;
pub use color_wheel::{TupaiColorWheel, TupaiColorWheelDialog};
pub use css::SurfaceTokens;
pub use dialog::{TupaiDialog, caption as dialog_caption, scrolled as dialog_scrolled};
pub use drawing_color::{DrawingColor, TupaiColorButton, TupaiColorPicker};
pub use file_dialog::*;
pub use headerbar::{GLASS_CLASS, TupaiHeaderBar};
pub use i18n::{tr, tr_args};
pub use inspector::{TupaiInspector, TupaiInspectorSection, TupaiSection};
pub use number_field::{NumberFieldSpec, TupaiNumberField};
pub use palette::TupaiPalette;
pub use sidebar::{SidebarItem, TupaiSidebar};
pub use switch::TupaiSwitch;
pub use theme::{
    AccentColor, Appearance, ColorScheme, DEFAULT_ICON_THEME, DEFAULT_SOUND_THEME,
    DEFAULT_UI_FONT_FAMILY, DEFAULT_UI_FONT_SIZE, IconBackground, IconStyle, PanelSize,
    SurfaceMode, ThemeManager, WallpaperTransition, WindowAnimation, appearance_path,
    current_surface_mode, load_appearance, save_appearance,
};
pub use tool_rail::{TupaiToolItem, TupaiToolRail};

pub use window::{HeaderMode, TupaiWindow};

/// Style-class names for common control variants.
pub mod style {
    /// Filled accent button.
    pub const PRIMARY: &str = "tupai-primary";
    /// Outlined destructive button.
    pub const DESTRUCTIVE: &str = "tupai-destructive";
    /// Borderless button.
    pub const FLAT: &str = "tupai-flat";
    /// Neutral secondary button (the default `button` treatment).
    pub const SECONDARY: &str = "tupai-secondary";
    /// Glass chrome treatment for header/sidebar/popover surfaces.
    pub const GLASS: &str = "tupai-glass";
    /// Selected state for sidebar rows.
    pub const SELECTED: &str = "tupai-selected";
}
