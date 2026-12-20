//! `delima-gtk-unity` command line.
//!
//! - `sync` applies the current `appearance.conf` once;
//! - `watch` keeps the external GTK files in sync;
//! - `status` prints the resolved tokens and the target paths.

use std::process::ExitCode;

use tupai::{appearance_path, load_appearance};
use delima_gtk_unity::{Paths, SyncOutcome, palette, sync_from_appearance, watch};

const USAGE: &str = "\
delima-gtk-unity — external GTK3/GTK4/Libadwaita theme sync

USAGE:
    delima-gtk-unity [COMMAND]

COMMANDS:
    sync      Apply appearance.conf to the GTK3/GTK4 files once
    watch     Apply now and keep syncing on every appearance change
    status    Print the resolved tokens and target paths
    enable    Turn the external GTK theme on and sync now
    disable   Strip the injected gtk.css blocks and sync now
    -h, --help

ENVIRONMENT:
    DELIMA_APPEARANCE_FILE         Alternate appearance file
    DELIMA_GTK_UNITY_CONFIG_HOME   Alternate GTK config root (tests/packaging)
    XDG_CONFIG_HOME                Config root (defaults to ~/.config)
";

fn main() -> ExitCode {
    let command = std::env::args().nth(1).unwrap_or_else(|| "status".into());
    match command.as_str() {
        "sync" => sync(),
        "watch" => watch_forever(),
        "status" => status(),
        "enable" => toggle(true),
        "disable" => toggle(false),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("delima-gtk-unity: unknown command `{other}`");
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Flips the shared `gtk_unity` key, then syncs.
///
/// The key lives in `appearance.conf`, so the settings switch and this command
/// agree on one source of truth; every watching process picks the change up
/// from the same file.
fn toggle(enabled: bool) -> ExitCode {
    let path = appearance_path();
    let mut appearance = load_appearance(&path);
    appearance.gtk_unity = enabled;
    if let Err(error) = tupai::save_appearance(&path, appearance) {
        eprintln!(
            "delima-gtk-unity: could not write {}: {error}",
            path.display()
        );
        return ExitCode::FAILURE;
    }
    let appearance = load_appearance(&path);
    match sync_from_appearance(&appearance) {
        Ok(SyncOutcome::Applied(report)) => {
            println!(
                "external GTK theme {} · synced {} ({}), accent {}",
                if report.unity_enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                report.config_home.display(),
                if report.dark { "dark" } else { "light" },
                report.accent
            );
            for file in &report.files {
                println!("  {}", file.display());
            }
            ExitCode::SUCCESS
        }
        Ok(SyncOutcome::Skipped(reason)) => {
            eprintln!("skipped: {reason}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("delima-gtk-unity: sync failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn sync() -> ExitCode {
    let appearance = load_appearance(&appearance_path());
    match sync_from_appearance(&appearance) {
        Ok(SyncOutcome::Applied(report)) => {
            println!(
                "synced {} ({}), accent {}",
                report.config_home.display(),
                if report.dark { "dark" } else { "light" },
                report.accent
            );
            if !report.unity_enabled {
                println!("  external GTK theme off: managed blocks stripped");
            }
            for file in &report.files {
                println!("  {}", file.display());
            }
            ExitCode::SUCCESS
        }
        Ok(SyncOutcome::Skipped(reason)) => {
            eprintln!("skipped: {reason}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("delima-gtk-unity: sync failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn watch_forever() -> ExitCode {
    eprintln!("delima-gtk-unity: watching {}", appearance_path().display());
    let result = watch::run(|appearance| match sync_from_appearance(appearance) {
        Ok(SyncOutcome::Applied(report)) => {
            println!(
                "synced {} ({}), accent {}",
                report.config_home.display(),
                if report.dark { "dark" } else { "light" },
                report.accent
            );
        }
        Ok(SyncOutcome::Skipped(reason)) => eprintln!("skipped: {reason}"),
        Err(error) => eprintln!("delima-gtk-unity: sync failed: {error}"),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("delima-gtk-unity: watch failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn status() -> ExitCode {
    let appearance = load_appearance(&appearance_path());
    let dark = palette::resolve_dark(&appearance);
    let resolved = palette::Palette::resolve_with_system(&appearance, dark);

    println!("appearance: {}", appearance_path().display());
    println!(
        "scheme: {} (preference {})",
        if dark { "dark" } else { "light" },
        appearance.color_scheme.as_str()
    );
    println!(
        "surface mode: {} (external apps stay opaque)",
        appearance.surface_mode.as_str()
    );
    println!(
        "tinted surfaces: {}",
        if appearance.tinted_surfaces {
            "yes"
        } else {
            "no"
        }
    );
    println!(
        "external GTK theme: {}",
        if appearance.gtk_unity {
            "enabled"
        } else {
            "disabled (gtk.css blocks stripped)"
        }
    );
    println!("accent: {}", resolved.accent);
    // The names the stylesheet actually emits. `@cr_*` belongs to tupai, and
    // reusing it here let this block redefine tupai's own tokens.
    println!("tokens:");
    for (name, value) in [
        ("cu_bg", &resolved.bg),
        ("cu_content", &resolved.content),
        ("cu_chrome", &resolved.chrome),
        ("cu_surface", &resolved.surface),
        ("cu_text", &resolved.text),
        ("cu_text_muted", &resolved.text_muted),
        ("cu_border", &resolved.border),
        ("cu_accent", &resolved.accent),
        ("cu_on_accent", &resolved.on_accent),
        ("cu_destructive", &resolved.destructive),
    ] {
        println!("  {name:<16} {value}");
    }
    match Paths::detect() {
        Some(paths) => {
            println!("config home: {}", paths.config_home().display());
            println!("  gtk4 css:      {}", paths.gtk4_css().display());
            println!("  gtk3 css:      {}", paths.gtk3_css().display());
            println!("  gtk4 settings: {}", paths.gtk4_settings().display());
            println!("  gtk3 settings: {}", paths.gtk3_settings().display());
        }
        None => println!("config home: unavailable (set XDG_CONFIG_HOME or HOME)"),
    }
    println!(
        "portal: {} at {}",
        delima_gtk_unity::portal::BUS_NAME,
        delima_gtk_unity::portal::OBJECT_PATH
    );
    ExitCode::SUCCESS
}
