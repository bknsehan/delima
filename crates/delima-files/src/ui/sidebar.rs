//! The places and devices sidebar, and the Dolphin-style status bar.
//!
//! The sidebar lists user places above mounted filesystems; each device row
//! carries a usage bar. Rows are plain buttons so selection is the same
//! `tupai-selected` treatment the rest of the desktop uses.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::entry::{Entry, format_size};
use crate::mounts::{Device, DeviceAliases, DeviceKind, Mount, Usage};
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, Popover, ProgressBar, ScrolledWindow,
    Separator,
};

/// A user place offered in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub label: String,
    pub icon: String,
    pub path: PathBuf,
    /// Whether this row is a user-pinned bookmark (offers Remove Bookmark).
    pub bookmarked: bool,
    /// Whether this row is the standard Trash place (offers Empty Trash…).
    pub is_trash: bool,
}

/// Builds the standard places for `home` and the XDG data directory.
pub fn standard_places(home: &Path, data_home: &Path) -> Vec<Place> {
    let mut places = vec![
        Place {
            label: "Home".to_string(),
            icon: "user-home-symbolic".to_string(),
            path: home.to_path_buf(),
            bookmarked: false,
            is_trash: false,
        },
        Place {
            label: "Desktop".to_string(),
            icon: "user-desktop-symbolic".to_string(),
            path: home.join("Desktop"),
            bookmarked: false,
            is_trash: false,
        },
        Place {
            label: "Documents".to_string(),
            icon: "folder-documents-symbolic".to_string(),
            path: home.join("Documents"),
            bookmarked: false,
            is_trash: false,
        },
        Place {
            label: "Downloads".to_string(),
            icon: "folder-download-symbolic".to_string(),
            path: home.join("Downloads"),
            bookmarked: false,
            is_trash: false,
        },
        Place {
            label: "Projects".to_string(),
            icon: "folder-code-symbolic".to_string(),
            path: home.join("Projects"),
            bookmarked: false,
            is_trash: false,
        },
        Place {
            label: "Pictures".to_string(),
            icon: "folder-pictures-symbolic".to_string(),
            path: home.join("Pictures"),
            bookmarked: false,
            is_trash: false,
        },
        Place {
            label: "Music".to_string(),
            icon: "folder-music-symbolic".to_string(),
            path: home.join("Music"),
            bookmarked: false,
            is_trash: false,
        },
        Place {
            label: "Videos".to_string(),
            icon: "folder-videos-symbolic".to_string(),
            path: home.join("Videos"),
            bookmarked: false,
            is_trash: false,
        },
    ];
    let trash = crate::path::trash_dir(data_home);
    if trash.exists() {
        places.push(Place {
            label: "Trash".to_string(),
            icon: "user-trash-symbolic".to_string(),
            path: trash,
            bookmarked: false,
            is_trash: true,
        });
    }
    places
}

/// A sidebar row callback.
type RowHandler = Box<dyn Fn(&Path)>;

/// The sidebar widget.
#[derive(Clone)]
pub struct PlacesSidebar {
    root: GtkBox,
    /// Kept so a render can pin the viewport to the top: GTK may otherwise
    /// leave the previous scroll offset, cutting "Home" in half.
    scroller: ScrolledWindow,
    places_box: GtkBox,
    devices_box: GtkBox,
    rows: Rc<RefCell<Vec<(PathBuf, Button)>>>,
    handler: Rc<RefCell<Option<RowHandler>>>,
    aliases: Rc<RefCell<DeviceAliases>>,
    place_actions: PlaceHandler,
    device_actions: DeviceHandler,
    active_menu: PopoverSlot,
}

/// The device context-menu callback.
type DeviceHandler = Rc<RefCell<Option<Rc<dyn Fn(DeviceAction, Mount)>>>>;

/// The place context-menu callback.
type PlaceHandler = Rc<RefCell<Option<Rc<dyn Fn(PlaceAction, PathBuf)>>>>;

/// A place row's context-menu action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceAction {
    /// Navigate to the place in the active tab.
    Open,
    /// Open the place in a new tab and focus it.
    OpenInNewTab,
    /// Open the place in a new tab without moving focus.
    OpenInBackgroundTab,
    /// Remove a user-pinned bookmark from the sidebar.
    RemoveBookmark,
    /// Permanently empty the Trash from the sidebar's Trash place.
    EmptyTrash,
}

/// A device row's context-menu action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceAction {
    /// Navigate to the mount point.
    Open,
    /// Open the mount point in a new tab and focus it.
    OpenInNewTab,
    /// Open the mount point in a new tab without moving focus.
    OpenInBackgroundTab,
    /// Mount an unmounted volume.
    Mount,
    /// Unmount a mounted filesystem.
    Unmount,
    /// Eject removable or optical media.
    Eject,
    /// Ask for a new display name.
    Rename,
    /// Drop the custom display name.
    ResetName,
    /// Open the Properties dialog for the mount point.
    Properties,
}

