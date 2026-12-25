//! Login Screen page: configures `greeter.conf` and previews `delima-greeter`.

use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use delima_greeter::config::{
    GreeterConfig, SYSTEM_CONFIG_PATH, load as load_greeter_config, load_effective, save_atomic,
    system_wallpaper_path, user_config_path,
};
use delima_greeter::sessions::{SessionEntry, discover_sessions, pick_default_session};
use delima_greeter::users::{
    ACCOUNTS_ICONS_DIR, FACE_FILE_NAME, SYSTEM_AVATARS_DIR, USER_AVATAR_CACHE_RELATIVE,
    is_readable_file,
};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, DropDown, Expander, Label, ScrolledWindow,
    StringList, gio,
};
use tupai::{
    ColorScheme, ThemeManager, TupaiCard, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode,
    TupaiSwitch, TupaiWindow, style,
};

use crate::ui::{card, heading, key_value, label, padded, row};

const GREETER_ENV: &str = "DELIMA_GREETER";
const GREETER_PROGRAM: &str = "delima-greeter";

/// System probe state for the Login Screen integration card.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GreeterProbe {
    pub greeter_binary: Option<PathBuf>,
    pub greetd_installed: bool,
    pub greetd_service_state: String,
    pub system_config_present: bool,
}

/// Builds the Login Screen settings page.
pub(crate) fn build(window: &TupaiWindow, theme: &ThemeManager) -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Configure DELIMA's native greetd login screen, sync it with your desktop theme, or preview it safely.",
    );

    let config_path = user_config_path();
    let initial = load_effective(None);
    let state = Rc::new(RefCell::new(initial));
    let sessions = Rc::new(discover_sessions());

    let instructions_label: Rc<RefCell<Option<Label>>> = Rc::new(RefCell::new(None));

    let system_cfg_value = label(
        &system_config_summary(Path::new(SYSTEM_CONFIG_PATH)),
        Some("tupai-value"),
    );
    let refresh_system_status: Rc<dyn Fn()> = {
        let system_cfg_value = system_cfg_value.clone();
        Rc::new(move || {
            system_cfg_value.set_label(&system_config_summary(Path::new(SYSTEM_CONFIG_PATH)));
        })
    };

    page.append(
        appearance_card(
            window,
            theme,
            &config_path,
            &state,
            &sessions,
            &refresh_system_status,
            &instructions_label,
        )
        .widget(),
    );
    page.append(
        integration_card(&config_path, &system_cfg_value, &state, &instructions_label).widget(),
    );
    page
}

