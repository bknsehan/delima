//! Desktop contents belong to the background overlay. Only the separate
//! name/command editor needs a keyboard-capable surface.
use crate::shell_ui::{label, surface_popover};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};
use tupai::context_menu;

fn expand_dir(value: &str, home: &Path) -> Option<PathBuf> {
    let value = value.trim();
    let value = if let Some(quoted) = value.strip_prefix('"') {
        quoted.split_once('"')?.0
    } else {
        value
    };
    for prefix in ["$HOME/", "${HOME}/", "~/"] {
        if let Some(rest) = value.strip_prefix(prefix) {
            return Some(home.join(rest.trim_start_matches('/')));
        }
    }
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

fn user_dir(text: &str, home: &Path) -> Option<PathBuf> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        if key.trim() != "XDG_DESKTOP_DIR" {
            return None;
        }
        expand_dir(value, home)
    })
}

fn desktop_dir() -> PathBuf {
    let home = glib::home_dir();
    std::env::var("XDG_DESKTOP_DIR")
        .ok()
        .and_then(|s| expand_dir(&s, &home))
        .or_else(|| {
            user_dir(
                &fs::read_to_string(glib::user_config_dir().join("user-dirs.dirs")).ok()?,
                &home,
            )
        })
        .unwrap_or_else(|| home.join("Desktop"))
}

fn visible(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| !name.as_encoded_bytes().starts_with(b"."))
}

const GROUP: &str = "Desktop Entry";
fn shortcut(name: &str, target: &str) -> Result<String, String> {
    let key = glib::KeyFile::new();
    key.set_string(GROUP, "Name", name);
    if target.starts_with("https://") || target.starts_with("http://") {
        key.set_string(GROUP, "Type", "Link");
        key.set_string(GROUP, "URL", target);
        key.set_string(GROUP, "Icon", "web-browser");
    } else {
        glib::shell_parse_argv(target).map_err(|e| e.to_string())?;
        key.set_string(GROUP, "Type", "Application");
        key.set_string(GROUP, "Exec", target);
        key.set_string(GROUP, "Icon", "application-x-executable-symbolic");
    }
    Ok(key.to_data().to_string())
}

fn entry(path: &Path) -> Option<glib::KeyFile> {
    if path.extension()? != "desktop" || !path.is_file() {
        return None;
    }
    let key = glib::KeyFile::new();
    key.load_from_file(path, glib::KeyFileFlags::NONE).ok()?;
    Some(key)
}

fn open(path: &Path) -> Result<(), String> {
    if path.is_dir() {
        let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::NONE);
        crate::layer_preload::sanitize_gio_launcher(&launcher);
        return launcher
            .spawn(&[std::ffi::OsStr::new("delima-files"), path.as_os_str()])
            .map(drop)
            .map_err(|e| e.to_string());
    }
    let context = gio::AppLaunchContext::new();
    match crate::layer_preload::child_preload() {
        Some(value) => context.setenv("LD_PRELOAD", value),
        None => context.unsetenv("LD_PRELOAD"),
    }
    let mut uri = gio::File::for_path(path).uri();
    if let Some(key) = entry(path) {
        let get = |field| key.string(GROUP, field).map_err(|e| e.to_string());
        match get("Type")?.as_str() {
            "Link" => uri = get("URL")?,
            "Application" => {
                if fs::metadata(path)
                    .map_err(|e| e.to_string())?
                    .permissions()
                    .mode()
                    & 0o111
                    == 0
                {
                    return Err("Mark this launcher executable before opening it.".into());
                }
                let flags = if key.boolean(GROUP, "Terminal").unwrap_or(false) {
                    gio::AppInfoCreateFlags::NEEDS_TERMINAL
                } else {
                    gio::AppInfoCreateFlags::NONE
                };
                let app = gio::AppInfo::create_from_commandline(
                    get("Exec")?.as_str(),
                    Some(&get("Name")?),
                    flags,
                )
                .map_err(|e| e.to_string())?;
                return app.launch(&[], Some(&context)).map_err(|e| e.to_string());
            }
            _ => return Err("Unsupported desktop entry".into()),
        }
    }
    gio::AppInfo::launch_default_for_uri(&uri, Some(&context)).map_err(|e| e.to_string())
}

