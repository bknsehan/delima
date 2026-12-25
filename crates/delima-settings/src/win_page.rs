//! `delima-win` (Wine / Proton) page: only reachable when a runner exists.

use std::path::Path;

use delima_settings::WinRunners;
use delima_settings::default_apps::{parse_conf_value, update_conf_content, write_atomic};
use delima_system::win::{self, WinPaths, WinProbe};
use gtk::Box as GtkBox;
use gtk::prelude::*;
use gtk::{Button, DropDown, StringList};
use tupai::style;

use crate::ui::{card, heading, key_value, label, padded, row};

/// Key written to `$XDG_DATA_HOME/delima-win/config.conf`.
const DEFAULT_RUNNER_KEY: &str = "default_runner";

/// Components `delima-win` composes into a prefix, with what each one does.
const COMPONENTS: [(&str, &str); 4] = [
    (
        "DXVK",
        "Translates Direct3D 9/10/11 to Vulkan, which is what makes most Windows games \
         playable at native speed.",
    ),
    (
        "VKD3D-Proton",
        "Translates Direct3D 12 to Vulkan for newer titles.",
    ),
    (
        "Wine-Mono",
        "Runs .NET applications without installing the Microsoft runtime into the prefix.",
    ),
    (
        "Wine-Gecko",
        "Provides the embedded browser engine some installers and launchers expect.",
    ),
];

/// Builds the `delima-win` page for the detected runners.
pub(crate) fn build(runners: &WinRunners) -> GtkBox {
    let probe = win::probe();
    let paths = win::paths();
    build_page(runners, &probe, paths.as_ref())
}

/// Builds the page from explicit probe and path values, for tests.
fn build_page(runners: &WinRunners, probe: &WinProbe, paths: Option<&WinPaths>) -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Wine and Proton runners detected on this machine, used for `.exe` click-to-run.",
    );

    let choices = runner_choices(runners, probe);
    let config_path = paths.map(|paths| paths.config.clone());
    let saved = config_path
        .as_deref()
        .and_then(load_default_runner)
        .filter(|saved| choices.iter().any(|choice| choice == saved));
    let selected = saved
        .clone()
        .or_else(|| choices.first().cloned())
        .unwrap_or_default();

    let detected = card(
        "Detected Runners",
        Some(
            "Searched on PATH, in the system binary directories, and in Steam's compatibilitytools.d.",
        ),
    );
    if choices.is_empty() {
        detected.add(&label("No runners detected.", Some("tupai-caption")));
    }
    for choice in &choices {
        let state = if *choice == selected {
            "default"
        } else {
            "available"
        };
        detected.add(&key_value(choice, state));
    }
    page.append(detected.widget());

    let default_runner = card(
        "Default Runner",
        Some("Used when a `.exe` is opened from the file manager or the taskbar."),
    );
    let runner_status = label("", Some("tupai-caption"));
    if choices.is_empty() {
        default_runner.add(&label(
            "No runner is available to select.",
            Some("tupai-caption"),
        ));
    } else {
        let labels: Vec<&str> = choices.iter().map(String::as_str).collect();
        let dropdown = DropDown::new(Some(StringList::new(&labels)), gtk::Expression::NONE);
        dropdown.set_halign(gtk::Align::Start);
        dropdown.set_hexpand(true);
        let selected_index = choices
            .iter()
            .position(|choice| *choice == selected)
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(0);
        dropdown.set_selected(selected_index);

        let choices_for_change = choices.clone();
        let status_for_change = runner_status.clone();
        let path_for_change = config_path.clone();
        dropdown.connect_selected_notify(move |dropdown| {
            let Some(choice) = usize::try_from(dropdown.selected())
                .ok()
                .and_then(|index| choices_for_change.get(index))
                .cloned()
            else {
                return;
            };
            let Some(path) = path_for_change.as_deref() else {
                status_for_change.set_label(
                    "Could not resolve $XDG_DATA_HOME/delima-win/config.conf.",
                );
                return;
            };
            match save_default_runner(path, &choice) {
                Ok(()) => status_for_change.set_label(&format!("Saved default runner: {choice}")),
                Err(error) => {
                    status_for_change.set_label(&format!("Could not save default runner: {error}"));
                }
            }
        });
        default_runner.add(&dropdown);
        default_runner.add(&runner_status);
    }
    default_runner.add(&label(
        "Switching the default runner re-launches the prefix with the chosen build.",
        Some("tupai-caption"),
    ));
    page.append(default_runner.widget());

    let tools = card(
        "Helper Tools",
        Some("Optional helpers used when installing components into a prefix."),
    );
    tools.add(&key_value(
        "winetricks",
        &tool_status(probe.winetricks.as_deref()),
    ));
    tools.add(&key_value(
        "protontricks",
        &tool_status(probe.protontricks.as_deref()),
    ));
    let manager_row = row(8);
    let manager = Button::with_label("Open Windows Apps Manager");
    manager.add_css_class(style::PRIMARY);
    let mocked = delima_system::mock();
    if mocked {
        manager.set_sensitive(false);
        manager.set_tooltip_text(Some(
            "Disabled in mocked runs so no external application is started.",
        ));
    }
    let manager_status = label("", Some("tupai-caption"));
    let manager_status_for_click = manager_status.clone();
    manager.connect_clicked(move |_| match launch_windows_manager(mocked) {
        Ok(()) => manager_status_for_click.set_label("Started delima-win."),
        Err(error) => {
            manager_status_for_click.set_label(&format!("Could not start delima-win: {error}"));
        }
    });
    manager_row.append(&manager);
    tools.add(&manager_row);
    tools.add(&manager_status);
    page.append(tools.widget());

    let catalog = card(
        "Component Catalog",
        Some("What delima-win installs into a prefix, and why each component is there."),
    );
    for (name, description) in COMPONENTS {
        catalog.add(&label(name, Some("tupai-value")));
        catalog.add(&label(description, Some("tupai-caption")));
    }
    page.append(catalog.widget());
    page
}

