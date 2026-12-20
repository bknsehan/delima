//! `Super` compact Start Sheet: anchored above the bottom bar with a fixed,
//! calm footprint (~30–35% of screen) hosting Pinned / All Apps / Search / Edit
//! and a single-row Settings & Power footer.

use std::cell::Cell;
use std::f64::consts::FRAC_PI_2;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gdk::prelude::GdkCairoContextExt;
use gtk::gdk_pixbuf::{InterpType, Pixbuf};
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DrawingArea, EventControllerKey, Label, Orientation,
    PropagationPhase,
};

use crate::desktop_apps::DesktopApp;
use crate::launcher::Launcher;
use crate::launcher_store::LauncherStore;
use crate::pin_state::PinState;
use crate::session_bar::{SessionAction, SessionBar};
use crate::shell_ui::glass_box;

/// Outer margin keeping the compact Start Sheet clear of screen edges.
pub const OVERVIEW_MARGIN: i32 = 24;
/// Fixed width ceiling for the compact Start Sheet on large displays.
const LAUNCHER_MAX_W: i32 = 560;

/// Computes the compact Start Sheet `(width, height)` for `scale` percent.
///
/// `output_w`/`output_h` are logical work-area dimensions (already clear of
/// the panel). The scaled sheet never grows past that area: the launcher grid
/// keeps its own scroller, so a large scale on a small output scrolls instead
/// of hanging off the display.
#[must_use]
pub fn compact_sheet_size(output_w: i32, output_h: i32, scale: u8) -> (i32, i32) {
    let factor = f64::from(tupai::Appearance::clamp_launcher_scale(scale)) / 100.0;
    let base_w = (output_w * 38 / 100).clamp(480, LAUNCHER_MAX_W);
    let base_h = (output_h * 46 / 100).clamp(360, 460);
    let scaled_w = (f64::from(base_w) * factor).round() as i32;
    let scaled_h = (f64::from(base_h) * factor).round() as i32;
    let max_w = (output_w - 32).max(320);
    let max_h = (output_h - 80).max(260);
    let w = scaled_w
        .clamp(480, LAUNCHER_MAX_W * 3 / 2)
        .min(max_w);
    let h = scaled_h.clamp(360, 690).min(max_h);
    (w, h)
}

/// Current user's profile identity for the Start Sheet footer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProfileInfo {
    username: String,
    display_name: String,
    avatar: Option<PathBuf>,
}

impl ProfileInfo {
    fn initials(&self) -> String {
        initials_for(&self.display_name)
    }
}

/// Squircle avatar + name button; clicking opens the Accounts settings page.
#[derive(Clone)]
struct ProfileCard {
    button: Button,
    avatar_host: GtkBox,
    name_label: Label,
    generation: Rc<Cell<u64>>,
}

impl ProfileCard {
    fn update(&self, info: &ProfileInfo) {
        self.name_label.set_label(&info.display_name);
        let tooltip = format!("{} (@{}) — Open Accounts", info.display_name, info.username);
        self.button.set_tooltip_text(Some(&tooltip));
        self.button.update_property(&[gtk::accessible::Property::Label(&format!(
            "Account settings for {}",
            info.display_name
        ))]);
        while let Some(child) = self.avatar_host.first_child() {
            self.avatar_host.remove(&child);
        }
        self.avatar_host.append(&avatar_widget(
            info.avatar.as_deref(),
            &info.initials(),
            26,
        ));
    }

    /// Reloads the profile immediately from local files, then merges an
    /// optional AccountsService read off the GTK thread.
    fn refresh(&self) {
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        let local = load_local_profile();
        self.update(&local);
        if delima_system::mock() {
            return;
        }
        let card = self.clone();
        let username = local.username.clone();
        gtk::glib::spawn_future_local(async move {
            let result = gtk::gio::spawn_blocking(move || accounts_service_profile(&username)).await;
            if card.generation.get() != generation {
                return;
            }
            let Ok(Some((real_name, icon))) = result else {
                return;
            };
            let mut info = local;
            if let Some(real_name) = real_name {
                info.display_name = real_name;
            }
            if let Some(icon) = icon.filter(|path| path.is_file())
                && info.avatar.is_none()
            {
                info.avatar = Some(icon);
            }
            card.update(&info);
        });
    }
}