fn tile(path: &Path) -> gtk::FlowBoxChild {
    let file = gio::File::for_path(path);
    let info = file
        .query_info(
            "standard::icon,standard::symbolic-icon",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok();
    let image = gtk::Image::new();
    if let Some(icon) = entry(path).and_then(|key| key.string(GROUP, "Icon").ok()) {
        if Path::new(icon.as_str()).is_absolute() {
            image.set_from_file(Some(icon.as_str()));
        } else {
            image.set_icon_name(Some(&icon));
        }
    } else if let Some(icon) = info.and_then(|info| info.symbolic_icon().or_else(|| info.icon())) {
        image.set_from_gicon(&icon);
    } else {
        image.set_icon_name(Some("text-x-generic-symbolic"));
    }
    image.set_pixel_size(44);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let caption = gtk::Label::new(Some(name.strip_suffix(".desktop").unwrap_or(&name)));
    caption.set_ellipsize(gtk::pango::EllipsizeMode::End);
    caption.set_wrap(true);
    caption.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    caption.set_lines(2);
    caption.set_justify(gtk::Justification::Center);
    // Let the square determine the wrap width, even for unbroken filenames.
    caption.set_max_width_chars(1);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
    content.set_valign(gtk::Align::Center);
    content.append(&image);
    content.append(&caption);

    let tile = gtk::FlowBoxChild::new();
    tile.set_child(Some(&content));
    tile.set_tooltip_text(Some(&name));
    tile.set_size_request(96, 96);
    tile.set_halign(gtk::Align::Center);
    tile.set_valign(gtk::Align::Center);
    tile
}

pub struct DesktopIcons {
    dir: PathBuf,
    grid: gtk::FlowBox,
    scroll: gtk::ScrolledWindow,
    marquee: gtk::DrawingArea,
    marquee_rect: Rc<RefCell<Option<(f64, f64, f64, f64)>>>,
    marquee_start: Cell<Option<(f64, f64)>>,
    paths: RefCell<Vec<PathBuf>>,
    monitor: RefCell<Option<gio::FileMonitor>>,
    pending: Cell<Option<glib::SourceId>>,
    active: Cell<bool>,
    enabled: Cell<bool>,
    menu: gtk::Popover,
    menu_body: gtk::Box,
}

impl DesktopIcons {
    pub fn new() -> Rc<Self> {
        Self::for_dir(desktop_dir())
    }

    fn for_dir(dir: PathBuf) -> Rc<Self> {
        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::Multiple)
            .activate_on_single_click(false)
            .valign(gtk::Align::Start)
            .min_children_per_line(1)
            .max_children_per_line(100)
            .homogeneous(true)
            .column_spacing(8)
            .row_spacing(8)
            .build();
        grid.add_css_class("desktop-icons");
        let scroll = gtk::ScrolledWindow::builder()
            .child(&grid)
            .margin_top(32)
            .margin_start(20)
            .margin_end(20)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .kinetic_scrolling(false)
            .overlay_scrolling(false)
            .visible(false)
            .build();
        let marquee_rect: Rc<RefCell<Option<(f64, f64, f64, f64)>>> = Rc::new(RefCell::new(None));
        let marquee = gtk::DrawingArea::new();
        marquee.add_css_class("desktop-marquee");
        marquee.set_can_target(false);
        marquee.set_hexpand(true);
        marquee.set_vexpand(true);
        marquee.set_visible(false);
        {
            let rect_ref = Rc::clone(&marquee_rect);
            marquee.set_draw_func(move |area, cr, _, _| {
                let Some((x0, y0, x1, y1)) = *rect_ref.borrow() else {
                    return;
                };
                let x = x0.min(x1);
                let y = y0.min(y1);
                let w = (x1 - x0).abs();
                let h = (y1 - y0).abs();
                if w < 2.0 || h < 2.0 {
                    return;
                }
                let color = area.color();
                let (r, g, b) = (
                    f64::from(color.red()),
                    f64::from(color.green()),
                    f64::from(color.blue()),
                );
                cr.set_source_rgba(r, g, b, 0.20);
                cr.rectangle(x, y, w, h);
                let _ = cr.fill_preserve();
                cr.set_source_rgba(r, g, b, 0.78);
                cr.set_line_width(1.25);
                let _ = cr.stroke();
            });
        }
        let menu = surface_popover(context_menu::MENU_CLASS);
        let menu_body = context_menu::body();
        menu.set_child(Some(&menu_body));
        context_menu::install(&menu, &menu_body);
        let this = Rc::new(Self {
            dir,
            grid,
            scroll,
            marquee,
            marquee_rect,
            marquee_start: Cell::new(None),
            paths: RefCell::default(),
            monitor: RefCell::default(),
            pending: Cell::default(),
            active: Cell::new(false),
            enabled: Cell::new(false),
            menu,
            menu_body,
        });
        let weak = Rc::downgrade(&this);
        this.grid.connect_child_activated(move |_, child| {
            if let Some(this) = weak.upgrade()
                && let Some(path) = this.paths.borrow().get(child.index() as usize)
            {
                this.report(open(path));
            }
        });
        this
    }

    pub fn mount(self: &Rc<Self>, background: &gtk::Overlay) {
        background.add_overlay(&self.scroll);
        background.add_overlay(&self.marquee);
        self.menu.set_parent(background);
        let click = gtk::GestureClick::new();
        click.set_button(0);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |gesture, _, x, y| {
            let Some(this) = weak.upgrade() else { return };
            if this.menu.is_visible() {
                return;
            }
            let Some(widget) = gesture.widget() else {
                return;
            };
            let child = widget
                .compute_point(&this.grid, &gtk::graphene::Point::new(x as f32, y as f32))
                .and_then(|point| this.grid.child_at_pos(point.x() as i32, point.y() as i32));
            if child.is_none() {
                this.grid.unselect_all();
            }
            if gesture.current_button() == 3 {
                let path = child.and_then(|child| {
                    this.grid.select_child(&child);
                    this.paths.borrow().get(child.index() as usize).cloned()
                });
                this.popup(x as i32, y as i32, path);
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        });
        background.add_controller(click);

        // Hold left-click + drag on empty desktop space draws a rubber-band
        // selection box when desktop icons are enabled.
        let drag = gtk::GestureDrag::new();
        drag.set_button(gtk::gdk::BUTTON_PRIMARY);
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_begin(move |gesture, start_x, start_y| {
                let Some(this) = weak.upgrade() else { return };
                if !this.enabled.get() || !this.active.get() || this.menu.is_visible() {
                    this.marquee_start.set(None);
                    return;
                }
                let on_icon = gesture
                    .widget()
                    .and_then(|widget| {
                        widget.compute_point(
                            &this.grid,
                            &gtk::graphene::Point::new(start_x as f32, start_y as f32),
                        )
                    })
                    .and_then(|pt| this.grid.child_at_pos(pt.x() as i32, pt.y() as i32))
                    .is_some();
                if on_icon {
                    this.marquee_start.set(None);
                    return;
                }
                this.marquee_start.set(Some((start_x, start_y)));
            });
        }
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_update(move |gesture, offset_x, offset_y| {
                let Some(this) = weak.upgrade() else { return };
                if !this.enabled.get() || !this.active.get() {
                    this.clear_marquee();
                    return;
                }
                let Some((sx, sy)) = this.marquee_start.get() else {
                    return;
                };
                if offset_x.hypot(offset_y) < 6.0 {
                    return;
                }
                let ex = sx + offset_x;
                let ey = sy + offset_y;
                *this.marquee_rect.borrow_mut() = Some((sx, sy, ex, ey));
                this.marquee.set_visible(true);
                this.marquee.queue_draw();
                if let Some(widget) = gesture.widget() {
                    this.select_in_marquee(&widget, sx, sy, ex, ey);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_end(move |_, _, _| {
                if let Some(this) = weak.upgrade() {
                    this.clear_marquee();
                }
            });
        }
        background.add_controller(drag);
    }

    fn clear_marquee(&self) {
        self.marquee_start.set(None);
        if self.marquee_rect.borrow_mut().take().is_some() {
            self.marquee.queue_draw();
        }
        self.marquee.set_visible(false);
    }

    fn select_in_marquee(&self, root: &gtk::Widget, x0: f64, y0: f64, x1: f64, y1: f64) {
        let min_x = x0.min(x1);
        let max_x = x0.max(x1);
        let min_y = y0.min(y1);
        let max_y = y0.max(y1);
        let mut child = self.grid.first_child();
        while let Some(widget) = child {
            if let Ok(item) = widget.clone().downcast::<gtk::FlowBoxChild>()
                && let Some(bounds) = item.compute_bounds(root)
            {
                let bx0 = f64::from(bounds.x());
                let by0 = f64::from(bounds.y());
                let bx1 = bx0 + f64::from(bounds.width());
                let by1 = by0 + f64::from(bounds.height());
                let intersects = bx1 >= min_x && bx0 <= max_x && by1 >= min_y && by0 <= max_y;
                if intersects {
                    self.grid.select_child(&item);
                } else {
                    self.grid.unselect_child(&item);
                }
            }
            child = widget.next_sibling();
        }
    }

    fn stop(&self) {
        if let Some(monitor) = self.monitor.borrow_mut().take() {
            monitor.cancel();
        }
        if let Some(id) = self.pending.take() {
            id.remove();
        }
    }

    pub fn configure(self: &Rc<Self>, enabled: bool, paused: bool, panel: i32) {
        self.enabled.set(enabled);
        if !enabled || paused {
            self.clear_marquee();
        }
        if !paused {
            self.scroll.set_margin_bottom(panel + 24);
            self.scroll.set_visible(enabled);
        } else {
            self.menu.popdown();
        }
        let active = enabled && !paused;
        if self.active.replace(active) == active {
            return;
        }
        self.stop();
        if active {
            self.watch();
        } else if !paused {
            self.grid.remove_all();
            self.paths.borrow_mut().clear();
        }
    }

    fn watch(self: &Rc<Self>) {
        self.stop();
        let _ = fs::create_dir_all(&self.dir);
        if let Ok(monitor) = gio::File::for_path(&self.dir)
            .monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        {
            let weak = Rc::downgrade(self);
            monitor.connect_changed(move |_, _, _, _| {
                let Some(this) = weak.upgrade() else { return };
                if !this.active.get() {
                    return;
                }
                if let Some(id) = this.pending.take() {
                    id.remove();
                }
                let weak = weak.clone();
                this.pending.set(Some(glib::timeout_add_local_once(
                    Duration::from_millis(140),
                    move || {
                        if let Some(this) = weak.upgrade() {
                            this.pending.take();
                            this.refresh();
                        }
                    },
                )));
            });
            self.monitor.replace(Some(monitor));
        }
        self.refresh();
    }

    fn refresh(&self) {
        let mut paths: Vec<_> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| visible(p))
            .collect();
        paths.sort();
        self.grid.remove_all();
        for path in &paths {
            self.grid.append(&tile(path));
        }
        self.paths.replace(paths);
    }

    fn parent(&self) -> Option<gtk::Window> {
        self.scroll.root()?.downcast().ok()
    }

    fn report(&self, result: Result<(), String>) {
        if let Err(error) = result {
            gtk::AlertDialog::builder()
                .message("Desktop action failed")
                .detail(error)
                .build()
                .show(self.parent().as_ref());
        }
    }

    fn popup(self: &Rc<Self>, x: i32, y: i32, path: Option<PathBuf>) {
        let list = &self.menu_body;
        while let Some(row) = list.first_child() {
            list.remove(&row);
        }
        let add = |title: &str, action: Box<dyn Fn(&Rc<Self>) -> Result<(), String>>| {
            let button = context_menu::item(&label(title, None));
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.menu.popdown();
                    this.report(action(&this));
                }
            });
            list.append(&button);
            button
        };
        if let Some(path) = path {
            let item = path.clone();
            add("Open", Box::new(move |_| open(&item)));
            let item = path.clone();
            add(
                "Rename…",
                Box::new(move |this| {
                    this.edit(Edit::Rename(item.clone()));
                    Ok(())
                }),
            );
            add(
                "Move to Trash",
                Box::new(move |_| {
                    gio::File::for_path(&path)
                        .trash(gio::Cancellable::NONE)
                        .map_err(|e| e.to_string())
                }),
            )
            .add_css_class("tupai-context-destructive");
            list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        if self.enabled.get() {
            add(
                "New Folder…",
                Box::new(|this| {
                    this.edit(Edit::Folder);
                    Ok(())
                }),
            );
            add(
                "Create Desktop Shortcut…",
                Box::new(|this| {
                    this.edit(Edit::Shortcut);
                    Ok(())
                }),
            );
        }
        add("Open Desktop in Files", Box::new(|this| open(&this.dir)));
        add(
            "Change Wallpaper…",
            Box::new(|_| crate::settings_launch::launch_settings(Some("appearance"))),
        );
        add(
            "Refresh",
            Box::new(|this| {
                if this.active.get() {
                    this.watch();
                }
                Ok(())
            }),
        );
        self.menu
            .set_pointing_to(Some(&gtk::gdk::Rectangle::new(x, y, 1, 1)));
        context_menu::present(&self.menu, list);
    }

    fn edit(&self, action: Edit) {
        let Some(parent) = self.parent() else { return };
        let title = match action {
            Edit::Folder => "New Folder",
            Edit::Shortcut => "Create Desktop Shortcut",
            Edit::Rename(_) => "Rename",
        };
        let dialog = gtk::Window::builder()
            .transient_for(&parent)
            .destroy_with_parent(true)
            .modal(true)
            .title(title)
            .default_width(380)
            .build();
        if let Some(app) = parent.application() {
            dialog.set_application(Some(&app));
        }
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(10)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(18)
            .margin_end(18)
            .build();
        let name = gtk::Entry::builder()
            .placeholder_text("Name")
            .activates_default(true)
            .build();
        if let Edit::Rename(path) = &action {
            name.set_text(&path.file_name().unwrap_or_default().to_string_lossy());
        }
        content.append(&name);
        let command = gtk::Entry::builder()
            .placeholder_text("Command or https:// URL")
            .activates_default(true)
            .build();
        if matches!(action, Edit::Shortcut) {
            content.append(&command);
        }
        let error = gtk::Label::new(None);
        error.set_wrap(true);
        content.append(&error);
        let save = gtk::Button::with_label(title);
        save.add_css_class("suggested-action");
        content.append(&save);
        dialog.set_child(Some(&content));
        dialog.set_default_widget(Some(&save));
        let dir = self.dir.clone();
        let weak = dialog.downgrade();
        name.grab_focus();
        save.connect_clicked(move |_| {
            match action.save(&dir, name.text().trim(), command.text().trim()) {
                Ok(()) => {
                    if let Some(dialog) = weak.upgrade() {
                        dialog.close();
                    }
                }
                Err(message) => error.set_text(&message),
            }
        });
        dialog.present();
    }
}

