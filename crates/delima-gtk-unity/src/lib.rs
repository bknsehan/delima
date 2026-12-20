//! `delima-gtk-unity` — external GTK3/GTK4/Libadwaita theme sync and the XDG
//! desktop portal settings backend.
//!
//! DELIMA's own applications use Tupai and may draw translucent chrome.
//! Everything else on the desktop — stock GTK3 apps, GTK4 apps and Libadwaita
//! apps — has no DELIMA glass, so this crate publishes an **opaque** palette
//! derived from the same `appearance.conf` that Tupai watches:
//!
//! - `gtk-4.0/gtk.css`, `gtk-3.0/gtk.css` — marker-bounded palette + semi-boxy
//!   geometry, preserving user CSS outside the markers;
//! - `gtk-4.0/settings.ini`, `gtk-3.0/settings.ini` — dark preference only,
//!   preserving unrelated INI keys;
//! - `org.freedesktop.impl.portal.Settings` on
//!   `org.freedesktop.impl.portal.desktop.delima` — the sandboxed-app view of
//!   the same palette;
//! - `org.freedesktop.impl.portal.ScreenCast` — the monitor picker and
//!   PipeWire bridge used by browsers, OBS and Discord.
//!
//! Two binaries share the library:
//!
//! - `delima-gtk-unity sync|watch|status` — one-shot apply, daemon, inspection;
//! - `xdg-desktop-portal-delima` — the portal backend service.

pub mod access;
pub mod account;
pub mod app_chooser;
pub mod css;
pub mod dynamic_launcher;
pub mod email;
pub mod file_chooser;
pub mod gtk_runtime;
pub mod inhibit;
pub mod notification;
pub mod palette;
pub mod paths;
pub mod portal;
pub mod print;
pub mod screencast;
mod screencast_pw;
pub mod screenshot;
pub mod settings_ini;
pub mod sync;
pub mod wallpaper;
pub mod watch;

pub use palette::{Palette, resolve_dark, system_is_dark, system_is_dark_with};
pub use paths::Paths;
pub use sync::{
    SyncOutcome, SyncReport, sync_from_appearance, sync_from_appearance_at, sync_with_paths,
    uninject_css,
};