fn appearance_card(
    window: &TupaiWindow,
    theme: &ThemeManager,
    config_path: &Path,
    state: &Rc<RefCell<GreeterConfig>>,
    sessions: &Rc<Vec<SessionEntry>>,
    refresh_system_status: &Rc<dyn Fn()>,
    instructions_label: &Rc<RefCell<Option<Label>>>,
) -> TupaiCard {
    let card = card(
        "Login Screen Appearance",
        Some(
            "Saved to your user greeter.conf; apply it to /etc/delima/greeter.conf so greetd uses it at boot.",
        ),
    );

    let sync_row = row(8);
    let match_theme = Button::with_label("Match Current Desktop Theme");
    match_theme.add_css_class(style::SECONDARY);
    let apply_system = Button::with_label("Apply to System Login Screen");
    apply_system.add_css_class(style::PRIMARY);
    sync_row.append(&match_theme);
    sync_row.append(&apply_system);
    card.add(&sync_row);

    let status_hint = label("", Some("tupai-caption"));
    card.add(&status_hint);

    let syncing = Rc::new(Cell::new(false));

    // ---- Color scheme radios ----------------------------------------------
    card.add(&label("Color Scheme", Some("tupai-caption")));
    let schemes = [
        (ColorScheme::Dark, "Dark"),
        (ColorScheme::Light, "Light"),
        (ColorScheme::System, "System"),
    ];
    let radios: Vec<(ColorScheme, CheckButton)> = schemes
        .iter()
        .map(|(scheme, text)| (*scheme, CheckButton::with_label(text)))
        .collect();
    for (_, radio) in &radios[1..] {
        radio.set_group(Some(&radios[0].1));
    }
    let radio_row = row(14);
    for (scheme, radio) in &radios {
        radio.set_active(state.borrow().color_scheme == *scheme);
        radio_row.append(radio);
    }
    card.add(&radio_row);

    // ---- 24-hour clock toggle ---------------------------------------------
    let clock_row = GtkBox::new(gtk::Orientation::Horizontal, 8);
    clock_row.set_halign(Align::Fill);
    let clock_title = label("24-Hour Clock", None);
    clock_title.set_wrap(false);
    clock_title.set_hexpand(true);
    let clock_switch = TupaiSwitch::with_active(state.borrow().clock_24h);
    clock_row.append(&clock_title);
    clock_row.append(clock_switch.widget());
    card.add(&clock_row);

    // ---- Wallpaper picker -------------------------------------------------
    card.add(&label("Wallpaper", Some("tupai-caption")));
    let wallpaper_label = label(
        &greeter_wallpaper_summary(&state.borrow()),
        Some("tupai-caption"),
    );
    card.add(&wallpaper_label);
    let wp_actions = row(8);
    let choose_wp = Button::with_label("Choose Image…");
    choose_wp.add_css_class(style::SECONDARY);
    let clear_wp = Button::with_label("Use Built-in Gradient");
    clear_wp.add_css_class(style::FLAT);
    wp_actions.append(&choose_wp);
    wp_actions.append(&clear_wp);
    card.add(&wp_actions);

    // ---- Default session dropdown -----------------------------------------
    card.add(&label("Default Session", Some("tupai-caption")));
    let mut session_items = vec!["First available (prefer DELIMA)".to_string()];
    session_items.extend(sessions.iter().map(|s| s.display_name.clone()));
    let session_refs: Vec<&str> = session_items.iter().map(String::as_str).collect();
    let session_dropdown =
        DropDown::new(Some(StringList::new(&session_refs)), gtk::Expression::NONE);
    session_dropdown.set_halign(Align::Start);
    let selected_session = state
        .borrow()
        .default_session
        .as_deref()
        .filter(|pref| !pref.trim().is_empty())
        .map(|pref| {
            if sessions.is_empty() {
                0
            } else {
                pick_default_session(sessions, Some(pref)) + 1
            }
        })
        .unwrap_or(0);
    session_dropdown.set_selected(u32::try_from(selected_session).unwrap_or(0));
    card.add(&session_dropdown);

    // ---- Persistence wiring -----------------------------------------------
    let persist = {
        let config_path = config_path.to_path_buf();
        let state = state.clone();
        let status_hint = status_hint.clone();
        let instructions_label = instructions_label.clone();
        Rc::new(move |message: &str| {
            let result = save_atomic(&config_path, &state.borrow());
            match result {
                Ok(()) => status_hint.set_label(message),
                Err(err) => status_hint
                    .set_label(&format!("Could not save {}: {err}", config_path.display())),
            }
            if let Some(code) = instructions_label.borrow().as_ref() {
                code.set_label(&format_setup_instructions(&config_path));
            }
        })
    };

    for (scheme, radio) in &radios {
        let scheme = *scheme;
        let state = state.clone();
        let syncing = syncing.clone();
        let persist = persist.clone();
        radio.connect_toggled(move |btn| {
            if syncing.get() || !btn.is_active() {
                return;
            }
            state.borrow_mut().color_scheme = scheme;
            persist(&format!(
                "Saved login screen color scheme ({}).",
                scheme.as_str()
            ));
        });
    }

    {
        let state = state.clone();
        let syncing = syncing.clone();
        let persist = persist.clone();
        clock_switch.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            state.borrow_mut().clock_24h = enabled;
            persist(if enabled {
                "Saved 24-hour login clock."
            } else {
                "Saved 12-hour login clock."
            });
        });
    }

    {
        let window = window.clone();
        let state = state.clone();
        let wallpaper_label = wallpaper_label.clone();
        let persist = persist.clone();
        choose_wp.connect_clicked(move |_| {
            let picker =
                TupaiFilePicker::new(Some(window.window()), TupaiFilePickerMode::OpenFiles);
            picker.set_title("Choose a login screen wallpaper");
            picker.set_filters(&[TupaiFileFilter {
                label: "Images".to_string(),
                patterns: ["*.png", "*.jpg", "*.jpeg", "*.webp", "*.avif"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            }]);
            if let Some(parent) = state.borrow().wallpaper.as_deref().and_then(Path::parent) {
                picker.set_initial_folder(parent);
            }
            let state = state.clone();
            let wallpaper_label = wallpaper_label.clone();
            let persist = persist.clone();
            picker.connect_accept(move |paths| {
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                state.borrow_mut().wallpaper = Some(path.clone());
                wallpaper_label.set_label(&path.display().to_string());
                persist("Saved login screen wallpaper.");
            });
            picker.present();
        });
    }

    {
        let state = state.clone();
        let wallpaper_label = wallpaper_label.clone();
        let persist = persist.clone();
        clear_wp.connect_clicked(move |_| {
            state.borrow_mut().wallpaper = None;
            wallpaper_label.set_label(&greeter_wallpaper_summary(&state.borrow()));
            persist("Cleared login screen wallpaper (using built-in gradient).");
        });
    }

    {
        let state = state.clone();
        let sessions = sessions.clone();
        let syncing = syncing.clone();
        let persist = persist.clone();
        session_dropdown.connect_selected_notify(move |dropdown| {
            if syncing.get() {
                return;
            }
            let idx = dropdown.selected() as usize;
            let chosen = if idx == 0 {
                None
            } else {
                sessions.get(idx - 1).map(|s| s.id.clone())
            };
            state.borrow_mut().default_session = chosen.clone();
            match chosen {
                Some(id) => persist(&format!("Saved default login session ({id}).")),
                None => persist("Saved default login session (first available)."),
            }
        });
    }

    {
        let theme = theme.clone();
        let state = state.clone();
        let syncing = syncing.clone();
        let radios = radios.clone();
        let clock_switch = clock_switch.clone();
        let wallpaper_label = wallpaper_label.clone();
        let persist = persist.clone();
        match_theme.connect_clicked(move |_| {
            let appearance = resolved_greeter_appearance(&theme.appearance(), theme.is_dark());
            {
                let mut cfg = state.borrow_mut();
                cfg.sync_from_appearance(&appearance);
                cfg.wallpaper = appearance.wallpaper.clone();
            }
            syncing.set(true);
            let cfg = state.borrow();
            for (scheme, radio) in &radios {
                radio.set_active(cfg.color_scheme == *scheme);
            }
            clock_switch.set_active(cfg.clock_24h);
            wallpaper_label.set_label(&greeter_wallpaper_summary(&cfg));
            drop(cfg);
            syncing.set(false);
            persist("Matched desktop theme (scheme, chrome, accent, wallpaper, and clock).");
        });
    }

    {
        let config_path = config_path.to_path_buf();
        let state = state.clone();
        let status_hint = status_hint.clone();
        let refresh_system_status = refresh_system_status.clone();
        let apply_btn = apply_system.clone();
        apply_system.connect_clicked(move |_| {
            if let Err(err) = save_atomic(&config_path, &state.borrow()) {
                status_hint.set_label(&format!("Could not save {}: {err}", config_path.display()));
                return;
            }
            if delima_system::mock() {
                status_hint.set_label(
                    "Mock mode: skipped pkexec; copy the command under Setup & Rollback Commands below.",
                );
                return;
            }
            apply_to_system_login_screen(
                &config_path,
                &apply_btn,
                &status_hint,
                &refresh_system_status,
            );
        });
    }

    card
}