/// Merges runner labels from the optional-page probe and `delima_system::win`.
fn runner_choices(runners: &WinRunners, probe: &WinProbe) -> Vec<String> {
    let mut choices = runners.labels();
    for binary in [probe.wine.as_deref(), probe.wine64.as_deref()]
        .into_iter()
        .flatten()
    {
        let Some(name) = binary.file_name() else {
            continue;
        };
        let label = format!("Wine · {}", name.to_string_lossy());
        if !choices.contains(&label) {
            choices.push(label);
        }
    }
    for build in &probe.proton_builds {
        let label = format!("Proton · {}", build.name);
        if !choices.contains(&label) {
            choices.push(label);
        }
    }
    choices
}

fn load_default_runner(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_conf_value(&text, DEFAULT_RUNNER_KEY).filter(|value| !value.is_empty())
}

fn save_default_runner(path: &Path, runner: &str) -> Result<(), String> {
    if runner.trim().is_empty() || runner.contains(['\n', '\r']) {
        return Err("invalid runner name".to_string());
    }
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let updated = update_conf_content(&existing, DEFAULT_RUNNER_KEY, runner.trim());
    write_atomic(path, &updated)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

fn tool_status(path: Option<&Path>) -> String {
    match path {
        Some(path) => format!("Available — {}", path.display()),
        None => "Not installed".to_string(),
    }
}

fn launch_windows_manager(mocked: bool) -> Result<(), String> {
    if mocked {
        return Err("disabled in mocked runs".to_string());
    }
    std::process::Command::new("delima-win")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("could not run delima-win: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use delima_system::win::ProtonBuild;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(name: &str) -> PathBuf {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "delima-settings-win-page-{}-{name}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn runner_choices_merge_probe_and_existing_runners_without_duplicates() {
        let runners = WinRunners {
            wine: vec![PathBuf::from("/usr/bin/wine")],
            proton: vec![PathBuf::from("/opt/GE-Proton")],
        };
        let probe = WinProbe {
            wine: Some(PathBuf::from("/usr/bin/wine")),
            wine64: Some(PathBuf::from("/usr/bin/wine64")),
            winetricks: None,
            protontricks: None,
            umu_run: None,
            proton_builds: vec![
                ProtonBuild {
                    name: "GE-Proton".to_string(),
                    path: PathBuf::from("/opt/GE-Proton"),
                },
                ProtonBuild {
                    name: "Proton-Experimental".to_string(),
                    path: PathBuf::from("/opt/Proton-Experimental"),
                },
            ],
        };
        let choices = runner_choices(&runners, &probe);
        assert_eq!(
            choices,
            [
                "Wine · wine",
                "Proton · GE-Proton",
                "Wine · wine64",
                "Proton · Proton-Experimental",
            ]
        );
    }

    #[test]
    fn default_runner_round_trips_and_preserves_other_config_keys() {
        let dir = scratch("config");
        let path = dir.join("config.conf");
        std::fs::write(&path, "# keep\nprefix = game1\ndefault_runner=Old\n").unwrap();

        save_default_runner(&path, "Proton · GE-Proton").unwrap();
        assert_eq!(
            load_default_runner(&path).as_deref(),
            Some("Proton · GE-Proton")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep"));
        assert!(text.contains("prefix = game1"));
        assert!(text.contains("default_runner=Proton · GE-Proton"));

        save_default_runner(&path, "Wine · wine64").unwrap();
        assert_eq!(load_default_runner(&path).as_deref(), Some("Wine · wine64"));
        assert!(load_default_runner(&dir.join("missing.conf")).is_none());

        assert!(save_default_runner(&path, "").is_err());
        assert!(save_default_runner(&path, "bad\nrunner").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_status_reports_path_or_missing() {
        assert_eq!(tool_status(None), "Not installed");
        assert_eq!(
            tool_status(Some(Path::new("/usr/bin/winetricks"))),
            "Available — /usr/bin/winetricks"
        );
    }

    #[test]
    fn manager_launch_is_refused_in_mock_mode() {
        assert_eq!(
            launch_windows_manager(true),
            Err("disabled in mocked runs".to_string())
        );
    }

    #[gtk::test]
    fn page_exposes_manager_button_and_catalog() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let dir = scratch("page");
        let paths = win::paths_with(Some(&dir), None).unwrap();
        let runners = WinRunners {
            wine: vec![PathBuf::from("/usr/bin/wine")],
            proton: Vec::new(),
        };
        let probe = WinProbe {
            wine: Some(PathBuf::from("/usr/bin/wine")),
            winetricks: Some(PathBuf::from("/usr/bin/winetricks")),
            ..WinProbe::default()
        };
        let page = build_page(&runners, &probe, Some(&paths));
        let mut labels = Vec::new();
        collect_labels(page.upcast_ref(), &mut labels);
        assert!(labels.iter().any(|text| text == "Wine · wine"));
        assert!(labels.iter().any(|text| text == "Open Windows Apps Manager"));
        assert!(labels.iter().any(|text| text == "Component Catalog"));
        assert!(labels.iter().any(|text| text == "DXVK"));
        assert!(labels.iter().any(|text| text.contains("winetricks")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn collect_labels(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push(label.label().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_labels(&current, out);
            child = current.next_sibling();
        }
    }
}
