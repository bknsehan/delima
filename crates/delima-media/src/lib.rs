//! Pure model and media helpers for `delima-media`.

#![forbid(unsafe_code)]

pub mod mpris_service;
pub mod player;
pub mod playlist;
pub mod ui;

use std::ffi::OsString;
use std::path::PathBuf;

pub use ui::MediaWindow;

/// The application ID shared by the binary, windows and desktop integration.
pub const APP_ID: &str = "io.delima.DelimaMedia";
/// The product name shown in the title bar and taskbar.
pub const APP_NAME: &str = "Media Player";
/// The custom application icon name.
pub const ICON_NAME: &str = "delima-media";

/// Parsed command line options.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CliOptions {
    /// Media files and directories given on the command line, in order.
    pub paths: Vec<PathBuf>,
    /// Whether `-h` or `--help` was requested.
    pub help: bool,
}

impl CliOptions {
    /// Parses arguments without touching the filesystem.
    ///
    /// Every positional argument is kept; unknown `-` flags are ignored and
    /// `--` ends option parsing. Paths are expanded later by
    /// [`playlist::expand_inputs`].
    pub fn parse<I>(args: I) -> Self
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut options = Self::default();
        let mut positional = false;
        for arg in args {
            if !positional {
                if arg == "--" {
                    positional = true;
                    continue;
                }
                if arg == "--help" || arg == "-h" {
                    options.help = true;
                    continue;
                }
                if arg.to_string_lossy().starts_with('-') && arg != "-" {
                    continue;
                }
            }
            options.paths.push(PathBuf::from(arg));
        }
        options
    }
}

/// Command line help text.
#[must_use]
pub fn usage() -> &'static str {
    "Usage: delima-media [FILE|DIRECTORY]...\n\nPlay audio and video with Media Player.\n\nOptions:\n  -h, --help    Show this help\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "delima-media-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create fixture dir");
        dir
    }

    #[test]
    fn cli_keeps_every_positional_path_and_detects_help() {
        let options = CliOptions::parse([
            OsString::from("--unknown"),
            OsString::from("clip.mp4"),
            OsString::from("music"),
            OsString::from("--"),
            OsString::from("-dash-name.mp3"),
        ]);
        assert!(!options.help);
        assert_eq!(
            options.paths,
            vec![
                PathBuf::from("clip.mp4"),
                PathBuf::from("music"),
                PathBuf::from("-dash-name.mp3"),
            ]
        );

        let help = CliOptions::parse([OsString::from("-h")]);
        assert!(help.help);
        assert!(help.paths.is_empty());
        assert!(usage().contains("delima-media"));
    }

    #[test]
    fn cli_and_directory_discovery_filters_and_sorts_media() {
        let dir = fixture_dir("discovery");
        let music = dir.join("music");
        fs::create_dir_all(&music).expect("create music dir");
        fs::write(music.join("track10.mp3"), b"x").expect("write track10");
        fs::write(music.join("track2.flac"), b"x").expect("write track2");
        fs::write(music.join("notes.txt"), b"x").expect("write notes");
        fs::create_dir_all(music.join("nested")).expect("create nested dir");
        fs::write(music.join("nested/clip.webm"), b"x").expect("write nested clip");
        let loose = dir.join("loose.mp4");
        fs::write(&loose, b"x").expect("write loose");

        let options = CliOptions::parse([
            OsString::from(loose.as_os_str()),
            OsString::from(music.as_os_str()),
            OsString::from(loose.as_os_str()),
            OsString::from(dir.join("missing.mkv").as_os_str()),
        ]);
        let expanded = playlist::expand_inputs(&options.paths);
        let names: Vec<String> = expanded
            .iter()
            .map(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(names, vec!["loose.mp4", "track2.flac", "track10.mp3"]);

        let _ = fs::remove_dir_all(&dir);
        let _ = Path::new(&music);
    }
}