/// Start Sheet controller.
pub struct Drawer {
    root: GtkBox,
    launcher: Launcher,
    launcher_card: GtkBox,
    session_box: GtkBox,
    profile: ProfileCard,
    _profile_monitors: Vec<gtk::gio::FileMonitor>,
    on_close: Rc<dyn Fn()>,
    /// Last requested overlay `(width, height)`, reapplied when the scale changes.
    size: Cell<(i32, i32)>,
    /// Start Sheet scale in percent.
    scale: Cell<u8>,
}

impl Drawer {
    pub fn new(
        apps: Vec<DesktopApp>,
        launcher_store: LauncherStore,
        pins: PinState,
        on_settings: impl Fn() + 'static,
        on_session: impl Fn(SessionAction) + 'static,
        on_close: impl Fn() + 'static,
    ) -> Self {
        let on_settings = Rc::new(on_settings);
        let on_close: Rc<dyn Fn()> = Rc::new(on_close);
        // Transparent overlay container: clicking anywhere outside the floating
        // Start card closes the sheet cleanly.
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("tupai-overview");
        root.set_halign(Align::Fill);
        root.set_valign(Align::Fill);
        root.set_hexpand(true);
        root.set_vexpand(true);

        let content = GtkBox::new(Orientation::Vertical, 0);
        content.set_halign(Align::Center);
        content.set_valign(Align::End);
        content.set_hexpand(true);
        content.set_vexpand(true);
        content.set_margin_bottom(56);
        root.append(&content);

        // Compact floating Start card above the centered bottom bar.
        let launcher_card = glass_box(Orientation::Vertical, 8, "tupai-overview-card");
        launcher_card.add_css_class("tupai-overview-launcher");
        launcher_card.add_css_class("tupai-start-sheet");
        launcher_card.set_halign(Align::Center);
        launcher_card.set_valign(Align::End);
        let launcher = Launcher::new(
            apps,
            launcher_store,
            pins,
            {
                let on_settings = on_settings.clone();
                move || on_settings()
            },
            {
                let on_close = on_close.clone();
                move || on_close()
            },
        );
        launcher.widget().set_vexpand(true);
        launcher_card.append(launcher.widget());

        let footer_divider = GtkBox::new(Orientation::Horizontal, 0);
        footer_divider.add_css_class("tupai-sheet-divider");
        launcher_card.append(&footer_divider);

        let session_box = GtkBox::new(Orientation::Horizontal, 8);
        session_box.add_css_class("tupai-sheet-footer");
        session_box.set_halign(Align::Center);
        let profile = build_profile_card(on_close.clone());
        session_box.append(&profile.button);
        let session = SessionBar::new(move || on_settings(), on_session);
        session.widget().set_halign(Align::Center);
        session_box.append(session.widget());
        launcher_card.append(&session_box);

        content.append(&launcher_card);

        let monitors = watch_profile_files(&profile);
        profile.refresh();
        let drawer = Self {
            root,
            launcher,
            launcher_card,
            session_box,
            profile,
            _profile_monitors: monitors,
            on_close,
            size: Cell::new((0, 0)),
            scale: Cell::new(tupai::Appearance::DEFAULT_LAUNCHER_SCALE),
        };
        drawer.wire();
        drawer
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Locks the compact Start Sheet to fixed dimensions for the output.
    pub fn set_overview_size(&self, width: i32, height: i32) {
        self.size.set((width, height));
        self.apply_size();
    }

    /// Applies the Launcher Scale without changing tile choices or groups.
    pub fn set_scale(&self, percent: u8) {
        let percent = tupai::Appearance::clamp_launcher_scale(percent);
        if self.scale.replace(percent) == percent {
            return;
        }
        self.launcher.set_scale(percent);
        self.apply_size();
    }

    fn apply_size(&self) {
        let (width, height) = self.size.get();
        if width <= 0 || height <= 0 {
            return;
        }
        self.root.set_size_request(width, height);
        let (sheet_w, sheet_h) = compact_sheet_size(width, height, self.scale.get());
        let grid_w = (sheet_w - 28).max(120);
        let grid_h = (sheet_h - 138).max(180);
        self.launcher.set_grid_viewport(grid_w, grid_h);
        self.launcher.set_columns(launcher_columns(sheet_w));
        self.launcher_card.set_size_request(sheet_w, sheet_h);
    }

    pub fn focus_search(&self) {
        self.profile.refresh();
        self.launcher.focus_search();
    }

    pub fn clear_search(&self) {
        self.launcher.clear_search();
    }

    /// Calls `write` after every launcher page switch (see
    /// `Launcher::watch_probe`).
    #[cfg_attr(not(feature = "layer-shell"), allow(dead_code))]
    pub fn watch_probe(&self, write: Rc<dyn Fn()>) {
        self.launcher.watch_probe(write);
    }

    /// Geometry and state of the launcher chrome, in the overlay window's
    /// coordinate space, for the nested verification (`DELIMA_OVERLAY_PROBE`).
    ///
    /// Rectangles are only emitted for mapped widgets, so a probe reader can
    /// tell "the page is not laid out yet" from "the widget moved".
    #[must_use]
    #[cfg_attr(not(feature = "layer-shell"), allow(dead_code))]
    pub fn probe_report(&self, window: &gtk::Window) -> Option<String> {
        // No surface-size gate: a page switch must be reported even before the
        // compositor configured the freshly expanded surface, and the reader
        // only uses the rectangles while the overlay layer is actually open.
        let (width, height) = (window.width(), window.height());
        let mut lines = vec![
            format!("overlay {width} {height}"),
            self.launcher.probe_state(),
        ];
        for (name, widget) in self.launcher.probe_widgets() {
            if !widget.is_mapped() {
                continue;
            }
            let Some(bounds) = widget.compute_bounds(window) else {
                continue;
            };
            if bounds.width() < 1.0 || bounds.height() < 1.0 {
                continue;
            }
            lines.push(format!(
                "rect {name} {} {} {} {}",
                bounds.x().round() as i32,
                bounds.y().round() as i32,
                bounds.width().round() as i32,
                bounds.height().round() as i32
            ));
        }
        Some(lines.join("\n"))
    }

    fn wire(&self) {
        // Clicking any empty background/scrim area outside the Start Sheet
        // card (or empty padding inside it) dismisses it just like Escape.
        {
            let on_close = self.on_close.clone();
            let mut interactive_roots: Vec<gtk::Widget> = vec![self.session_box.clone().upcast()];
            if let Some(edit_page) = self.launcher.edit_page_widget() {
                interactive_roots.push(edit_page);
            }
            let press_on_empty = Rc::new(std::cell::Cell::new(false));
            let click = gtk::GestureClick::new();
            click.set_button(gtk::gdk::BUTTON_PRIMARY);
            {
                let interactive_roots = interactive_roots.clone();
                let press_on_empty = press_on_empty.clone();
                click.connect_pressed(move |gesture, _, x, y| {
                    let Some(root) = gesture.widget() else {
                        press_on_empty.set(false);
                        return;
                    };
                    let picked = root.pick(x, y, gtk::PickFlags::DEFAULT);
                    let empty =
                        !is_interactive_overview_target(&root, picked.as_ref(), &interactive_roots);
                    press_on_empty.set(empty);
                });
            }
            click.connect_released(move |gesture, _, x, y| {
                if !press_on_empty.replace(false) {
                    return;
                }
                let Some(root) = gesture.widget() else {
                    return;
                };
                let picked = root.pick(x, y, gtk::PickFlags::DEFAULT);
                if !is_interactive_overview_target(&root, picked.as_ref(), &interactive_roots) {
                    on_close();
                }
            });
            self.root.add_controller(click);
        }
        // Escape closes cleanly.
        let on_close = self.on_close.clone();
        let key = EventControllerKey::new();
        key.set_propagation_phase(PropagationPhase::Capture);
        key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk::gdk::Key::Escape {
                on_close();
            }
            gtk::glib::Propagation::Proceed
        });
        self.root.add_controller(key);
    }
}