impl PlacesSidebar {
    /// Builds an empty sidebar; call [`PlacesSidebar::render`] to fill it.
    pub fn new() -> Self {
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.set_margin_top(0);

        let places_box = GtkBox::new(Orientation::Vertical, 1);
        let devices_box = GtkBox::new(Orientation::Vertical, 1);
        devices_box.set_margin_top(6);

        // The heading is pinned *above* the scroller rather than being its
        // first row. Scrolled away, a negative adjustment clipped "Places"
        // against the brand and scrolled "Home" half off the top.
        let places_heading = Label::new(Some("Places"));
        places_heading.add_css_class("tupai-sidebar-heading");
        // The first heading sits directly under the brand, so it uses compact
        // top padding instead of the 14px that separates later sections.
        places_heading.add_css_class("tupai-sidebar-heading-first");
        places_heading.set_halign(Align::Start);

        let scroller = ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .child(&places_box)
            .build();
        root.append(&places_heading);
        root.append(&scroller);
        root.append(&Separator::new(Orientation::Horizontal));
        root.append(&devices_box);

        Self {
            scroller: scroller.clone(),
            root,
            places_box,
            devices_box,
            rows: Rc::new(RefCell::new(Vec::new())),
            handler: Rc::new(RefCell::new(None)),
            aliases: Rc::new(RefCell::new(DeviceAliases::default())),
            place_actions: Rc::new(RefCell::new(None)),
            device_actions: Rc::new(RefCell::new(None)),
            active_menu: popover_slot(),
        }
    }

    /// Closes any open context menu attached to this sidebar.
    pub fn close_menu(&self) {
        close_context_menu(&self.active_menu);
    }

    /// The widget to hand to `TupaiWindow::set_sidebar`.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Registers the row activation callback.
    pub fn connect_activated(&self, handler: impl Fn(&Path) + 'static) {
        *self.handler.borrow_mut() = Some(Box::new(handler));
    }

    /// Replaces the sidebar contents.
    pub fn render(&self, places: &[Place], devices: &[Device]) {
        // The "Places" heading now lives in the sidebar root, so the scrolling
        // list holds rows only and can be cleared outright.
        clear(&self.places_box);
        clear(&self.devices_box);
        self.rows.borrow_mut().clear();

        for place in places {
            let row = self.place_row(place);
            self.places_box.append(&row);
        }

        if !devices.is_empty() {
            let heading = Label::new(Some("Devices"));
            heading.add_css_class("tupai-sidebar-heading");
            heading.set_halign(Align::Start);
            self.devices_box.append(&heading);
        }
        for device in devices {
            let row = self.device_row(device);
            self.devices_box.append(&row);
        }

        // A rebuild may reuse the previous scroll offset, which would start
        // the list part-way down and clip "Home". Reset once the new rows have
        // a layout to scroll.
        let adjustment = self.scroller.vadjustment();
        glib::idle_add_local_once(move || adjustment.set_value(0.0));
    }

    /// Installs the current display aliases; call before [`Self::render`].
    pub fn set_aliases(&self, aliases: DeviceAliases) {
        *self.aliases.borrow_mut() = aliases;
    }

    /// Registers the place context-menu handler.
    pub fn connect_place_action(&self, handler: impl Fn(PlaceAction, PathBuf) + 'static) {
        *self.place_actions.borrow_mut() = Some(Rc::new(handler));
    }

    /// Registers the device context-menu handler.
    pub fn connect_device_action(&self, handler: impl Fn(DeviceAction, Mount) + 'static) {
        *self.device_actions.borrow_mut() = Some(Rc::new(handler));
    }

    /// Builds one place row.
    fn place_row(&self, place: &Place) -> Button {
        let content = GtkBox::new(Orientation::Horizontal, 8);
        let icon_name = resolve_place_icon(&place.icon);
        content.append(&Image::from_icon_name(&icon_name));
        let text = Label::new(Some(&place.label));
        text.set_halign(Align::Start);
        content.append(&text);

        let button = Button::new();
        button.add_css_class("tupai-sidebar-item");
        button.add_css_class("tupai-places-row");
        button.set_child(Some(&content));
        button.set_hexpand(true);
        button.set_tooltip_text(Some(&place.path.display().to_string()));
        self.attach(&button, &place.path);
        self.attach_place_menu(&button, &place.path, place.bookmarked, place.is_trash);
        self.attach_middle_click(&button, &place.path);
        button
    }