fn integration_card(
    config_path: &Path,
    system_cfg_value: &Label,
    state: &Rc<RefCell<GreeterConfig>>,
    instructions_label: &Rc<RefCell<Option<Label>>>,
) -> TupaiCard {
    let card = card(
        "Preview & System Integration",
        Some(
            "Inspect local greetd readiness, launch a safe preview window, or copy the Arch setup commands.",
        ),
    );

    let probe = probe_greeter_system();
    let greeter_status = match &probe.greeter_binary {
        Some(path) => format!("Found ({})", path.display()),
        None => "Not found next to delima-settings or in PATH".to_string(),
    };
    let greetd_status = if probe.greetd_installed {
        format!("Installed · service {}", probe.greetd_service_state)
    } else {
        "Not installed".to_string()
    };

    card.add(&key_value("delima-greeter", &greeter_status));
    card.add(&key_value("greetd", &greetd_status));
    let system_cfg_row = GtkBox::new(gtk::Orientation::Horizontal, 10);
    let system_cfg_key = label("System config", Some("tupai-popover-key"));
    system_cfg_key.set_width_chars(22);
    system_cfg_row.append(&system_cfg_key);
    system_cfg_row.append(system_cfg_value);
    card.add(&system_cfg_row);

    let actions = row(8);
    let preview_btn = Button::with_label("Preview Login Screen");
    preview_btn.add_css_class(style::PRIMARY);
    actions.append(&preview_btn);
    card.add(&actions);

    let launch_hint = label("", Some("tupai-caption"));
    card.add(&launch_hint);

    {
        let launch_hint = launch_hint.clone();
        preview_btn.connect_clicked(move |_| match launch_greeter_preview() {
            Ok(()) => launch_hint.set_label("Launched delima-greeter --preview."),
            Err(err) => launch_hint.set_label(&err),
        });
    }

    let instructions_text = {
        let cfg = state.borrow();
        format_setup_instructions_for(config_path, &cfg, user_home_dir().as_deref())
    };
    let expander = Expander::new(Some("Arch Linux / greetd Setup & Rollback Commands"));
    let scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .min_content_height(170)
        .build();
    let code = Label::new(Some(&instructions_text));
    code.add_css_class("tupai-caption");
    code.set_selectable(true);
    *instructions_label.borrow_mut() = Some(code.clone());
    code.set_xalign(0.0);
    code.set_margin_top(8);
    code.set_margin_bottom(8);
    code.set_margin_start(8);
    code.set_margin_end(8);
    scroller.set_child(Some(&code));
    expander.set_child(Some(&scroller));
    card.add(&expander);

    card
}

/// Resolves a system-following color scheme to the desktop's effective
/// dark/light palette before saving it for the isolated greeter user.
fn resolved_greeter_appearance(
    appearance: &tupai::Appearance,
    desktop_is_dark: bool,
) -> tupai::Appearance {
    let mut resolved = appearance.clone();
    if resolved.color_scheme == ColorScheme::System {
        resolved.color_scheme = if desktop_is_dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        };
    }
    resolved
}

fn system_config_summary(path: &Path) -> String {
    if path.is_file() {
        format!("{} present", path.display())
    } else {
        format!("Not present ({})", path.display())
    }
}

fn classify_pkexec_outcome(
    exited: bool,
    exit_status: i32,
    stderr: Option<&str>,
) -> Result<(), String> {
    if exited && exit_status == 0 {
        return Ok(());
    }
    let stderr_trimmed = stderr.map(str::trim).unwrap_or_default();
    let lower = stderr_trimmed.to_ascii_lowercase();
    if (exited
        && (exit_status == 126 || exit_status == 127)
        && (lower.is_empty()
            || lower.contains("dismiss")
            || lower.contains("cancel")
            || lower.contains("not authorized")))
        || lower.contains("dismiss")
        || lower.contains("cancelled")
        || lower.contains("canceled")
    {
        return Err(
            "Authorization cancelled; system login screen config was not changed.".to_string(),
        );
    }
    if !stderr_trimmed.is_empty() {
        return Err(format!(
            "Could not update {SYSTEM_CONFIG_PATH}: {stderr_trimmed}"
        ));
    }
    if exited {
        Err(format!(
            "Could not update {SYSTEM_CONFIG_PATH} (pkexec exited with status {exit_status})."
        ))
    } else {
        Err(format!(
            "Could not update {SYSTEM_CONFIG_PATH} (pkexec terminated abnormally)."
        ))
    }
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn is_world_readable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if metadata.permissions().mode() & 0o004 == 0 {
        return false;
    }
    let mut current = path.parent();
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() {
            break;
        }
        let Ok(metadata) = std::fs::metadata(dir) else {
            return false;
        };
        if metadata.permissions().mode() & 0o001 == 0 {
            return false;
        }
        if dir == Path::new("/") {
            break;
        }
        current = dir.parent();
    }
    true
}

/// Whether `path` must be copied out of the user's private tree before the
/// `greeter` user can read it.
#[must_use]
pub(crate) fn wallpaper_needs_system_staging(path: &Path, home: Option<&Path>) -> bool {
    if !path.is_file() {
        return false;
    }
    if home.is_some_and(|home| path.starts_with(home)) {
        return true;
    }
    !is_world_readable(path)
}