/// Returns `true` when `picked` belongs to an interactive overview control or
/// region (app tile, search bar, Edit Apps, session bar).
fn is_interactive_overview_target(
    root: &gtk::Widget,
    picked: Option<&gtk::Widget>,
    interactive_roots: &[gtk::Widget],
) -> bool {
    let mut current = picked.cloned();
    while let Some(widget) = current {
        if interactive_roots.iter().any(|item| widget == *item) {
            return true;
        }
        if widget.is::<gtk::Button>()
            || widget.is::<gtk::FlowBoxChild>()
            || widget.is::<gtk::ListBoxRow>()
            || widget.is::<gtk::Entry>()
            || widget.is::<gtk::SearchEntry>()
            || widget.is::<gtk::Text>()
            || widget.is::<gtk::PasswordEntry>()
            || widget.is::<gtk::Scrollbar>()
            || widget.is::<gtk::Switch>()
            || widget.is::<gtk::CheckButton>()
            || widget.is::<gtk::DropDown>()
            || widget.is::<gtk::Popover>()
            || widget.has_css_class("tupai-switch")
            || widget.has_css_class("tupai-segmented")
        {
            return true;
        }
        if widget == *root {
            break;
        }
        current = widget.parent();
    }
    false
}

/// Number of columns the Start Sheet uses at its compact width.
#[must_use]
pub fn launcher_columns(width: i32) -> u32 {
    if width >= 720 { 5 } else { 4 }
}