    /// Middle-clicking a place opens it in a new tab, matching the context menu.
    fn attach_middle_click(&self, button: &Button, path: &Path) {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gtk::gdk::BUTTON_MIDDLE);
        let actions = Rc::clone(&self.place_actions);
        let target = path.to_path_buf();
        gesture.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(actions) = actions.borrow().clone() {
                actions(PlaceAction::OpenInNewTab, target.clone());
            }
        });
        button.add_controller(gesture);
    }

    /// Builds one device row with its usage bar or unmounted caption.
    fn device_row(&self, device: &Device) -> Button {
        let mount = &device.mount;
        let content = GtkBox::new(Orientation::Vertical, 2);
        content.set_margin_top(4);
        content.set_margin_bottom(4);

        let line = GtkBox::new(Orientation::Horizontal, 8);
        line.append(&Image::from_icon_name(device_icon_for(
            device.kind,
            &mount.filesystem,
        )));
        let label = self.aliases.borrow().display_label(mount).to_string();
        let text = Label::new(Some(&label));
        text.set_halign(Align::Start);
        text.set_hexpand(true);
        text.set_ellipsize(gtk::pango::EllipsizeMode::End);
        line.append(&text);
        if device.mounted {
            if let Some(usage) = device.usage {
                let free = Label::new(Some(&format!("{} free", format_size(usage.free))));
                free.add_css_class("tupai-caption");
                free.set_halign(Align::End);
                line.append(&free);
            }
        } else {
            let caption = Label::new(Some("Not mounted"));
            caption.add_css_class("tupai-caption");
            caption.set_halign(Align::End);
            line.append(&caption);
        }
        content.append(&line);

        if device.mounted
            && let Some(usage) = device.usage
        {
            let bar = ProgressBar::new();
            bar.add_css_class("tupai-usage");
            bar.set_fraction(usage.fraction());
            bar.set_tooltip_text(Some(&format!(
                "{} of {} used",
                format_size(usage.used()),
                format_size(usage.total)
            )));
            content.append(&bar);
        }

        let button = Button::new();
        button.add_css_class("tupai-sidebar-item");
        button.set_child(Some(&content));
        button.set_hexpand(true);
        let tooltip = if device.mounted {
            format!(
                "{} — {}",
                mount.mount_point.display(),
                device.kind.label()
            )
        } else {
            format!("{} — {} (not mounted)", label, device.kind.label())
        };
        button.set_tooltip_text(Some(&tooltip));
        if device.mounted {
            self.attach(&button, &mount.mount_point);
        } else {
            let actions = Rc::clone(&self.device_actions);
            let target = mount.clone();
            button.connect_clicked(move |_| {
                if let Some(actions) = actions.borrow().clone() {
                    actions(DeviceAction::Mount, target.clone());
                }
            });
        }
        self.attach_device_menu(&button, device);
        button
    }

    /// Attaches the right-click menu for a place row.
    fn attach_place_menu(&self, button: &Button, path: &Path, bookmarked: bool, is_trash: bool) {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
        let button_clone = button.clone();
        let anchor = self.root.clone();
        let menu_slot = Rc::clone(&self.active_menu);
        let actions = Rc::clone(&self.place_actions);
        let target = path.to_path_buf();
        gesture.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(actions) = actions.borrow().clone() else {
                return;
            };
            let (popover, body) =
                build_place_menu(&target, bookmarked, is_trash, &actions, &menu_slot);
            popover.set_parent(&anchor);
            let (px, py) = popover_coordinates(&button_clone, &anchor, x, y);
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(px, py, 1, 1)));
            present_context_menu(&popover, &body);
        });
        button.add_controller(gesture);
    }

    /// Attaches the right-click menu for a device row.
    fn attach_device_menu(&self, button: &Button, device: &Device) {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gtk::gdk::BUTTON_SECONDARY);
        let button_clone = button.clone();
        let anchor = self.root.clone();
        let menu_slot = Rc::clone(&self.active_menu);
        let actions = Rc::clone(&self.device_actions);
        let target = device.mount.clone();
        let mounted = device.mounted;
        let can_mount = device.can_mount;
        let can_unmount = device.can_unmount;
        let can_eject = device.can_eject;
        let has_path = !device.mount.mount_point.as_os_str().is_empty();
        let renamed = has_path
            && self
                .aliases
                .borrow()
                .get(&device.mount.mount_point)
                .is_some();
        gesture.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(actions) = actions.borrow().clone() else {
                return;
            };
            let popover = Popover::new();
            popover.set_has_arrow(false);
            let body = context_menu_body();
            let add = |label: &str, accel: Option<&str>, action: DeviceAction, sensitive: bool| {
                let row = context_item(label, accel);
                row.set_sensitive(sensitive);
                let popover_clone = popover.clone();
                let actions = Rc::clone(&actions);
                let target = target.clone();
                let menu_slot = Rc::clone(&menu_slot);
                row.connect_clicked(move |_| {
                    close_context_menu(&menu_slot);
                    popover_clone.popdown();
                    actions(action, target.clone());
                });
                body.append(&row);
            };
            add("Open", None, DeviceAction::Open, mounted && has_path);
            add(
                "Open in New Tab",
                None,
                DeviceAction::OpenInNewTab,
                mounted && has_path,
            );
            add(
                "Open in Background Tab",
                None,
                DeviceAction::OpenInBackgroundTab,
                mounted && has_path,
            );
            let device_actions = if !mounted && can_mount {
                Some(DeviceAction::Mount)
            } else {
                None
            };
            let has_unmount = mounted && can_unmount;
            let has_eject = can_eject;
            if device_actions.is_some() || has_unmount || has_eject {
                body.append(&Separator::new(Orientation::Horizontal));
            }
            if let Some(action) = device_actions {
                add("Mount", None, action, true);
            }
            if has_unmount {
                add("Unmount", None, DeviceAction::Unmount, true);
            }
            if has_eject {
                add("Eject", None, DeviceAction::Eject, true);
            }
            body.append(&Separator::new(Orientation::Horizontal));
            add("Rename…", None, DeviceAction::Rename, has_path);
            if renamed {
                add("Reset Name", None, DeviceAction::ResetName, true);
            }
            add("Properties…", None, DeviceAction::Properties, has_path);
            // Initial focus belongs to the container so a right-click leaves
            // every row unhighlighted until the pointer or an arrow key selects
            // one.
            finish_context_menu(&popover, &body, &menu_slot);
            popover.set_child(Some(&body));
            popover.set_parent(&anchor);
            let (px, py) = popover_coordinates(&button_clone, &anchor, x, y);
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(px, py, 1, 1)));
            present_context_menu(&popover, &body);
        });
        button.add_controller(gesture);
    }

    /// Wires a row's click and records it for selection updates.
    fn attach(&self, button: &Button, path: &Path) {
        {
            let handler = Rc::clone(&self.handler);
            let target = path.to_path_buf();
            button.connect_clicked(move |_| {
                if let Some(handler) = handler.borrow().as_ref() {
                    handler(&target);
                }
            });
        }
        self.rows
            .borrow_mut()
            .push((path.to_path_buf(), button.clone()));
    }

    /// Highlights the row matching `path`, clearing the rest.
    pub fn set_selected(&self, path: &Path) {
        for (row_path, button) in self.rows.borrow().iter() {
            if row_path == path {
                button.add_css_class("tupai-selected");
            } else {
                button.remove_css_class("tupai-selected");
            }
        }
    }
}