fn staged_greeter_config(config: &GreeterConfig, system_wallpaper: Option<&Path>) -> String {
    let mut staged = config.clone();
    staged.wallpaper = system_wallpaper.map(Path::to_path_buf);
    staged.to_config()
}

#[cfg(test)]
fn build_system_apply_argv(
    staged_config: &Path,
    wallpaper: Option<(&Path, &Path)>,
) -> Vec<OsString> {
    let script = if wallpaper.is_some() {
        "set -eu\ninstall -Dm644 \"$2\" \"$3\"\ninstall -Dm644 \"$1\" \"$4\"\n"
    } else {
        "set -eu\ninstall -Dm644 \"$1\" \"$2\"\nrm -f /etc/delima/greeter-wallpaper.*\n"
    };
    let mut argv: Vec<OsString> = vec![
        "pkexec".into(),
        "sh".into(),
        "-c".into(),
        script.into(),
        "delima-system-apply".into(),
        staged_config.as_os_str().to_os_string(),
    ];
    if let Some((source, destination)) = wallpaper {
        argv.push(source.as_os_str().to_os_string());
        argv.push(destination.as_os_str().to_os_string());
        argv.push(SYSTEM_CONFIG_PATH.into());
    } else {
        argv.push(SYSTEM_CONFIG_PATH.into());
    }
    argv
}

fn push_apply_arg(argv: &mut Vec<OsString>, value: &Path) -> usize {
    argv.push(value.as_os_str().to_os_string());
    argv.len() - 5
}

fn build_system_apply_argv_full(
    config_source: &Path,
    appearance_source: Option<&Path>,
    wallpaper: Option<(&Path, &Path)>,
    avatar: Option<(&Path, &Path)>,
) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![
        "pkexec".into(),
        "sh".into(),
        "-c".into(),
        String::new().into(),
        "delima-system-apply".into(),
    ];
    let mut script = String::from("set -eu\n");
    let config_arg = push_apply_arg(&mut argv, config_source);
    let config_destination = push_apply_arg(&mut argv, Path::new(SYSTEM_CONFIG_PATH));
    script.push_str(&format!(
        "install -Dm644 \"${config_arg}\" \"${config_destination}\"\n"
    ));
    if let Some((source, destination)) = wallpaper {
        let source_arg = push_apply_arg(&mut argv, source);
        let destination_arg = push_apply_arg(&mut argv, destination);
        script.push_str(&format!(
            "install -Dm644 \"${source_arg}\" \"${destination_arg}\"\n"
        ));
    } else {
        script.push_str("rm -f /etc/delima/greeter-wallpaper.*\n");
    }
    if let Some(appearance) = appearance_source {
        let source_arg = push_apply_arg(&mut argv, appearance);
        let destination_arg = push_apply_arg(&mut argv, Path::new("/etc/delima/appearance.conf"));
        script.push_str(&format!(
            "install -Dm644 \"${source_arg}\" \"${destination_arg}\"\n"
        ));
    }
    if let Some((source, destination)) = avatar {
        let source_arg = push_apply_arg(&mut argv, source);
        let destination_arg = push_apply_arg(&mut argv, destination);
        script.push_str(&format!(
            "install -Dm644 \"${source_arg}\" \"${destination_arg}\"\n"
        ));
    }
    argv[3] = script.into();
    argv
}

struct PreparedSystemInstall {
    config_source: PathBuf,
    temp_config: Option<PathBuf>,
    wallpaper: Option<(PathBuf, PathBuf)>,
    appearance_source: PathBuf,
    temp_appearance: Option<PathBuf>,
    avatar: Option<(PathBuf, PathBuf)>,
}

fn write_staged_config(text: &str) -> std::io::Result<PathBuf> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "delima-greeter-staged-{}-{serial}.conf",
        std::process::id()
    ));
    std::fs::write(&path, text)?;
    Ok(path)
}

fn current_install_username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "user".to_string())
}

fn avatar_install_plan(
    home: Option<&Path>,
    username: &str,
    accounts_icon_dir: &Path,
) -> Option<(PathBuf, PathBuf)> {
    let home = home?;
    let username = username.trim();
    if username.is_empty()
        || username == "."
        || username == ".."
        || username.contains('/')
        || username.contains('\0')
    {
        return None;
    }
    // A readable AccountsService icon is already shared with the greeter.
    if is_readable_file(&accounts_icon_dir.join(username)) {
        return None;
    }
    let source = [
        home.join(USER_AVATAR_CACHE_RELATIVE),
        home.join(FACE_FILE_NAME),
    ]
    .into_iter()
    .find(|candidate| is_readable_file(candidate))?;
    let destination = Path::new(SYSTEM_AVATARS_DIR).join(format!("{username}.png"));
    Some((source, destination))
}

fn prepare_system_install(
    user_conf: &Path,
    config: &GreeterConfig,
    home: Option<&Path>,
) -> std::io::Result<PreparedSystemInstall> {
    let appearance = tupai::appearance_path();
    let username = current_install_username();
    prepare_system_install_for(
        user_conf,
        config,
        home,
        &username,
        Some(&appearance),
        Path::new(ACCOUNTS_ICONS_DIR),
    )
}