fn build_profile_card(on_activate: Rc<dyn Fn()>) -> ProfileCard {
    let button = Button::new();
    button.add_css_class("tupai-profile-pill");
    button.set_valign(Align::Center);
    button.set_tooltip_text(Some("Account settings"));

    let content = GtkBox::new(Orientation::Horizontal, 7);
    content.set_valign(Align::Center);
    let avatar_host = GtkBox::new(Orientation::Horizontal, 0);
    avatar_host.set_valign(Align::Center);
    avatar_host.set_size_request(26, 26);
    let name_label = Label::new(None);
    name_label.add_css_class("tupai-profile-name");
    name_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name_label.set_max_width_chars(12);
    name_label.set_valign(Align::Center);
    content.append(&avatar_host);
    content.append(&name_label);
    button.set_child(Some(&content));

    let card = ProfileCard {
        button: button.clone(),
        avatar_host,
        name_label,
        generation: Rc::new(Cell::new(0)),
    };
    button.connect_clicked(move |button| {
        match crate::settings_launch::launch_settings(Some("accounts")) {
            Ok(()) => on_activate(),
            Err(message) => button.set_tooltip_text(Some(&message)),
        }
    });
    card
}

fn accounts_service_profile(username: &str) -> Option<(Option<String>, Option<PathBuf>)> {
    let connection = gtk::gio::bus_get_sync(gtk::gio::BusType::System, gtk::gio::Cancellable::NONE)
        .ok()?;
    let params = (username,).to_variant();
    let reply_type = gtk::glib::VariantTy::new("(o)").ok()?;
    let reply = connection
        .call_sync(
            Some("org.freedesktop.Accounts"),
            "/org/freedesktop/Accounts",
            "org.freedesktop.Accounts",
            "FindUserByName",
            Some(&params),
            Some(reply_type),
            gtk::gio::DBusCallFlags::NONE,
            750,
            gtk::gio::Cancellable::NONE,
        )
        .ok()?;
    let path: String = reply.child_value(0).get()?;
    let params = ("org.freedesktop.Accounts.User",).to_variant();
    let reply_type = gtk::glib::VariantTy::new("(a{sv})").ok()?;
    let reply = connection
        .call_sync(
            Some("org.freedesktop.Accounts"),
            path.as_str(),
            "org.freedesktop.DBus.Properties",
            "GetAll",
            Some(&params),
            Some(reply_type),
            gtk::gio::DBusCallFlags::NONE,
            750,
            gtk::gio::Cancellable::NONE,
        )
        .ok()?;
    let properties = reply.child_value(0);
    let dict = gtk::glib::VariantDict::new(Some(&properties));
    let real_name = dict
        .lookup::<String>("RealName")
        .ok()
        .flatten()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    let icon = dict
        .lookup::<String>("IconFile")
        .ok()
        .flatten()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from);
    Some((real_name, icon))
}