/// Builds the context menu for a place row.
///
/// `is_trash` must be true only for the standard Trash place; it appends the
/// destructive "Empty Trash…" action that no other place offers.
fn build_place_menu(
    target: &Path,
    bookmarked: bool,
    is_trash: bool,
    actions: &Rc<dyn Fn(PlaceAction, PathBuf)>,
    menu_slot: &PopoverSlot,
) -> (Popover, GtkBox) {
    let popover = Popover::new();
    popover.set_has_arrow(false);
    let body = context_menu_body();
    let items: [(&str, Option<&str>, PlaceAction); 3] = [
        ("Open", None, PlaceAction::Open),
        ("Open in New Tab", None, PlaceAction::OpenInNewTab),
        (
            "Open in Background Tab",
            None,
            PlaceAction::OpenInBackgroundTab,
        ),
    ];
    for (label, accel, action) in items {
        let row = context_item(label, accel);
        let popover_clone = popover.clone();
        let actions = Rc::clone(actions);
        let target = target.to_path_buf();
        let menu_slot = Rc::clone(menu_slot);
        row.connect_clicked(move |_| {
            close_context_menu(&menu_slot);
            popover_clone.popdown();
            actions(action, target.clone());
        });
        body.append(&row);
    }
    if bookmarked {
        body.append(&Separator::new(Orientation::Horizontal));
        let row = context_item("Remove Bookmark", None);
        let popover_clone = popover.clone();
        let actions = Rc::clone(actions);
        let target = target.to_path_buf();
        let menu_slot = Rc::clone(menu_slot);
        row.connect_clicked(move |_| {
            close_context_menu(&menu_slot);
            popover_clone.popdown();
            actions(PlaceAction::RemoveBookmark, target.clone());
        });
        body.append(&row);
    }
    if is_trash {
        body.append(&Separator::new(Orientation::Horizontal));
        let row = context_item("Empty Trash…", None);
        row.add_css_class("tupai-context-destructive");
        let has_entries = std::fs::read_dir(target)
            .ok()
            .and_then(|mut entries| entries.next())
            .is_some();
        if has_entries {
            let popover_clone = popover.clone();
            let actions = Rc::clone(actions);
            let target = target.to_path_buf();
            let menu_slot = Rc::clone(menu_slot);
            row.connect_clicked(move |_| {
                close_context_menu(&menu_slot);
                popover_clone.popdown();
                actions(PlaceAction::EmptyTrash, target.clone());
            });
        } else {
            row.set_sensitive(false);
        }
        body.append(&row);
    }
    finish_context_menu(&popover, &body, menu_slot);
    popover.set_child(Some(&body));
    (popover, body)
}

