//! `delima-text-editor`: lightweight Kate-style text and code editor.

#![forbid(unsafe_code)]

pub mod document;
pub mod fs_tree;
pub mod scheme;
pub mod ui;

/// Application ID used by GTK, D-Bus, and the desktop entry.
pub const APP_ID: &str = "io.delima.DelimaTextEditor";
/// Human-readable application name.
pub const APP_NAME: &str = "Text Editor";
/// Icon name resolved through Tupaicons / hicolor.
pub const ICON_NAME: &str = "delima-text-editor";