fn prepare_system_install_for(
    user_conf: &Path,
    config: &GreeterConfig,
    home: Option<&Path>,
    username: &str,
    appearance_source: Option<&Path>,
    accounts_icon_dir: &Path,
) -> std::io::Result<PreparedSystemInstall> {
    let wallpaper = config
        .wallpaper
        .as_deref()
        .filter(|wallpaper| {
            wallpaper.is_file()
                && wallpaper_needs_system_staging(wallpaper, home)
                && system_wallpaper_path(wallpaper).is_some()
        })
        .and_then(|wallpaper| {
            system_wallpaper_path(wallpaper)
                .map(|destination| (wallpaper.to_path_buf(), destination))
        });
    let (config_source, temp_config) = if let Some((_, destination)) = wallpaper.as_ref() {
        let text = staged_greeter_config(config, Some(destination));
        let staged = write_staged_config(&text)?;
        (staged.clone(), Some(staged))
    } else {
        (user_conf.to_path_buf(), None)
    };

    let mut appearance = appearance_source
        .filter(|path| is_readable_file(path))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| tupai::Appearance::parse(&text))
        .unwrap_or_else(|| config.to_appearance());
    if let Some((_, destination)) = wallpaper.as_ref() {
        appearance.wallpaper = Some(destination.clone());
    }
    let staged_appearance = write_staged_config(&appearance.to_config())?;

    let avatar = avatar_install_plan(home, username, accounts_icon_dir);
    Ok(PreparedSystemInstall {
        config_source,
        temp_config,
        wallpaper,
        appearance_source: staged_appearance.clone(),
        temp_appearance: Some(staged_appearance),
        avatar,
    })
}

pub(crate) fn apply_to_system_login_screen(
    user_conf: &Path,
    apply_btn: &Button,
    status_hint: &Label,
    refresh_system_status: &Rc<dyn Fn()>,
) {
    if !delima_system::tool_available("pkexec") && !Path::new("/usr/bin/pkexec").is_file() {
        status_hint.set_label(
            "pkexec is unavailable; use the manual sudo command under Setup & Rollback Commands below.",
        );
        return;
    }

    let config = load_greeter_config(user_conf);
    let home = user_home_dir();
    let prepared = match prepare_system_install(user_conf, &config, home.as_deref()) {
        Ok(prepared) => prepared,
        Err(err) => {
            status_hint.set_label(&format!(
                "Could not stage the system login screen files: {err}"
            ));
            return;
        }
    };
    let PreparedSystemInstall {
        config_source,
        temp_config,
        wallpaper,
        appearance_source,
        temp_appearance,
        avatar,
    } = prepared;
    let argv = build_system_apply_argv_full(
        &config_source,
        Some(&appearance_source),
        wallpaper
            .as_ref()
            .map(|(source, destination)| (source.as_path(), destination.as_path())),
        avatar
            .as_ref()
            .map(|(source, destination)| (source.as_path(), destination.as_path())),
    );
    let borrowed: Vec<&OsStr> = argv.iter().map(|arg| arg.as_os_str()).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let subprocess = match gio::Subprocess::newv(&borrowed, flags) {
        Ok(proc_handle) => proc_handle,
        Err(err) => {
            if let Some(path) = temp_config.as_deref() {
                let _ = std::fs::remove_file(path);
            }
            if let Some(path) = temp_appearance.as_deref() {
                let _ = std::fs::remove_file(path);
            }
            status_hint.set_label(&format!(
                "Could not start pkexec ({err}); use the manual sudo command below."
            ));
            return;
        }
    };

    apply_btn.set_sensitive(false);
    status_hint.set_label("Waiting for administrator authorization…");

    let apply_weak = apply_btn.downgrade();
    let status_weak = status_hint.downgrade();
    let refresh_system_status = refresh_system_status.clone();
    let conf_display = user_conf.display().to_string();
    let staged_wallpaper = wallpaper.map(|(_, destination)| destination.display().to_string());
    let staged_avatar = avatar.map(|(_, destination)| destination.display().to_string());
    let finished = subprocess.clone();
    subprocess.communicate_utf8_async(None, gio::Cancellable::NONE, move |res| {
        if let Some(path) = temp_config.as_deref() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = temp_appearance.as_deref() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(btn) = apply_weak.upgrade() {
            btn.set_sensitive(true);
        }
        refresh_system_status();
        let Some(status) = status_weak.upgrade() else {
            return;
        };
        match res {
            Ok((_, stderr)) => {
                let exited = finished.has_exited();
                let code = if exited { finished.exit_status() } else { -1 };
                match classify_pkexec_outcome(exited, code, stderr.as_deref()) {
                    Ok(()) => {
                        let mut extras = Vec::new();
                        if let Some(destination) = &staged_wallpaper {
                            extras.push(format!("wallpaper {destination}"));
                        }
                        if let Some(destination) = &staged_avatar {
                            extras.push(format!("avatar {destination}"));
                        }
                        extras.push("/etc/delima/appearance.conf".to_string());
                        status.set_label(&format!(
                            "Applied {conf_display} to {SYSTEM_CONFIG_PATH} and staged {}.",
                            extras.join(", ")
                        ));
                    }
                    Err(msg) => status.set_label(&msg),
                }
            }
            Err(err) => {
                status.set_label(&format!("Could not update {SYSTEM_CONFIG_PATH}: {err}"));
            }
        }
    });
}

fn greeter_wallpaper_summary(config: &GreeterConfig) -> String {
    config.wallpaper.as_deref().map_or_else(
        || "Built-in gradient".to_string(),
        |path| {
            if path.is_file() {
                path.display().to_string()
            } else {
                format!("Missing wallpaper file: {}", path.display())
            }
        },
    )
}