impl Default for PlacesSidebar {
    fn default() -> Self {
        Self::new()
    }
}

/// The symbolic icon for a filesystem type.
pub fn device_icon(filesystem: &str) -> &'static str {
    match filesystem {
        "vfat" | "exfat" | "ntfs" | "ntfs3" | "msdos" | "fuseblk" => {
            "drive-harddisk-usb-symbolic"
        }
        "iso9660" | "udf" => "media-optical-symbolic",
        "fuse.sshfs" | "fuse.smb" | "fuse.rclone" | "cifs" | "nfs" | "nfs4" => {
            "folder-remote-symbolic"
        }
        _ => "drive-harddisk-symbolic",
    }
}

/// The symbolic icon for a device, honouring its Removable/Internal/Optical/
/// Network classification.
pub fn device_icon_for(kind: DeviceKind, filesystem: &str) -> &'static str {
    match kind {
        DeviceKind::Internal => "drive-harddisk-symbolic",
        DeviceKind::Optical => "media-optical-symbolic",
        DeviceKind::Network => "folder-remote-symbolic",
        DeviceKind::Removable => match filesystem {
            "iso9660" | "udf" => "media-optical-symbolic",
            "vfat" | "exfat" | "ntfs" | "ntfs3" | "msdos" | "fuseblk" => {
                "drive-harddisk-usb-symbolic"
            }
            _ => "drive-removable-media-symbolic",
        },
    }
}

/// Builds one compact context-menu row with a right-aligned shortcut caption.
pub fn context_item(label: &str, accel: Option<&str>) -> Button {
    let row = GtkBox::new(Orientation::Horizontal, 0);
    row.set_can_target(false);
    let text = Label::new(Some(label));
    text.set_halign(Align::Start);
    text.set_hexpand(true);
    text.set_focusable(false);
    text.set_can_target(false);
    row.append(&text);
    if let Some(accel) = accel {
        let hint = Label::new(Some(accel));
        hint.add_css_class("tupai-menu-accel");
        hint.set_halign(Align::End);
        hint.set_focusable(false);
        hint.set_can_target(false);
        row.append(&hint);
    }
    tupai::context_menu::item(&row)
}

thread_local! {
    /// Whether the file manager's local CSS rules were added this session.
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// Local CSS for the file manager's drag-preview and list states.
const LOCAL_CSS: &str = r#"
.tupai-drag-preview {
  padding: 6px 10px;
  border-radius: 6px;
  background-color: @cr_surface;
  border: 1px solid @cr_border;
}
.tupai-drag-count {
  padding: 2px 8px;
  border-radius: 999px;
  background-color: @cr_accent;
  color: #ffffff;
  font-weight: 600;
}
.tupai-file-list,
.tupai-file-grid {
  background: transparent;
}
.tupai-file-row {
  border-radius: 6px;
  min-height: 28px;
  padding: 2px 4px;
}
.tupai-file-row:hover,
.tupai-file-cell:hover {
  background: alpha(@cr_text, 0.05);
}
.tupai-file-cell {
  border-radius: 8px;
  padding: 4px;
}
.tupai-file-thumb {
  border-radius: 4px;
}
.tupai-file-list row:selected,
.tupai-file-grid row:selected {
  background: alpha(@cr_accent, 0.18);
  color: @cr_text;
}
.tupai-file-list row:selected .tupai-file-name,
.tupai-file-grid row:selected .tupai-file-name,
.tupai-file-list row:selected .tupai-caption,
.tupai-file-grid row:selected .tupai-caption {
  color: @cr_text;
}
.tupai-file-list row:selected .tupai-type-badge {
  background: alpha(@cr_accent, 0.28);
  color: @cr_text;
}
.tupai-file-size,
.tupai-file-modified {
  color: @cr_text_muted;
}
.tupai-type-badge {
  padding: 1px 6px;
  border-radius: 4px;
  background: alpha(@cr_text, 0.07);
  color: @cr_text_muted;
  font-size: 0.85em;
}
.tupai-section-label {
  color: @cr_text_muted;
  font-size: 0.82em;
  font-weight: 600;
  padding: 4px 4px 2px 4px;
}
.tupai-sort-choice,
.tupai-sort-toggle {
  border-radius: 5px;
}
.tupai-sort-choice:hover,
.tupai-sort-toggle:hover {
  background: alpha(@cr_text, 0.08);
}
.tupai-sort-check {
  color: @cr_accent;
}
"#;

/// Installs the file manager's local CSS once on the default display.
pub fn install_style() {
    STYLE_INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let provider = gtk::CssProvider::new();
        provider.load_from_string(LOCAL_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        installed.set(true);
    });
}

