//! `delima-greeter`: DELIMA's native `greetd`-compatible login manager.

pub mod config;
pub mod greetd;
#[cfg(feature = "layer-shell")]
pub mod layer_preload;
pub mod lock;
pub mod sessions;
pub mod ui;
pub mod users;
pub mod wallpaper;