/// Resolves the `delima-greeter` binary from `$DELIMA_GREETER`, `exe_dir`, or `PATH`.
#[must_use]
pub(crate) fn resolve_greeter_binary(
    explicit: Option<&OsStr>,
    exe_dir: Option<&Path>,
    path: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit
        && !explicit.is_empty()
    {
        let candidate = PathBuf::from(explicit);
        return candidate.is_file().then_some(candidate);
    }
    if let Some(dir) = exe_dir {
        let candidate = dir.join(GREETER_PROGRAM);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    path.and_then(|paths| {
        std::env::split_paths(paths)
            .map(|dir| dir.join(GREETER_PROGRAM))
            .find(|candidate| candidate.is_file())
    })
}

fn greeter_binary() -> Option<PathBuf> {
    let explicit = std::env::var_os(GREETER_ENV);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path = std::env::var_os("PATH");
    resolve_greeter_binary(explicit.as_deref(), exe_dir.as_deref(), path.as_deref())
}

fn launch_greeter_preview() -> Result<(), String> {
    let bin = greeter_binary().ok_or_else(|| {
        "delima-greeter was not found next to delima-settings or in PATH.".to_string()
    })?;
    std::process::Command::new(bin)
        .arg("--preview")
        .spawn()
        .map(drop)
        .map_err(|err| format!("Could not start delima-greeter: {err}"))
}

fn probe_greeter_system() -> GreeterProbe {
    let greetd_installed =
        delima_system::tool_available("greetd") || Path::new("/usr/bin/greetd").is_file();
    let greetd_service_state = if !greetd_installed || delima_system::mock() {
        if greetd_installed {
            "unknown (mock)".to_string()
        } else {
            "not installed".to_string()
        }
    } else {
        probe_systemd_enabled("greetd")
    };
    let greeter_binary_found = greeter_binary();
    GreeterProbe {
        greeter_binary: greeter_binary_found,
        greetd_installed,
        greetd_service_state,
        system_config_present: Path::new(SYSTEM_CONFIG_PATH).is_file(),
    }
}

fn probe_systemd_enabled(unit: &str) -> String {
    let Ok(output) = std::process::Command::new("systemctl")
        .args(["is-enabled", unit])
        .output()
    else {
        return "unknown".to_string();
    };
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    if output.status.success() {
        "enabled".to_string()
    } else {
        "disabled".to_string()
    }
}

/// Formats read-only Arch Linux setup and rollback commands for `greeter.conf` & `greetd`.
#[must_use]
pub(crate) fn format_setup_instructions(user_conf: &Path) -> String {
    let config = load_greeter_config(user_conf);
    format_setup_instructions_for(user_conf, &config, user_home_dir().as_deref())
}

/// Formats setup commands for the given greeter configuration, including a
/// system-readable wallpaper copy when the wallpaper lives in the user's home.
#[must_use]
pub(crate) fn format_setup_instructions_for(
    user_conf: &Path,
    config: &GreeterConfig,
    home: Option<&Path>,
) -> String {
    let conf = user_conf.display();
    let wallpaper_copy = config
        .wallpaper
        .as_deref()
        .filter(|path| path.is_file() && wallpaper_needs_system_staging(path, home))
        .and_then(|path| {
            system_wallpaper_path(path).map(|destination| {
                format!(
                    "# The greeter user cannot read your home wallpaper; stage a copy:\nsudo install -Dm644 \"{}\" {}\n",
                    path.display(),
                    destination.display()
                )
            })
        })
        .unwrap_or_default();
    format!(
        "\
# 1. Install greetd with your package manager (e.g. pacman -S greetd, dnf install greetd, or apt install greetd):
sudo install -Dm644 /usr/share/doc/delima-desktop/greetd-delima.toml /etc/greetd/config.toml

# 2. Sync your user greeter configuration system-wide:
{wallpaper_copy}sudo install -Dm644 \"{conf}\" {SYSTEM_CONFIG_PATH}

# 3. Enable greetd (if switching from gdm):
sudo systemctl disable gdm
sudo systemctl enable greetd

# Rollback to gdm if needed:
sudo systemctl disable greetd
sudo systemctl enable gdm"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_color_scheme_resolves_to_explicit_dark_or_light() {
        let appearance = tupai::Appearance {
            color_scheme: ColorScheme::System,
            ..tupai::Appearance::default()
        };
        assert_eq!(
            resolved_greeter_appearance(&appearance, true).color_scheme,
            ColorScheme::Dark
        );
        assert_eq!(
            resolved_greeter_appearance(&appearance, false).color_scheme,
            ColorScheme::Light
        );

        let dark = tupai::Appearance {
            color_scheme: ColorScheme::Dark,
            ..tupai::Appearance::default()
        };
        assert_eq!(
            resolved_greeter_appearance(&dark, false).color_scheme,
            ColorScheme::Dark
        );
        let light = tupai::Appearance {
            color_scheme: ColorScheme::Light,
            ..tupai::Appearance::default()
        };
        assert_eq!(
            resolved_greeter_appearance(&light, true).color_scheme,
            ColorScheme::Light
        );
    }

    #[test]
    fn setup_instructions_include_sync_enable_and_rollback() {
        let text = format_setup_instructions(Path::new("/home/alice/.config/delima/greeter.conf"));
        assert!(text.contains("/etc/delima/greeter.conf"));
        assert!(text.contains("systemctl enable greetd"));
        assert!(text.contains("systemctl enable gdm"));
    }

    #[test]
    fn resolve_greeter_binary_prefers_explicit_then_exe_dir() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "delima-settings-greeter-bin-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("delima-greeter");
        std::fs::write(&bin, "").unwrap();

        assert_eq!(
            resolve_greeter_binary(Some(bin.as_os_str()), None, None),
            Some(bin.clone())
        );
        assert_eq!(
            resolve_greeter_binary(None, Some(&dir), None),
            Some(bin.clone())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gtk::test]
    fn greeter_page_build_smoke_test() {
        if gtk::gdk::Display::default().is_none() {
            return;
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let appearance_path = std::env::temp_dir().join(format!(
            "delima-settings-greeter-smoke-{}-{unique}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(appearance_path.clone());
        let app = gtk::Application::builder()
            .application_id("io.delima.DelimaSettingsGreeterTest")
            .build();
        let _ = app.register(gtk::gio::Cancellable::NONE);
        let window = TupaiWindow::new(&app, "Settings Test");
        let page = build(&window, &theme);
        assert!(page.first_child().is_some());

        fn has_button_with_label(widget: &gtk::Widget, target: &str) -> bool {
            if let Ok(btn) = widget.clone().downcast::<Button>()
                && btn.label().as_deref() == Some(target)
            {
                return true;
            }
            let mut child = widget.first_child();
            while let Some(c) = child {
                if has_button_with_label(&c, target) {
                    return true;
                }
                child = c.next_sibling();
            }
            false
        }
        assert!(has_button_with_label(
            page.upcast_ref(),
            "Match Current Desktop Theme"
        ));
        assert!(has_button_with_label(
            page.upcast_ref(),
            "Apply to System Login Screen"
        ));

        window.window().close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[test]
    fn pkexec_outcome_classification_handles_success_cancel_and_error() {
        assert!(classify_pkexec_outcome(true, 0, None).is_ok());
        let cancelled = classify_pkexec_outcome(true, 126, Some("Request dismissed"))
            .expect_err("126 should fail");
        assert!(cancelled.contains("cancelled"));
        let err = classify_pkexec_outcome(true, 1, Some("install: permission denied"))
            .expect_err("1 should fail");
        assert!(err.contains("permission denied"));
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "delima-settings-greeter-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn system_wallpaper_path_preserves_supported_extensions() {
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.JPG")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.jpg"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.jpeg")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.jpeg"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.png")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.png"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.webp")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.webp"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.avif")),
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.avif"))
        );
        assert_eq!(
            system_wallpaper_path(Path::new("/home/alice/wall.bmp")),
            None
        );
    }

    #[test]
    fn home_or_non_world_readable_wallpaper_needs_staging() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("staging-decision");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let picture = dir.join("wall.png");
        std::fs::write(&picture, b"image").unwrap();
        std::fs::set_permissions(&picture, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(wallpaper_needs_system_staging(&picture, Some(&dir)));
        assert!(!wallpaper_needs_system_staging(&picture, None));

        std::fs::set_permissions(&picture, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(wallpaper_needs_system_staging(&picture, None));
        assert!(!wallpaper_needs_system_staging(
            &dir.join("missing.png"),
            Some(&dir)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_apply_command_passes_paths_as_positional_arguments() {
        let staged_config = Path::new("/home/alice/.config/delima/staged greeter.conf");
        let wallpaper_source = Path::new("/home/alice/Pictures/wall paper.png");
        let wallpaper_destination = Path::new("/etc/delima/greeter-wallpaper.png");
        let argv = build_system_apply_argv(
            staged_config,
            Some((wallpaper_source, wallpaper_destination)),
        );
        assert_eq!(argv[0], OsString::from("pkexec"));
        assert_eq!(argv[1], OsString::from("sh"));
        assert_eq!(argv[2], OsString::from("-c"));
        let script = argv[3].to_string_lossy();
        assert!(script.contains("\"$1\""));
        assert!(script.contains("\"$2\""));
        assert!(script.contains("\"$3\""));
        assert!(script.contains("\"$4\""));
        assert!(script.contains("install -Dm644"));
        assert!(!script.contains("/home/alice"));
        assert!(!script.contains("wall paper"));
        assert_eq!(argv[5].as_os_str(), staged_config.as_os_str());
        assert_eq!(argv[6].as_os_str(), wallpaper_source.as_os_str());
        assert_eq!(argv[7].as_os_str(), wallpaper_destination.as_os_str());
        assert_eq!(argv[8], OsString::from(SYSTEM_CONFIG_PATH));

        let no_wallpaper =
            build_system_apply_argv(Path::new("/home/alice/.config/delima/greeter.conf"), None);
        let script = no_wallpaper[3].to_string_lossy();
        assert!(script.contains("install -Dm644 \"$1\" \"$2\""));
        assert!(script.contains("rm -f /etc/delima/greeter-wallpaper.*"));
        assert!(!script.contains("/home/alice"));
        assert_eq!(
            no_wallpaper[5].as_os_str(),
            Path::new("/home/alice/.config/delima/greeter.conf").as_os_str()
        );
        assert_eq!(no_wallpaper[6], OsString::from(SYSTEM_CONFIG_PATH));
    }

    #[test]
    fn staged_config_points_to_system_wallpaper_and_preserves_fields() {
        let config = GreeterConfig {
            color_scheme: ColorScheme::Light,
            wallpaper: Some(PathBuf::from("/home/alice/wall.png")),
            clock_24h: true,
            default_session: Some("delima.desktop".to_string()),
            last_user: Some("alice".to_string()),
            ..GreeterConfig::default()
        };
        let text = staged_greeter_config(
            &config,
            Some(Path::new("/etc/delima/greeter-wallpaper.png")),
        );
        let staged = GreeterConfig::parse(&text);
        assert_eq!(
            staged.wallpaper,
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.png"))
        );
        assert_eq!(staged.color_scheme, ColorScheme::Light);
        assert!(staged.clock_24h);
        assert_eq!(staged.default_session.as_deref(), Some("delima.desktop"));
        assert_eq!(staged.last_user.as_deref(), Some("alice"));
    }

    #[test]
    fn prepare_system_install_stages_home_wallpaper_and_config_copy() {
        let dir = scratch_dir("prepare-install");
        let picture = dir.join("wall.png");
        std::fs::write(&picture, b"image").unwrap();
        let user_conf = dir.join("greeter.conf");
        let config = GreeterConfig {
            wallpaper: Some(picture.clone()),
            ..GreeterConfig::default()
        };
        let isolated_icons = dir.join("icons");
        std::fs::create_dir_all(&isolated_icons).unwrap();

        let prepared = prepare_system_install_for(
            &user_conf,
            &config,
            Some(&dir),
            "alice",
            None,
            &isolated_icons,
        )
        .unwrap();
        assert_eq!(
            prepared.wallpaper,
            Some((picture, PathBuf::from("/etc/delima/greeter-wallpaper.png")))
        );
        let staged_path = prepared.temp_config.clone().expect("staged config copy");
        assert_ne!(prepared.config_source, user_conf);
        let staged = GreeterConfig::parse(&std::fs::read_to_string(&staged_path).unwrap());
        assert_eq!(
            staged.wallpaper,
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.png"))
        );
        let appearance_temp = prepared.temp_appearance.clone().expect("staged appearance");
        let appearance = tupai::Appearance::parse(
            &std::fs::read_to_string(&prepared.appearance_source).unwrap(),
        );
        assert_eq!(
            appearance.wallpaper,
            Some(PathBuf::from("/etc/delima/greeter-wallpaper.png"))
        );
        assert!(prepared.avatar.is_none());
        let _ = std::fs::remove_file(&staged_path);
        let _ = std::fs::remove_file(&appearance_temp);

        let builtin = prepare_system_install_for(
            &user_conf,
            &GreeterConfig::default(),
            Some(&dir),
            "alice",
            None,
            &isolated_icons,
        )
        .unwrap();
        assert_eq!(builtin.config_source, user_conf);
        assert!(builtin.temp_config.is_none());
        assert!(builtin.wallpaper.is_none());
        if let Some(path) = builtin.temp_appearance {
            let _ = std::fs::remove_file(path);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_system_install_stages_local_avatar_unless_accounts_icon_is_readable() {
        let dir = scratch_dir("avatar-staging");
        let home = dir.join("home");
        let cache = home.join(USER_AVATAR_CACHE_RELATIVE);
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, b"cache-avatar").unwrap();
        let face = home.join(FACE_FILE_NAME);
        std::fs::write(&face, b"face-avatar").unwrap();
        let user_conf = dir.join("greeter.conf");
        let isolated_icons = dir.join("icons");
        std::fs::create_dir_all(&isolated_icons).unwrap();
        let appearance = dir.join("appearance.conf");
        std::fs::write(&appearance, "accent=#10b981\nwallpaper=\n").unwrap();

        let prepared = prepare_system_install_for(
            &user_conf,
            &GreeterConfig::default(),
            Some(&home),
            "alice",
            Some(&appearance),
            &isolated_icons,
        )
        .unwrap();
        assert_eq!(
            prepared.avatar,
            Some((
                cache.clone(),
                PathBuf::from("/etc/delima/avatars/alice.png")
            ))
        );

        let argv = build_system_apply_argv_full(
            &prepared.config_source,
            Some(&prepared.appearance_source),
            None,
            prepared
                .avatar
                .as_ref()
                .map(|(source, destination)| (source.as_path(), destination.as_path())),
        );
        let script = argv[3].to_string_lossy();
        assert!(script.contains("install -Dm644 \"$1\" \"$2\""));
        assert!(script.contains("rm -f /etc/delima/greeter-wallpaper.*"));
        assert_eq!(
            script.matches("install -Dm644").count(),
            3,
            "config, appearance.conf and avatar must be staged in one pkexec prompt: {script}"
        );
        assert!(argv.contains(&OsString::from("/etc/delima/appearance.conf")));
        assert!(argv.contains(&OsString::from("/etc/delima/avatars/alice.png")));
        assert!(!script.contains("/home/"));

        if let Some(path) = prepared.temp_appearance {
            let _ = std::fs::remove_file(path);
        }

        // When AccountsService already exposes a readable icon, skip the
        // redundant /etc/delima/avatars copy.
        let accounts_icon = isolated_icons.join("alice");
        std::fs::write(&accounts_icon, b"accounts-icon").unwrap();
        let prepared_skip = prepare_system_install_for(
            &user_conf,
            &GreeterConfig::default(),
            Some(&home),
            "alice",
            Some(&appearance),
            &isolated_icons,
        )
        .unwrap();
        assert!(prepared_skip.avatar.is_none());
        if let Some(path) = prepared_skip.temp_appearance {
            let _ = std::fs::remove_file(path);
        }

        // `.face` is used when the cache PNG is absent.
        std::fs::remove_file(&cache).unwrap();
        std::fs::remove_file(&accounts_icon).unwrap();
        let prepared_face = prepare_system_install_for(
            &user_conf,
            &GreeterConfig::default(),
            Some(&home),
            "alice",
            Some(&appearance),
            &isolated_icons,
        )
        .unwrap();
        assert_eq!(
            prepared_face.avatar,
            Some((face, PathBuf::from("/etc/delima/avatars/alice.png")))
        );
        if let Some(path) = prepared_face.temp_appearance {
            let _ = std::fs::remove_file(path);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_instructions_include_wallpaper_copy_for_home_wallpaper() {
        let dir = scratch_dir("setup-instructions");
        let picture = dir.join("wall.png");
        std::fs::write(&picture, b"image").unwrap();
        let config = GreeterConfig {
            wallpaper: Some(picture.clone()),
            ..GreeterConfig::default()
        };

        let text = format_setup_instructions_for(
            Path::new("/home/alice/.config/delima/greeter.conf"),
            &config,
            Some(&dir),
        );
        assert!(text.contains(&format!(
            "sudo install -Dm644 \"{}\" /etc/delima/greeter-wallpaper.png",
            picture.display()
        )));
        assert!(text.contains(
            "sudo install -Dm644 \"/home/alice/.config/delima/greeter.conf\" /etc/delima/greeter.conf"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