/// Resolves a place's icon name, falling back to a plain folder when the
/// theme does not ship the code-folder variant.
fn resolve_place_icon(icon: &str) -> String {
    let code_available = if icon == "folder-code-symbolic" {
        gtk::gdk::Display::default()
            .map(|display| gtk::IconTheme::for_display(&display).has_icon("folder-code-symbolic"))
            .unwrap_or(false)
    } else {
        true
    };
    place_icon_name(icon, code_available).to_string()
}

/// Pure icon-name fallback rule used by [`resolve_place_icon`].
#[must_use]
pub fn place_icon_name<'a>(icon: &'a str, code_available: bool) -> &'a str {
    if icon == "folder-code-symbolic" && !code_available {
        "folder-symbolic"
    } else {
        icon
    }
}

/// Builds the focusable container for a compact context menu.
///
/// The container is the only focusable part of the popover; the rows inside
/// are non-focusable buttons, so opening the menu can never flash a highlight
/// on a row.
pub fn context_menu_body() -> GtkBox {
    tupai::context_menu::body()
}

/// Tracks the one context-menu popover currently open on a surface.
pub type PopoverSlot = Rc<RefCell<Option<Popover>>>;

/// Creates an empty active-popover slot.
#[must_use]
pub fn popover_slot() -> PopoverSlot {
    Rc::new(RefCell::new(None))
}

/// Closes and detaches the popover recorded in `slot`, if any.
///
/// The popover is detached once it is unmapped: either immediately when it was
/// not showing, or from its `closed` handler after `popdown()`.
pub fn close_context_menu(slot: &PopoverSlot) {
    let active = slot.borrow_mut().take();
    if let Some(popover) = active {
        popover.popdown();
        if popover.parent().is_some() && !popover.is_mapped() {
            popover.unparent();
        }
    }
}

/// Translates a pointer position in `anchor` into coordinates of `parent`.
///
/// Context popovers are parented to a stable container rather than a row or
/// sidebar button, so the pointing rectangle must be expressed in that
/// container's coordinate space.
#[must_use]
pub fn popover_coordinates(
    anchor: &impl IsA<gtk::Widget>,
    parent: &impl IsA<gtk::Widget>,
    x: f64,
    y: f64,
) -> (i32, i32) {
    let point = anchor
        .compute_point(parent, &gtk::graphene::Point::new(x as f32, y as f32))
        .map(|point| (point.x().round() as i32, point.y().round() as i32));
    point.unwrap_or_else(|| (x.round() as i32, y.round() as i32))
}

/// Wires keyboard navigation, focus management and popover lifetime.
///
/// Must be called after every row has been appended to `body`. The shared
/// Tupai handler owns keyboard focus, pointer-idle, and focus restoration;
/// the slot remembers the open popover and detaches it when it closes so
/// destroying its parent can never leave a realized popover behind.
pub fn finish_context_menu(popover: &Popover, body: &GtkBox, slot: &PopoverSlot) {
    tupai::context_menu::install(popover, body);
    close_context_menu(slot);
    *slot.borrow_mut() = Some(popover.clone());

    let slot_for_closed = Rc::clone(slot);
    popover.connect_closed(move |popover| {
        let ours = slot_for_closed
            .borrow()
            .as_ref()
            .is_some_and(|active| active == popover);
        if ours {
            slot_for_closed.borrow_mut().take();
        }
        if popover.parent().is_some() {
            popover.unparent();
        }
    });
}

/// Presents a context menu and pins initial focus on its body.
///
/// The shared Tupai handler starts the menu neutral, focuses the body, and
/// restores the previous focus owner when the menu closes.
pub fn present_context_menu(popover: &Popover, body: &GtkBox) {
    tupai::context_menu::present(popover, body);
}

/// Buttons inside a context-menu body, in display order.
#[cfg(test)]
fn menu_buttons(body: &GtkBox) -> Vec<Button> {
    let mut buttons = Vec::new();
    let mut child = body.first_child();
    while let Some(widget) = child {
        if let Ok(button) = widget.clone().downcast::<Button>() {
            buttons.push(button);
        }
        child = widget.next_sibling();
    }
    buttons
}