impl Drop for DesktopIcons {
    fn drop(&mut self) {
        self.stop();
        if self.menu.parent().is_some() {
            self.menu.unparent();
        }
    }
}

enum Edit {
    Folder,
    Shortcut,
    Rename(PathBuf),
}
impl Edit {
    fn save(&self, dir: &Path, name: &str, target: &str) -> Result<(), String> {
        if name.is_empty() || name.starts_with('.') || name.contains(['/', '\n', '\r']) {
            return Err("Enter a visible filename without slashes.".into());
        }
        match self {
            Self::Folder => fs::create_dir(dir.join(name)).map_err(|e| e.to_string()),
            Self::Rename(old) => gio::File::for_path(old)
                .move_(
                    &gio::File::for_path(dir.join(name)),
                    gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
                    gio::Cancellable::NONE,
                    None,
                )
                .map_err(|e| e.to_string()),
            Self::Shortcut => {
                let data = shortcut(name, target)?;
                let path = dir.join(format!(
                    "{}.desktop",
                    name.strip_suffix(".desktop").unwrap_or(name)
                ));
                let mut file = fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o700)
                    .open(path)
                    .map_err(|e| e.to_string())?;
                file.write_all(data.as_bytes()).map_err(|e| e.to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[gtk::test]
    fn desktop_selection_stays_square_for_short_and_long_names() {
        let _gtk = crate::gtk_test_lock::lock();
        let icons = DesktopIcons::for_dir(std::env::temp_dir());
        assert!(icons.menu.has_css_class(context_menu::MENU_CLASS));
        assert!(icons.menu_body.has_css_class(context_menu::BODY_CLASS));
        assert!(!icons.menu.has_arrow());

        let short = tile(Path::new("a"));
        let long = tile(Path::new(&"x".repeat(200)));
        icons.grid.append(&short);
        icons.grid.append(&long);
        icons.grid.allocate(357, 160, -1, None);
        for child in [short, long] {
            assert!(child.width() > 0);
            assert_eq!(child.width(), child.height());
        }
    }

    #[gtk::test]
    fn live_grid_suspends_and_catches_up_on_resume() {
        let _gtk = crate::gtk_test_lock::lock();
        let dir = std::env::temp_dir().join(format!("delima-grid-{}", std::process::id()));
        let icons = DesktopIcons::for_dir(dir.clone());
        let background = gtk::Overlay::new();
        icons.mount(&background);
        icons.configure(false, false, 48);
        assert!(!dir.exists());
        icons.configure(true, false, 48);
        assert!(icons.monitor.borrow().is_some());
        let folder = dir.join("New folder");
        fs::create_dir(&folder).unwrap();
        fs::write(dir.join(".hidden"), []).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while icons.paths.borrow().is_empty() && std::time::Instant::now() < deadline {
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*icons.paths.borrow(), vec![folder.clone()]);
        icons.configure(true, true, 48);
        assert!(icons.monitor.borrow().is_none());
        assert!(icons.pending.take().is_none());
        fs::remove_dir(folder).unwrap();
        icons.configure(true, false, 48);
        assert!(icons.paths.borrow().is_empty());
        icons.configure(false, false, 48);
        fs::remove_file(dir.join(".hidden")).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn localized_user_directory() {
        let home = Path::new("/home/me");
        assert_eq!(
            user_dir(
                "# XDG_DESKTOP_DIR=/ignore\nXDG_DESKTOP_DIR=\"$HOME/My Desktop\" # local",
                home
            ),
            Some(home.join("My Desktop"))
        );
        assert_eq!(
            user_dir("XDG_DESKTOP_DIR=\"/data/Desk\"", home),
            Some("/data/Desk".into())
        );
        assert_eq!(user_dir("XDG_DESKTOP_DIR=relative", home), None);
    }
    #[test]
    fn hidden_names() {
        assert!(!visible(Path::new("/tmp/.cache")));
        assert!(visible(Path::new("/tmp/.private/show.desktop")));
    }
    #[test]
    fn shortcut_is_executable_and_cannot_overwrite_or_escape() {
        let dir = std::env::temp_dir().join(format!("delima-shortcut-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Edit::Shortcut
            .save(&dir, "Example", "example --run")
            .unwrap();
        let path = dir.join("Example.desktop");
        assert_ne!(fs::metadata(&path).unwrap().permissions().mode() & 0o100, 0);
        assert!(Edit::Shortcut.save(&dir, "Example", "other").is_err());
        assert!(Edit::Folder.save(&dir, "../outside", "").is_err());
        assert_eq!(
            entry(&path).unwrap().string(GROUP, "Exec").unwrap(),
            "example --run"
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn shortcut_round_trip() {
        for (target, field) in [
            ("example \"two words\"", "Exec"),
            ("https://example.org/a?x=1", "URL"),
        ] {
            let data = shortcut("Name\nIcon=other", target).unwrap();
            let key = glib::KeyFile::new();
            key.load_from_data(&data, glib::KeyFileFlags::NONE).unwrap();
            assert_eq!(key.string(GROUP, field).unwrap(), target);
            assert_eq!(key.string(GROUP, "Name").unwrap(), "Name\nIcon=other");
        }
        assert!(shortcut("Blank", "").is_err());
    }
}