fn load_local_profile() -> ProfileInfo {
    let username = gtk::glib::user_name().to_string_lossy().into_owned();
    let fallback_name = gtk::glib::real_name().to_string_lossy().into_owned();
    let home = gtk::glib::home_dir();
    let passwd = std::env::var_os("DELIMA_PASSWD_PATH")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/passwd"));
    let text = std::fs::read_to_string(passwd).unwrap_or_default();
    let (display_name, home) = profile_from_passwd(&text, &username, &home).unwrap_or_else(|| {
        let name = if fallback_name.trim().is_empty() {
            username.clone()
        } else {
            fallback_name.trim().to_string()
        };
        (name, home)
    });
    let display_name = if display_name.trim().is_empty() {
        username.clone()
    } else {
        display_name
    };
    let avatar = local_avatar_path(&home, &username);
    ProfileInfo {
        username,
        display_name,
        avatar,
    }
}

fn profile_from_passwd(text: &str, username: &str, home: &Path) -> Option<(String, PathBuf)> {
    for line in text.lines() {
        let mut fields = line.splitn(7, ':');
        let (Some(name), Some(_), Some(_), Some(_), Some(gecos), Some(dir), Some(_)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        if name != username {
            continue;
        }
        let display_name = gecos
            .split(',')
            .next()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(username)
            .to_string();
        let home = if dir.trim().is_empty() {
            home.to_path_buf()
        } else {
            PathBuf::from(dir)
        };
        return Some((display_name, home));
    }
    None
}

fn local_avatar_path(home: &Path, username: &str) -> Option<PathBuf> {
    [
        home.join(".face"),
        home.join(".config/delima/avatar.png"),
        PathBuf::from("/var/lib/AccountsService/icons").join(username),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

fn watch_profile_files(card: &ProfileCard) -> Vec<gtk::gio::FileMonitor> {
    let mut monitors = Vec::new();
    let home = gtk::glib::home_dir();
    for (dir, wanted) in [
        (home.clone(), ".face"),
        (home.join(".config/delima"), "avatar.png"),
    ] {
        if !dir.is_dir() {
            continue;
        }
        let Ok(monitor) = gtk::gio::File::for_path(&dir)
            .monitor_directory(gtk::gio::FileMonitorFlags::NONE, gtk::gio::Cancellable::NONE)
        else {
            continue;
        };
        let card = card.clone();
        monitor.connect_changed(move |_, file, _, _| {
            if file
                .basename()
                .is_some_and(|name| name == Path::new(wanted))
            {
                card.refresh();
            }
        });
        monitors.push(monitor);
    }
    monitors
}

fn initials_for(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-')
        .filter(|part| !part.is_empty())
        .collect();
    match words.len() {
        0 => "?".to_string(),
        1 => words[0]
            .chars()
            .take(2)
            .flat_map(char::to_uppercase)
            .collect(),
        _ => {
            let first = words[0].chars().next();
            let last = words[words.len() - 1].chars().next();
            [first, last]
                .into_iter()
                .flatten()
                .flat_map(char::to_uppercase)
                .collect()
        }
    }
}

fn avatar_widget(path: Option<&Path>, initials: &str, size: i32) -> gtk::Widget {
    if let Some(path) = path
        && let Ok(pixbuf) = Pixbuf::from_file(path)
    {
        return squircle_avatar(&pixbuf, size);
    }
    let badge = Label::new(Some(initials));
    badge.add_css_class("tupai-profile-avatar-initials");
    badge.set_size_request(size, size);
    badge.set_halign(Align::Center);
    badge.set_valign(Align::Center);
    badge.set_xalign(0.5);
    badge.set_yalign(0.5);
    badge.upcast()
}

fn squircle_avatar(pixbuf: &Pixbuf, size: i32) -> gtk::Widget {
    let side = pixbuf.width().min(pixbuf.height()).max(1);
    let x = (pixbuf.width() - side) / 2;
    let y = (pixbuf.height() - side) / 2;
    let square = pixbuf.new_subpixbuf(x, y, side, side);
    let scaled = square
        .scale_simple(size * 2, size * 2, InterpType::Bilinear)
        .unwrap_or(square);

    let frame = GtkBox::new(Orientation::Vertical, 0);
    frame.add_css_class("tupai-profile-avatar");
    frame.set_size_request(size, size);
    frame.set_halign(Align::Center);
    frame.set_valign(Align::Center);
    frame.set_overflow(gtk::Overflow::Hidden);

    let area = DrawingArea::new();
    area.set_content_width((size - 2).max(8));
    area.set_content_height((size - 2).max(8));
    area.set_hexpand(true);
    area.set_vexpand(true);
    area.set_draw_func(move |_, cr, width, height| {
        let w = f64::from(width);
        let h = f64::from(height);
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let radius = (w.min(h) * 0.30).clamp(6.0, 8.0);
        rounded_rect_path(cr, 0.0, 0.0, w, h, radius);
        let _ = cr.clip();
        let pw = f64::from(scaled.width());
        let ph = f64::from(scaled.height());
        if pw > 0.0 && ph > 0.0 {
            let _ = cr.save();
            cr.scale(w / pw, h / ph);
            cr.set_source_pixbuf(&scaled, 0.0, 0.0);
            let _ = cr.paint();
            let _ = cr.restore();
        }
    });
    frame.append(&area);
    frame.upcast()
}

fn rounded_rect_path(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, FRAC_PI_2, std::f64::consts::PI);
    cr.arc(x + r, y + r, r, std::f64::consts::PI, 3.0 * FRAC_PI_2);
    cr.close_path();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_passwd_entry_and_initials_are_compact() {
        let passwd = "\
root:x:0:0:root:/root:/bin/bash
alice:x:1000:1000:Alice Example,Room 42,,:/home/alice:/bin/zsh
bob:x:1001:1001::/home/bob:/bin/bash
";
        let (name, home) = profile_from_passwd(passwd, "alice", Path::new("/fallback"))
            .expect("alice passwd entry");
        assert_eq!(name, "Alice Example");
        assert_eq!(home, PathBuf::from("/home/alice"));

        let (name, home) =
            profile_from_passwd(passwd, "bob", Path::new("/fallback")).expect("bob entry");
        assert_eq!(name, "bob");
        assert_eq!(home, PathBuf::from("/home/bob"));

        assert!(profile_from_passwd(passwd, "missing", Path::new("/fallback")).is_none());
        assert_eq!(initials_for("Alice Example"), "AE");
        assert_eq!(initials_for("bob"), "BO");
    }

    #[test]
    fn launcher_scale_stays_inside_every_work_area() {
        // Logical work areas: 1080p at 1x, 1440p at 1.25x, 4K at 1.5x, and
        // 4K at 1x. The panel already sits outside this box.
        for (width, height) in [
            (1920, 1042),
            (2048, 1114),
            (2560, 1402),
            (3840, 2112),
        ] {
            for scale in [80, 100, 125, 150] {
                let (sheet_w, sheet_h) = compact_sheet_size(width, height, scale);
                assert!(
                    sheet_w <= (width - 32).max(320),
                    "sheet {sheet_w} exceeds {width} at {scale}%"
                );
                assert!(
                    sheet_h <= (height - 80).max(260),
                    "sheet {sheet_h} exceeds {height} at {scale}%"
                );
                // The grid keeps a usable viewport; taller content scrolls.
                assert!((sheet_w - 28).max(120) > 0);
                assert!((sheet_h - 138).max(180) > 0);
            }
        }

        // The sheet grows with the scale on a display with room to spare.
        assert_eq!(compact_sheet_size(3840, 2112, 100), (560, 460));
        assert_eq!(compact_sheet_size(3840, 2112, 125), (700, 575));
        assert_eq!(compact_sheet_size(3840, 2112, 150), (840, 690));
    }

    #[gtk::test]
    fn overview_click_target_distinguishes_empty_space_from_interactive_controls() {
        let _gtk = crate::gtk_test_lock::lock();
        let dir = std::env::temp_dir().join(format!("delima-drawer-click-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        let apps = vec![DesktopApp {
            name: "Terminal".to_string(),
            icon: "utilities-terminal-symbolic".to_string(),
            exec: "delima-terminal".to_string(),
            id: "delima-terminal".to_string(),
            wm_class: None,
        }];
        let store = LauncherStore::load(dir.join("launcher.conf"), &apps);
        let closed = Rc::new(std::cell::Cell::new(false));
        let drawer = Drawer::new(apps, store, PinState::new(Vec::new()), || {}, |_| {}, {
            let closed = closed.clone();
            move || closed.set(true)
        });
        drawer.set_overview_size(1280, 800);

        let window = gtk::Window::new();
        window.set_default_size(1280, 800);
        window.set_child(Some(drawer.widget()));
        window.present();
        let context = gtk::glib::MainContext::default();
        for _ in 0..8 {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let mut interactive_roots: Vec<gtk::Widget> = vec![drawer.session_box.clone().upcast()];
        if let Some(edit_page) = drawer.launcher.edit_page_widget() {
            interactive_roots.push(edit_page);
        }

        let root_widget: gtk::Widget = drawer.widget().clone().upcast();
        // Outer scrim area outside the compact Start Sheet is empty.
        let picked_margin = root_widget.pick(4.0, 4.0, gtk::PickFlags::DEFAULT);
        assert!(
            !is_interactive_overview_target(
                &root_widget,
                picked_margin.as_ref(),
                &interactive_roots
            ),
            "outer margin must dismiss Start Sheet"
        );
        // Session footer inside the Start Sheet is interactive.
        if let Some(bounds) = drawer.session_box.compute_bounds(&root_widget) {
            let cx = f64::from(bounds.x() + bounds.width() / 2.0);
            let cy = f64::from(bounds.y() + bounds.height() / 2.0);
            let picked = root_widget.pick(cx, cy, gtk::PickFlags::DEFAULT);
            assert!(
                is_interactive_overview_target(&root_widget, picked.as_ref(), &interactive_roots),
                "session footer must not dismiss Start Sheet"
            );
        }
        // Launcher search bar & buttons are interactive.
        for (_, widget) in drawer.launcher.probe_widgets() {
            if !widget.is_mapped() {
                continue;
            }
            if let Some(bounds) = widget.compute_bounds(&root_widget)
                && bounds.width() > 2.0
                && bounds.height() > 2.0
            {
                let cx = f64::from(bounds.x() + bounds.width() / 2.0);
                let cy = f64::from(bounds.y() + bounds.height() / 2.0);
                let picked = root_widget.pick(cx, cy, gtk::PickFlags::DEFAULT);
                assert!(
                    is_interactive_overview_target(
                        &root_widget,
                        picked.as_ref(),
                        &interactive_roots
                    ),
                    "launcher control must not dismiss Start Sheet"
                );
            }
        }

        window.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