/// Removes every child of a box.
fn clear(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

/// The Dolphin-style status bar.
#[derive(Clone)]
pub struct StatusBar {
    root: GtkBox,
    summary: Label,
    free: Label,
    zoom: gtk::Scale,
}

impl StatusBar {
    /// Builds the bar with its zoom slider.
    pub fn new() -> Self {
        let root = GtkBox::new(Orientation::Horizontal, 10);
        root.add_css_class("tupai-statusbar");
        root.set_margin_start(10);
        root.set_margin_end(10);
        root.set_margin_top(2);
        root.set_margin_bottom(2);

        let summary = Label::new(None);
        summary.add_css_class("tupai-caption");
        summary.set_halign(Align::Start);
        summary.set_hexpand(true);
        summary.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let free = Label::new(None);
        free.add_css_class("tupai-caption");
        free.set_halign(Align::End);

        let zoom = gtk::Scale::with_range(Orientation::Horizontal, 0.0, 4.0, 1.0);
        zoom.add_css_class("tupai-zoom");
        zoom.set_draw_value(false);
        zoom.set_value(2.0);
        zoom.set_size_request(90, -1);
        zoom.set_tooltip_text(Some("Icon size"));

        root.append(&summary);
        root.append(&free);
        root.append(&zoom);
        Self {
            root,
            summary,
            free,
            zoom,
        }
    }

    /// The widget to place at the bottom of the window.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// The zoom slider, so the window can react to it.
    pub fn zoom(&self) -> &gtk::Scale {
        &self.zoom
    }

    /// The current zoom step (`0..=4`).
    pub fn zoom_step(&self) -> i32 {
        self.zoom.value().round() as i32
    }

    /// Updates the item count and selection text.
    pub fn set_counts(&self, total: u32, selection: &[&Entry]) {
        let text = if selection.is_empty() {
            match total {
                1 => "1 item".to_string(),
                count => format!("{count} items"),
            }
        } else {
            crate::entry::selection_summary(selection)
        };
        self.summary.set_label(&text);
    }

    /// Updates the free-space text.
    pub fn set_free(&self, usage: Option<Usage>) {
        match usage {
            Some(usage) => self
                .free
                .set_label(&format!("{} free", format_size(usage.free))),
            None => self.free.set_label(""),
        }
    }

    /// The summary text, for tests and the verify harness.
    pub fn summary_text(&self) -> String {
        self.summary.text().to_string()
    }
}

impl Default for StatusBar {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/home/tester")
    }

    #[test]
    fn standard_places_cover_the_expected_folders() {
        let places = standard_places(&home(), &home().join(".local/share"));
        let labels: Vec<_> = places.iter().map(|place| place.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Home",
                "Desktop",
                "Documents",
                "Downloads",
                "Projects",
                "Pictures",
                "Music",
                "Videos"
            ]
        );
        assert_eq!(places[0].path, home());
        assert_eq!(places[2].path, home().join("Documents"));
        assert_eq!(places[4].label, "Projects");
        assert_eq!(places[4].path, home().join("Projects"));
        assert_eq!(places[4].icon, "folder-code-symbolic");
        assert_eq!(
            place_icon_name("folder-code-symbolic", false),
            "folder-symbolic"
        );
        assert_eq!(
            place_icon_name("folder-code-symbolic", true),
            "folder-code-symbolic"
        );
        assert_eq!(place_icon_name("folder-symbolic", false), "folder-symbolic");
    }

    #[test]
    fn projects_place_is_present_whether_or_not_the_folder_exists() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-projects-place-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        // Missing ~/Projects must still yield a valid place, never a panic.
        let missing = standard_places(&scratch, &scratch.join(".local/share"));
        assert!(missing.iter().any(|place| place.label == "Projects"));
        std::fs::create_dir_all(scratch.join("Projects")).unwrap();
        let existing = standard_places(&scratch, &scratch.join(".local/share"));
        assert_eq!(
            existing
                .iter()
                .find(|place| place.label == "Projects")
                .map(|place| place.path.clone()),
            Some(scratch.join("Projects"))
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[gtk::test]
    fn context_menu_opens_with_body_focus_and_no_row_highlight() {
        use gtk::prelude::*;
        use std::time::{Duration, Instant};

        install_style();
        let window = gtk::Window::new();
        let anchor = Button::new();
        window.set_child(Some(&anchor));
        window.present();

        let popover = Popover::new();
        popover.add_css_class("tupai-context-menu");
        popover.set_has_arrow(false);
        let slot = popover_slot();
        let body = context_menu_body();
        for label in ["First", "Second", "Third"] {
            body.append(&context_item(label, None));
        }
        let buttons = menu_buttons(&body);
        assert_eq!(buttons.len(), 3);
        assert!(buttons.iter().all(|button| {
            !button.is_focusable() && !button.can_focus() && !button.gets_focus_on_click()
        }));
        finish_context_menu(&popover, &body, &slot);
        popover.set_child(Some(&body));
        popover.set_parent(&anchor);
        present_context_menu(&popover, &body);

        let context = gtk::glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !body.has_focus() && Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(body.has_focus(), "the menu body must own initial focus");
        assert!(popover.default_widget().is_none());
        assert!(body.is_focusable() && body.can_focus());
        assert!(
            buttons.iter().all(|button| !button.has_focus()),
            "no row may steal initial focus"
        );
        assert!(
            buttons
                .iter()
                .all(|button| !button.has_css_class("tupai-menu-active")),
            "no row may start highlighted"
        );
        assert!(body.has_css_class("tupai-menu-idle"));
        close_context_menu(&slot);
        let deadline = Instant::now() + Duration::from_secs(2);
        while popover.parent().is_some() && Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            popover.parent().is_none(),
            "closing a context menu must detach it from its parent"
        );
        assert!(
            slot.borrow().is_none(),
            "the active popover slot must clear"
        );
        window.destroy();
    }

    #[test]
    fn trash_appears_only_when_it_exists() {
        let missing = PathBuf::from("/definitely/not/a/data/home");
        let places = standard_places(&home(), &missing);
        assert!(!places.iter().any(|place| place.label == "Trash"));

        let existing = std::env::temp_dir().join(format!(
            "delima-files-places-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&existing);
        std::fs::create_dir_all(existing.join("Trash/files")).unwrap();
        let places = standard_places(&home(), &existing);
        assert!(places
            .iter()
            .any(|place| place.label == "Trash" && place.is_trash));
        assert!(places
            .iter()
            .filter(|place| place.label != "Trash")
            .all(|place| !place.is_trash));
        let _ = std::fs::remove_dir_all(&existing);
    }

    fn menu_labels(body: &GtkBox) -> Vec<String> {
        menu_buttons(body)
            .into_iter()
            .filter_map(|button| button.child())
            .filter_map(|child| child.downcast::<GtkBox>().ok())
            .filter_map(|row| row.first_child())
            .filter_map(|label| label.downcast::<Label>().ok())
            .map(|label| label.text().to_string())
            .collect()
    }

    fn menu_for(path: &Path, bookmarked: bool, is_trash: bool) -> Vec<String> {
        let actions: Rc<dyn Fn(PlaceAction, PathBuf)> = Rc::new(|_, _| {});
        let slot = popover_slot();
        let (_popover, body) = build_place_menu(path, bookmarked, is_trash, &actions, &slot);
        menu_labels(&body)
    }

    #[gtk::test]
    fn trash_place_menu_offers_empty_trash_once() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-trash-menu-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let trash = scratch.join("Trash/files");
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&trash).unwrap();
        std::fs::write(trash.join("discarded.txt"), b"x").unwrap();
        let labels = menu_for(&trash, false, true);
        assert_eq!(
            labels.iter().filter(|label| *label == "Empty Trash…").count(),
            1
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[gtk::test]
    fn non_trash_place_menus_omit_empty_trash() {
        let home = home();
        for (path, bookmarked) in [
            (home.clone(), false),
            (home.join("Documents"), false),
            (home.join("Custom"), true),
        ] {
            let labels = menu_for(&path, bookmarked, false);
            assert!(
                !labels.iter().any(|label| label == "Empty Trash…"),
                "unexpected Empty Trash in menu for {}: {labels:?}",
                path.display()
            );
        }
        assert!(menu_for(&home.join("Custom"), true, false)
            .iter()
            .any(|label| label == "Remove Bookmark"));
    }

    #[test]
    fn devices_get_icons_by_filesystem() {
        assert_eq!(device_icon("ext4"), "drive-harddisk-symbolic");
        assert_eq!(device_icon("vfat"), "drive-harddisk-usb-symbolic");
        assert_eq!(device_icon("fuse.sshfs"), "folder-remote-symbolic");
        assert_eq!(device_icon("iso9660"), "media-optical-symbolic");
        assert_eq!(
            device_icon_for(DeviceKind::Optical, ""),
            "media-optical-symbolic"
        );
        assert_eq!(
            device_icon_for(DeviceKind::Network, "fuse.sshfs"),
            "folder-remote-symbolic"
        );
        assert_eq!(
            device_icon_for(DeviceKind::Removable, "ext4"),
            "drive-removable-media-symbolic"
        );
        assert_eq!(
            device_icon_for(DeviceKind::Internal, "ext4"),
            "drive-harddisk-symbolic"
        );
    }
}
