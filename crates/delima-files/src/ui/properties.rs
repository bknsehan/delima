//! The Properties dialog: General and Permissions tabs.
//!
//! Directory sizes are computed by a cancellable background scan, so opening
//! Properties on a huge tree shows the dialog immediately and fills the size in
//! when the walk finishes — never a frozen window.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::entry::{Entry, format_size};
use crate::loader::{
    Cancel, TreeSize, describe_io_error, format_timestamp, scan_tree_with_progress,
};
use crate::mounts::{self, Mount};
use tupai::{TupaiDialog, TupaiSwitch, dialog_scrolled};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, Entry as GtkEntry, Image, Label, Notebook, Orientation,
    ProgressBar, Window,
};

/// What the dialog edits and reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    pub owner_read: bool,
    pub owner_write: bool,
    pub owner_execute: bool,
    pub group_read: bool,
    pub group_write: bool,
    pub group_execute: bool,
    pub other_read: bool,
    pub other_write: bool,
    pub other_execute: bool,
}

impl Permissions {
    /// Decodes Unix mode bits.
    pub fn from_mode(mode: u32) -> Self {
        Self {
            owner_read: mode & 0o400 != 0,
            owner_write: mode & 0o200 != 0,
            owner_execute: mode & 0o100 != 0,
            group_read: mode & 0o040 != 0,
            group_write: mode & 0o020 != 0,
            group_execute: mode & 0o010 != 0,
            other_read: mode & 0o004 != 0,
            other_write: mode & 0o002 != 0,
            other_execute: mode & 0o001 != 0,
        }
    }

    /// Encodes back into Unix mode bits, preserving nothing else.
    pub fn to_mode(self) -> u32 {
        let mut mode = 0;
        for (flag, bit) in [
            (self.owner_read, 0o400),
            (self.owner_write, 0o200),
            (self.owner_execute, 0o100),
            (self.group_read, 0o040),
            (self.group_write, 0o020),
            (self.group_execute, 0o010),
            (self.other_read, 0o004),
            (self.other_write, 0o002),
            (self.other_execute, 0o001),
        ] {
            if flag {
                mode |= bit;
            }
        }
        mode
    }

    /// Whether the file is executable by anyone.
    pub fn is_executable(self) -> bool {
        self.owner_execute || self.group_execute || self.other_execute
    }

    /// The "allow executing" switch: owner execute, with read/write untouched.
    pub fn with_executable(mut self, executable: bool) -> Self {
        self.owner_execute = executable;
        self
    }
}

/// Edits staged in the Properties dialog, compared against the saved baseline.
///
/// Nothing is written to disk until **Apply**: each control only records its
/// value here, so a dialog full of toggles performs no I/O and a half-finished
/// edit can be abandoned by closing. Kept pure so dirty detection is tested
/// without a display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Staged {
    /// The name field's text.
    pub name: String,
    /// The mode the Permissions page currently describes.
    pub permissions: Permissions,
}

impl Staged {
    /// Captures the baseline of `path` for the given entry.
    pub fn baseline(entry: &Entry) -> Self {
        Self {
            name: entry.name.clone(),
            permissions: read_permissions(&entry.path).unwrap_or(Permissions::from_mode(0o644)),
        }
    }

    /// Whether the name field differs from the baseline.
    pub fn name_changed(&self, saved: &Self) -> bool {
        let trimmed = self.name.trim();
        !trimmed.is_empty() && trimmed != saved.name
    }

    /// Whether any permission bit differs from the baseline.
    pub fn permissions_changed(&self, saved: &Self) -> bool {
        self.permissions.to_mode() != saved.permissions.to_mode()
    }

    /// Whether the dialog has anything to commit.
    pub fn is_dirty(&self, saved: &Self) -> bool {
        self.name_changed(saved) || self.permissions_changed(saved)
    }
}

/// Applies `permissions` to `path`.
pub fn apply_permissions(path: &Path, permissions: Permissions) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = permissions.to_mode();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| format!("Changing permissions: {error}"))
}

/// Reads the current permissions of `path`.
pub fn read_permissions(path: &Path) -> Option<Permissions> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(Permissions::from_mode(meta.permissions().mode()))
}

/// Owner and group names for `path`, resolved through `/etc/passwd` and
/// `/etc/group` so no `libc` binding is needed.
pub fn owner_and_group(path: &Path) -> (String, String) {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return ("Unknown".to_string(), "Unknown".to_string());
    };
    (
        lookup_name("/etc/passwd", meta.uid()).unwrap_or_else(|| meta.uid().to_string()),
        lookup_name("/etc/group", meta.gid()).unwrap_or_else(|| meta.gid().to_string()),
    )
}

/// Finds the name for `id` in a passwd-style file.
fn lookup_name(file: &str, id: u32) -> Option<String> {
    let contents = std::fs::read_to_string(file).ok()?;
    for line in contents.lines() {
        let mut fields = line.split(':');
        let name = fields.next()?;
        fields.next()?; // password placeholder
        let Ok(field_id) = fields.next()?.parse::<u32>() else {
            continue;
        };
        if field_id == id {
            return Some(name.to_string());
        }
    }
    None
}

/// Combined statistics for a multi-selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MultiSummary {
    /// Total entries selected.
    pub count: usize,
    /// Regular files selected.
    pub files: usize,
    /// Folders selected.
    pub folders: usize,
    /// Sum of the selected files' sizes in bytes; folders contribute zero
    /// until they are scanned individually.
    pub bytes: u64,
}

/// Summarises a multi-selection for the Properties dialog and tests.
#[must_use]
pub fn multi_summary(entries: &[Entry]) -> MultiSummary {
    let mut summary = MultiSummary {
        count: entries.len(),
        ..MultiSummary::default()
    };
    for entry in entries {
        if entry.kind.is_dir() {
            summary.folders += 1;
        } else {
            summary.files += 1;
            summary.bytes = summary.bytes.saturating_add(entry.size);
        }
    }
    summary
}

/// The dialog itself.
pub struct PropertiesDialog {
    dialog: TupaiDialog,
    cancel: Cancel,
}

impl PropertiesDialog {
    /// Opens a compact summary dialog for a multi-selection: count, file and
    /// folder breakdown, combined byte size and common location.
    pub fn open_multi(parent: &impl IsA<gtk::Window>, entries: &[Entry]) {
        let summary = multi_summary(entries);
        let title = format!("{} Items Properties", summary.count);
        let dialog = TupaiDialog::new(Some(parent), &title, 430, 330);
        dialog.set_min_size(380, 290);
        dialog.window().set_modal(false);

        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(10);
        body.set_margin_start(12);
        body.set_margin_end(12);

        let header = GtkBox::new(Orientation::Horizontal, 12);
        let icon = Image::from_icon_name("folder-symbolic");
        icon.set_pixel_size(42);
        icon.set_valign(Align::Start);
        header.append(&icon);
        let heading = GtkBox::new(Orientation::Vertical, 2);
        let count = Label::new(Some(&format!("{} items selected", summary.count)));
        count.add_css_class("tupai-property-name");
        count.set_halign(Align::Start);
        heading.append(&count);
        let size = Label::new(Some(&format!(
            "Combined size {}",
            format_size(summary.bytes)
        )));
        size.add_css_class("tupai-caption");
        size.set_halign(Align::Start);
        heading.append(&size);
        header.append(&heading);
        body.append(&header);

        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let first_parent = entries.first().and_then(|entry| entry.path.parent());
        let common_parent = first_parent.filter(|parent| {
            entries
                .iter()
                .all(|entry| entry.path.parent() == Some(*parent))
        });
        let location = common_parent
            .map(|parent| parent.display().to_string())
            .unwrap_or_else(|| "Multiple locations".to_string());
        for (label, value) in [
            ("Items", summary.count.to_string()),
            ("Files", summary.files.to_string()),
            ("Folders", summary.folders.to_string()),
            ("Combined Size", format_size(summary.bytes)),
            ("Location", location),
        ] {
            body.append(&property_row(label, &value));
        }
        dialog.content().append(&body);

        let close = Button::with_label("Close");
        close.add_css_class("tupai-primary");
        {
            let dialog = dialog.clone();
            close.connect_clicked(move |_| dialog.close());
        }
        {
            let key_dialog = dialog.clone();
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gtk::gdk::Key::Escape {
                    key_dialog.close();
                    gtk::glib::Propagation::Stop
                } else {
                    gtk::glib::Propagation::Proceed
                }
            });
            dialog.window().add_controller(key);
        }
        dialog.add_action(&close);
        dialog.present();
    }

    /// Opens Properties for `entry`, scanning directories in the background.
    ///
    /// `on_applied` runs after a successful `Apply`, so the caller can reload
    /// the folder and reselect the renamed entry.
    pub fn open(
        parent: &impl IsA<gtk::Window>,
        entry: &Entry,
        on_applied: impl Fn(&Path) + 'static,
    ) {
        let dialog = TupaiDialog::new(
            Some(parent),
            &format!("{} Properties", entry.name),
            430,
            510,
        );
        dialog.set_min_size(380, 380);
        dialog.window().set_modal(false);

        let cancel = Cancel::new();
        let notebook = Notebook::new();
        notebook.add_css_class("tupai-properties-tabs");

        let general = GtkBox::new(Orientation::Vertical, 6);
        general.set_margin_top(10);
        general.set_margin_bottom(10);
        general.set_margin_start(10);
        general.set_margin_end(10);
        let permissions = GtkBox::new(Orientation::Vertical, 6);
        permissions.set_margin_top(10);
        permissions.set_margin_bottom(10);
        permissions.set_margin_start(10);
        permissions.set_margin_end(10);

        let saved = Rc::new(RefCell::new(Staged::baseline(entry)));
        let staged = Rc::new(RefCell::new(Staged::baseline(entry)));

        // `Apply` exists only while an edit is pending, so a read-only
        // inspection shows a single `Close`.
        let apply = Button::with_label("Apply");
        apply.add_css_class("tupai-primary");
        apply.set_visible(false);

        build_general(&general, entry, &cancel, &staged, &saved, &apply);
        build_permissions(&permissions, entry, &staged, &saved, &apply);

        notebook.append_page(
            &dialog_scrolled(&general),
            Some(&Label::new(Some("General"))),
        );
        notebook.append_page(
            &dialog_scrolled(&permissions),
            Some(&Label::new(Some("Permissions"))),
        );
        notebook.set_vexpand(true);
        dialog.content().append(&notebook);

        let close = Button::with_label("Close");
        close.add_css_class("tupai-secondary");
        {
            let dialog = dialog.clone();
            close.connect_clicked(move |_| dialog.close());
        }
        {
            let dialog = dialog.clone();
            let entry = entry.clone();
            let staged = staged.clone();
            let saved = saved.clone();
            let button = apply.clone();
            let target = apply.clone();
            let on_applied = Rc::new(on_applied);
            button.connect_clicked(move |_| {
                if let Some(path) = commit(&dialog, &entry, &staged, &saved, &target) {
                    on_applied(&path);
                }
            });
        }
        dialog.add_action(&close);
        dialog.add_action(&apply);
        dialog.present();

        // Abandon the scan if the dialog closes before it finishes.
        let cancel_on_close = cancel.clone();
        dialog.window().connect_close_request(move |_| {
            cancel_on_close.cancel();
            gtk::glib::Propagation::Proceed
        });
    }

    /// The underlying window.
    pub fn window(&self) -> &Window {
        self.dialog.window()
    }

    /// The cancellation token of the size scan.
    pub fn cancel(&self) -> &Cancel {
        &self.cancel
    }
}

/// Opens Properties in **Device Alias** mode for a sidebar device.
///
/// Only the cosmetic display name in `devices.conf` is edited: the mount path
/// and the on-disk volume label are never touched, so this dialog deliberately
/// offers no filesystem rename. `on_saved` refreshes the sidebar immediately.
pub fn open_device_alias(
    parent: &impl IsA<gtk::Window>,
    config_home: &Path,
    mount: &Mount,
    on_saved: impl Fn() + 'static,
) {
    let dialog = TupaiDialog::new(
        Some(parent),
        &format!("{} Properties", mount.label),
        430,
        340,
    );
    dialog.set_min_size(380, 300);
    dialog.window().set_modal(false);
    let on_saved: Rc<dyn Fn()> = Rc::new(on_saved);

    let aliases = mounts::load_aliases(config_home);
    let current_alias = Rc::new(RefCell::new(
        aliases.get(&mount.mount_point).map(str::to_string),
    ));

    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);

    let header = GtkBox::new(Orientation::Horizontal, 12);
    let icon = Image::from_icon_name(crate::ui::sidebar::device_icon(&mount.filesystem));
    icon.set_pixel_size(42);
    icon.set_valign(Align::Start);
    header.append(&icon);

    let field = GtkBox::new(Orientation::Vertical, 2);
    let heading = Label::new(Some("Display Name"));
    heading.add_css_class("tupai-caption");
    heading.set_halign(Align::Start);
    field.append(&heading);
    let entry = GtkEntry::new();
    entry.set_text(
        current_alias
            .borrow()
            .as_deref()
            .unwrap_or(mount.label.as_str()),
    );
    entry.set_hexpand(true);
    entry.add_css_class("tupai-property-name");
    field.append(&entry);
    let note = Label::new(Some(
        "Display name only — mount path and volume label on disk are unchanged",
    ));
    note.add_css_class("tupai-caption");
    note.set_halign(Align::Start);
    note.set_wrap(true);
    field.append(&note);
    let warning = Label::new(None);
    warning.add_css_class("tupai-inline-warning");
    warning.set_halign(Align::Start);
    warning.set_visible(false);
    field.append(&warning);
    header.append(&field);
    body.append(&header);

    body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    for (label, value) in [
        ("Mount point", mount.mount_point.display().to_string()),
        ("Device", mount.device.clone()),
        ("Filesystem", mount.filesystem.clone()),
    ] {
        body.append(&property_row(label, &value));
    }
    dialog.content().append(&body);

    let apply = Button::with_label("Apply");
    apply.add_css_class("tupai-primary");
    apply.set_visible(false);
    let reset = Button::with_label("Reset Name");
    reset.add_css_class("tupai-secondary");
    reset.set_visible(current_alias.borrow().is_some());
    let close = Button::with_label("Close");
    close.add_css_class("tupai-secondary");

    // Live validation: a blank/control-character name disables Apply and says
    // why, before anything reaches `devices.conf`.
    let refresh = {
        let entry = entry.clone();
        let warning = warning.clone();
        let apply = apply.clone();
        let current = current_alias.clone();
        let base = mount.label.clone();
        Rc::new(move || {
            let display = current.borrow().clone().unwrap_or_else(|| base.clone());
            let dirty = entry.text().trim() != display.trim();
            match mounts::validate_alias_name(&entry.text()) {
                Ok(_) => {
                    warning.set_visible(false);
                    apply.set_sensitive(true);
                }
                Err(reason) => {
                    warning.set_text(&reason);
                    warning.set_visible(true);
                    apply.set_sensitive(false);
                }
            }
            apply.set_visible(dirty);
            if !dirty {
                warning.set_visible(false);
            }
        })
    };
    {
        let refresh = refresh.clone();
        entry.connect_changed(move |_| refresh());
    }
    refresh();

    {
        let dialog = dialog.clone();
        close.connect_clicked(move |_| dialog.close());
    }
    {
        let config_home = config_home.to_path_buf();
        let mount_point = mount.mount_point.clone();
        let base = mount.label.clone();
        let entry = entry.clone();
        let warning = warning.clone();
        let apply = apply.clone();
        let reset_button = reset.clone();
        let current = current_alias.clone();
        let on_saved = on_saved.clone();
        let refresh = refresh.clone();
        reset.connect_clicked(move |_| {
            let mut aliases = mounts::load_aliases(&config_home);
            aliases.clear(&mount_point);
            if let Err(error) = mounts::save_aliases(&config_home, &aliases) {
                warning.set_text(&format!("Saving device names: {error}"));
                warning.set_visible(true);
                return;
            }
            *current.borrow_mut() = None;
            entry.set_text(&base);
            reset_button.set_visible(false);
            apply.set_visible(false);
            refresh();
            on_saved();
        });
    }
    {
        let dialog = dialog.clone();
        let config_home = config_home.to_path_buf();
        let mount_point = mount.mount_point.clone();
        let entry = entry.clone();
        let warning = warning.clone();
        let on_saved = on_saved.clone();
        apply.connect_clicked(move |_| {
            let text = entry.text().to_string();
            let Ok(name) = mounts::validate_alias_name(&text) else {
                return;
            };
            let mut aliases = mounts::load_aliases(&config_home);
            aliases.set(&mount_point, name);
            if let Err(error) = mounts::save_aliases(&config_home, &aliases) {
                warning.set_text(&format!("Saving device names: {error}"));
                warning.set_visible(true);
                return;
            }
            on_saved();
            dialog.close();
        });
    }

    dialog.add_action(&reset);
    dialog.add_action(&close);
    dialog.add_action(&apply);
    dialog.present();
    entry.grab_focus();
    entry.select_region(0, -1);
}

/// Shows `Apply` only while an edit differs from the saved baseline.
fn reveal_apply(staged: &Rc<RefCell<Staged>>, saved: &Rc<RefCell<Staged>>, apply: &Button) {
    let dirty = staged.borrow().is_dirty(&saved.borrow());
    apply.set_visible(dirty);
}

/// Commits staged edits: rename first, then permissions.
///
/// The rename runs first so the permission write targets the new path; a
/// failure leaves the dialog open with `Apply` still visible rather than
/// silently discarding what the user typed.
fn commit(
    dialog: &TupaiDialog,
    entry: &Entry,
    staged: &Rc<RefCell<Staged>>,
    saved: &Rc<RefCell<Staged>>,
    apply: &Button,
) -> Option<PathBuf> {
    let pending = staged.borrow().clone();
    let baseline = saved.borrow().clone();
    let mut path = entry.path.clone();
    let mut failure: Option<String> = None;

    if pending.name_changed(&baseline) {
        match crate::ops::rename(&path, pending.name.trim()) {
            Ok(renamed) => path = renamed,
            Err(error) => failure = Some(error),
        }
    }
    if failure.is_none()
        && pending.permissions_changed(&baseline)
        && let Err(error) = apply_permissions(&path, pending.permissions)
    {
        failure = Some(error);
    }

    match failure {
        Some(error) => {
            show_error(Some(dialog.window()), &error);
            None
        }
        None => {
            // Re-read so the baseline reflects what is actually on disk.
            let mut fresh = Staged {
                name: pending.name.trim().to_string(),
                permissions: read_permissions(&path).unwrap_or(pending.permissions),
            };
            fresh.name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or(fresh.name);
            dialog
                .window()
                .set_title(Some(&format!("{} Properties", fresh.name)));
            *saved.borrow_mut() = fresh.clone();
            *staged.borrow_mut() = fresh;
            apply.set_visible(false);
            Some(path)
        }
    }
}

/// Builds the General page and kicks off the size scan for directories.
fn build_general(
    page: &GtkBox,
    entry: &Entry,
    closing: &Cancel,
    staged: &Rc<RefCell<Staged>>,
    saved: &Rc<RefCell<Staged>>,
    apply: &Button,
) {
    let header = GtkBox::new(Orientation::Horizontal, 12);
    let icon = Image::from_icon_name(crate::ui::view::icon_for(entry));
    icon.set_pixel_size(48);
    header.append(&icon);

    let name_box = GtkBox::new(Orientation::Vertical, 2);
    let name = GtkEntry::new();
    name.set_text(&entry.name);
    name.add_css_class("tupai-property-name");
    name.set_hexpand(true);
    let protected = crate::ops::check_rename_allowed(&entry.path).is_err();
    if protected {
        name.set_editable(false);
        name.add_css_class("tupai-readonly");
    }
    name_box.append(&name);
    let warning = Label::new(None);
    warning.add_css_class("tupai-inline-warning");
    warning.set_halign(Align::Start);
    warning.set_visible(false);
    name_box.append(&warning);
    if protected {
        let notice = Label::new(Some("Protected location — path cannot be changed"));
        notice.add_css_class("tupai-caption");
        notice.set_halign(Align::Start);
        name_box.append(&notice);
    }
    let kind = Label::new(Some(&entry.type_label()));
    kind.add_css_class("tupai-caption");
    kind.set_halign(Align::Start);
    name_box.append(&kind);
    header.append(&name_box);
    page.append(&header);

    // The name is staged, not renamed on the spot: typing reveals `Apply`,
    // and only that commits. Enter still commits, which is what the editable
    // field implies on every platform.
    {
        let staged = staged.clone();
        let saved = saved.clone();
        let apply = apply.clone();
        let warning = warning.clone();
        let path = entry.path.clone();
        name.connect_changed(move |field| {
            staged.borrow_mut().name = field.text().to_string();
            // Live validation: an invalid or already-taken candidate disables
            // Apply and explains itself before anything is written.
            match crate::ops::validate_rename(&path, &field.text()) {
                Ok(()) => {
                    warning.set_visible(false);
                    apply.set_sensitive(true);
                }
                Err(reason) => {
                    warning.set_text(&reason);
                    warning.set_visible(true);
                    apply.set_sensitive(false);
                }
            }
            reveal_apply(&staged, &saved, &apply);
        });
    }

    page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let location = entry
        .path
        .parent()
        .map(|parent| parent.display().to_string())
        .unwrap_or_else(|| "/".to_string());
    for (label, value) in [
        ("Location", location),
        ("Type", entry.type_label()),
        (
            "Extension",
            if entry.extension.is_empty() {
                "None".to_string()
            } else {
                entry.extension.to_uppercase()
            },
        ),
    ] {
        page.append(&property_row(label, &value));
    }

    // Size and item count. A mounted filesystem reports its capacity from
    // statvfs immediately and only crawls on request: a 900 GB drive would
    // otherwise walk for minutes behind a silent "Calculating…". An ordinary
    // folder crawls automatically, streaming counts as they arrive.
    let volume = volume_for(&entry.path);
    let is_dir = entry.kind.is_dir();
    let size_value = Label::new(Some(&match (&volume, is_dir) {
        (Some(_), _) => "Volume usage shown above".to_string(),
        (None, true) => "Calculating…".to_string(),
        (None, false) => format_size(entry.size),
    }));
    size_value.add_css_class("tupai-value");
    size_value.set_halign(Align::Start);
    page.append(&property_row_widget("Size", &size_value));

    let progress = ProgressBar::new();
    progress.add_css_class("tupai-progress");
    progress.set_pulse_step(0.1);

    if let Some(volume) = &volume {
        page.append(&volume_card(volume));
    }

    // Scan controls: an explicit start for drives, a live Stop for folders.
    let controls = GtkBox::new(Orientation::Horizontal, 8);
    controls.set_halign(Align::Start);
    let scan_button = Button::with_label("Scan Contents");
    scan_button.add_css_class("tupai-secondary");
    let stop_button = Button::with_label("Stop");
    stop_button.add_css_class("tupai-secondary");
    stop_button.set_visible(false);
    controls.append(&scan_button);
    controls.append(&stop_button);

    let scannable = is_dir;
    if scannable {
        page.append(&controls);
        page.append(&progress);
    }

    if scannable {
        let root = entry.path.clone();
        let size_value = size_value.clone();
        let progress = progress.clone();
        let auto_start = volume.is_none();

        // Closing the dialog cancels whichever scan is live. The watcher is
        // registered once and reads the current token, so pressing
        // "Scan Contents" repeatedly cannot pile up callbacks.
        let live: Arc<std::sync::Mutex<Option<Cancel>>> = Arc::new(std::sync::Mutex::new(None));
        {
            let live = Arc::clone(&live);
            closing.on_cancel(move || {
                let token = live.lock().ok().and_then(|slot| slot.clone());
                if let Some(cancel) = token {
                    cancel.cancel();
                }
            });
        }

        // Each start creates a fresh token so a stopped scan can be resumed.
        let begin = {
            let live = Arc::clone(&live);
            let root = root.clone();
            let size_value = size_value.clone();
            let progress = progress.clone();
            let scan_button = scan_button.clone();
            let stop_button = stop_button.clone();
            move || {
                let cancel = Cancel::new();
                if let Ok(mut slot) = live.lock() {
                    *slot = Some(cancel.clone());
                }
                let cancel_for_thread = cancel.clone();
                size_value.set_text("Calculating…");
                progress.set_fraction(0.0);
                scan_button.set_visible(false);
                stop_button.set_visible(true);

                // Progress snapshots travel over a channel; a main-loop source
                // drains them, so the worker never touches a widget off-thread
                // and the bar advances from real counts instead of animating.
                //
                // The bar is deliberately NOT pulsed: an indeterminate GTK
                // progress bar animates on the frame clock, which turns one
                // directory walk into a continuous 60fps commit stream. Every
                // such frame forces the compositor through a full-scene
                // capture, so the walk starved both processes and the window
                // stopped answering the host's ping.
                let (sender, receiver) = std::sync::mpsc::channel::<TreeSize>();
                let active = Arc::new(AtomicBool::new(true));
                {
                    let label = size_value.clone();
                    let progress = progress.clone();
                    let active = Arc::clone(&active);
                    gtk::glib::timeout_add_local(
                        std::time::Duration::from_millis(150),
                        move || {
                            let mut latest = None;
                            while let Ok(snapshot) = receiver.try_recv() {
                                latest = Some(snapshot);
                            }
                            if let Some(total) = latest {
                                label.set_text(&size_summary(total));
                                progress.set_fraction(scan_fraction(total));
                            }
                            if active.load(Ordering::Relaxed) {
                                gtk::glib::ControlFlow::Continue
                            } else {
                                gtk::glib::ControlFlow::Break
                            }
                        },
                    );
                }

                {
                    let root = root.clone();
                    let size_value = size_value.clone();
                    let progress = progress.clone();
                    let scan_button = scan_button.clone();
                    let stop_button = stop_button.clone();
                    let active = Arc::clone(&active);
                    gtk::glib::spawn_future_local(async move {
                        let result = gtk::gio::spawn_blocking(move || {
                            scan_tree_with_progress(&root, &cancel_for_thread, |snapshot| {
                                let _ = sender.send(snapshot);
                            })
                        })
                        .await;
                        active.store(false, Ordering::Relaxed);
                        scan_button.set_visible(true);
                        stop_button.set_visible(false);
                        match result {
                            Ok(total) => {
                                size_value.set_text(&size_summary(total));
                                progress.set_fraction(1.0);
                            }
                            Err(_) => size_value.set_text("Unavailable"),
                        }
                    });
                }
            }
        };

        // Stop is connected once, outside `begin`. Connecting it inside would
        // add another handler to the same button on every scan, so a second
        // "Scan Contents" click would run N cancel callbacks and the widget
        // would keep growing a handler list for the dialog's whole lifetime.
        // The token it cancels is read from `live`, which `begin` always points
        // at the current scan.
        {
            let live = Arc::clone(&live);
            let stop_button = stop_button.clone();
            stop_button.connect_clicked(move |button| {
                let token = live.lock().ok().and_then(|slot| slot.clone());
                if let Some(cancel) = token {
                    cancel.cancel();
                }
                button.set_visible(false);
            });
        }

        if auto_start {
            begin();
        } else {
            let begin = std::rc::Rc::new(begin);
            let start = begin.clone();
            scan_button.connect_clicked(move |_| start());
        }
    }

    page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let meta = std::fs::metadata(&entry.path).ok();
    let created = meta
        .as_ref()
        .and_then(|meta| meta.created().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| format_timestamp(duration.as_secs() as i64))
        .unwrap_or_else(|| "Unknown".to_string());
    let modified = format_timestamp(entry.modified);
    let accessed = meta
        .as_ref()
        .and_then(|meta| meta.accessed().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| format_timestamp(duration.as_secs() as i64))
        .unwrap_or_else(|| "Unknown".to_string());
    page.append(&property_row("Created", &created));
    page.append(&property_row("Modified", &modified));
    page.append(&property_row("Accessed", &accessed));

    page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let flags = GtkBox::new(Orientation::Vertical, 4);
    let hidden = TupaiSwitch::with_active(entry.hidden);
    hidden.widget().set_sensitive(false);
    flags.append(&switch_row(
        "Hidden",
        &hidden,
        "A dotfile: hidden by default",
    ));
    let read_only = TupaiSwitch::with_active(
        read_permissions(&entry.path).is_some_and(|permissions| !permissions.owner_write),
    );
    {
        let staged = staged.clone();
        let saved = saved.clone();
        let apply = apply.clone();
        read_only.widget().connect_state_set(move |_, wanted| {
            // "On" means read-only, i.e. the owner's write bit is cleared.
            staged.borrow_mut().permissions.owner_write = !wanted;
            reveal_apply(&staged, &saved, &apply);
            gtk::glib::Propagation::Proceed
        });
    }
    flags.append(&switch_row(
        "Read-only",
        &read_only,
        "Clear the owner's write permission",
    ));
    page.append(&flags);
}

/// Builds the Permissions page.
fn build_permissions(
    page: &GtkBox,
    entry: &Entry,
    staged: &Rc<RefCell<Staged>>,
    saved: &Rc<RefCell<Staged>>,
    apply: &Button,
) {
    let (owner, group) = owner_and_group(&entry.path);
    page.append(&property_row("Owner", &owner));
    page.append(&property_row("Group", &group));
    page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let Some(permissions) = read_permissions(&entry.path) else {
        let unavailable = Label::new(Some("Permissions are not available for this item."));
        unavailable.add_css_class("tupai-caption");
        unavailable.set_halign(Align::Start);
        page.append(&unavailable);
        return;
    };

    let grid = GtkBox::new(Orientation::Vertical, 6);
    let headings = GtkBox::new(Orientation::Horizontal, 18);
    headings.set_margin_bottom(2);
    for text in ["", "Read", "Write", "Execute"] {
        let label = Label::new(Some(text));
        label.add_css_class("tupai-caption");
        label.set_width_chars(7);
        label.set_halign(Align::Center);
        headings.append(&label);
    }
    grid.append(&headings);

    for (row_name, flags) in [
        (
            "Owner",
            (
                permissions.owner_read,
                permissions.owner_write,
                permissions.owner_execute,
            ),
        ),
        (
            "Group",
            (
                permissions.group_read,
                permissions.group_write,
                permissions.group_execute,
            ),
        ),
        (
            "Others",
            (
                permissions.other_read,
                permissions.other_write,
                permissions.other_execute,
            ),
        ),
    ] {
        let row = GtkBox::new(Orientation::Horizontal, 18);
        let label = Label::new(Some(row_name));
        label.set_width_chars(8);
        label.set_halign(Align::Start);
        row.append(&label);
        for (index, active) in [flags.0, flags.1, flags.2].into_iter().enumerate() {
            let toggle = gtk::CheckButton::new();
            toggle.set_active(active);
            toggle.set_halign(Align::Center);
            toggle.set_width_request(56);
            // Staged, not written: each toggle edits the pending mode, and
            // `Apply` commits the whole set at once.
            let staged = staged.clone();
            let saved = saved.clone();
            let apply = apply.clone();
            toggle.connect_toggled(move |button| {
                let value = button.is_active();
                {
                    let mut pending = staged.borrow_mut();
                    let permissions = &mut pending.permissions;
                    match (row_name, index) {
                        ("Owner", 0) => permissions.owner_read = value,
                        ("Owner", 1) => permissions.owner_write = value,
                        ("Owner", _) => permissions.owner_execute = value,
                        ("Group", 0) => permissions.group_read = value,
                        ("Group", 1) => permissions.group_write = value,
                        ("Group", _) => permissions.group_execute = value,
                        (_, 0) => permissions.other_read = value,
                        (_, 1) => permissions.other_write = value,
                        (_, _) => permissions.other_execute = value,
                    }
                }
                reveal_apply(&staged, &saved, &apply);
            });
            row.append(&toggle);
        }
        grid.append(&row);
    }
    page.append(&grid);

    page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    // The prominent executable switch: one click sets or clears `chmod +x`.
    let execute = TupaiSwitch::with_active(permissions.is_executable());
    {
        let staged = staged.clone();
        let saved = saved.clone();
        let apply = apply.clone();
        execute.widget().connect_state_set(move |_, wanted| {
            // "Allow executing" sets the owner's execute bit.
            let mut pending = staged.borrow_mut();
            pending.permissions = pending.permissions.with_executable(wanted);
            drop(pending);
            reveal_apply(&staged, &saved, &apply);
            gtk::glib::Propagation::Proceed
        });
    }
    page.append(&switch_row(
        "Allow executing file as program",
        &execute,
        "Marks the file executable (chmod +x)",
    ));
}

/// A two-column label/value row.
fn property_row(label: &str, value: &str) -> GtkBox {
    let widget = Label::new(Some(value));
    widget.add_css_class("tupai-value");
    widget.set_halign(Align::Start);
    widget.set_selectable(true);
    widget.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    property_row_widget(label, &widget)
}

/// A two-column row with an arbitrary value widget.
fn property_row_widget(label: &str, value: &impl IsA<gtk::Widget>) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 12);
    let key = Label::new(Some(label));
    key.add_css_class("tupai-caption");
    key.set_width_chars(11);
    key.set_halign(Align::Start);
    key.set_valign(Align::Start);
    row.append(&key);
    value.set_hexpand(true);
    row.append(value);
    row
}

/// A switch row with a caption.
fn switch_row(label: &str, switch: &TupaiSwitch, caption: &str) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 12);
    let text = GtkBox::new(Orientation::Vertical, 1);
    text.set_hexpand(true);
    let title = Label::new(Some(label));
    title.set_halign(Align::Start);
    let subtitle = Label::new(Some(caption));
    subtitle.add_css_class("tupai-caption");
    subtitle.set_halign(Align::Start);
    text.append(&title);
    text.append(&subtitle);
    row.append(&text);
    row.append(switch.widget());
    row
}

/// Shows a failure in a modal Tupai dialog.
fn show_error(parent: Option<&Window>, message: &str) {
    let dialog = TupaiDialog::new(parent, "Could not change the item", 420, 220);
    dialog.set_min_size(360, 180);
    dialog.window().set_modal(true);
    let body = GtkBox::new(Orientation::Vertical, 8);
    body.set_margin_top(4);
    body.set_margin_bottom(4);
    body.set_margin_start(2);
    body.set_margin_end(2);
    let label = Label::new(Some(message));
    label.set_wrap(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    body.append(&label);
    dialog.content().append(&body);
    let close = Button::with_label("Close");
    close.add_css_class("tupai-primary");
    {
        let dialog = dialog.clone();
        close.connect_clicked(move |_| dialog.close());
    }
    dialog.add_action(&close);
    dialog.present();
}

/// A mounted filesystem backing `path`, if the path is a mount point.
///
/// Mount points are read from `/proc/mounts` and filtered to the same set the
/// sidebar shows, so a runtime mount can never masquerade as a user drive.
pub fn volume_for(path: &Path) -> Option<Mount> {
    let contents = std::fs::read_to_string("/proc/mounts").ok()?;
    let mounts = mounts::parse_mounts(&contents);
    mounts::mount_at(&mounts, path).cloned()
}

/// The capacity card shown for a mounted filesystem.
fn volume_card(mount: &Mount) -> GtkBox {
    let card = GtkBox::new(Orientation::Vertical, 6);
    card.add_css_class("tupai-properties-volume");

    let usage = mounts::usage_for(&mount.mount_point);
    let capacity = usage
        .map(|usage| format_size(usage.total))
        .unwrap_or_else(|| "Unknown".to_string());
    let used = usage
        .map(|usage| format_size(usage.used()))
        .unwrap_or_else(|| "Unknown".to_string());
    let free = usage
        .map(|usage| format_size(usage.free))
        .unwrap_or_else(|| "Unknown".to_string());

    for (label, value) in [
        ("Device", mount.device.clone()),
        ("Filesystem", mount.filesystem.clone()),
        ("Mount Point", mount.mount_point.display().to_string()),
        ("Capacity", capacity),
        ("Used", used),
        ("Free", free),
    ] {
        card.append(&property_row(label, &value));
    }

    if let Some(usage) = usage {
        let bar = ProgressBar::new();
        bar.add_css_class("tupai-progress");
        bar.set_fraction(usage.fraction());
        bar.set_show_text(true);
        bar.set_text(Some(&format!(
            "{:.0}% of {} used",
            usage.fraction() * 100.0,
            format_size(usage.total)
        )));
        card.append(&bar);
    }
    card
}

/// The summary text a directory scan produces, for tests.
/// Fraction of the scan bar to fill for `total` entries.
///
/// A directory walk has no known total, so the bar fills against a saturating
/// curve: it always advances with real counts, approaches but never reaches
/// one, and stays still while the walk is idle. Driving it from snapshots
/// instead of `pulse()` keeps the dialog from animating every frame.
#[must_use]
pub fn scan_fraction(total: TreeSize) -> f64 {
    let seen = (total.files + total.folders) as f64;
    if seen <= 0.0 {
        return 0.0;
    }
    // 2000 entries fills 50%, 20000 fills 91%, and it never reaches 1.0 until
    // the walk reports completion.
    let fraction = seen / (seen + 2000.0);
    fraction.min(0.99)
}

pub fn size_summary(total: TreeSize) -> String {
    format!(
        "{} · {} {}, {} {}",
        format_size(total.bytes),
        total.files,
        if total.files == 1 { "file" } else { "files" },
        total.folders,
        if total.folders == 1 {
            "folder"
        } else {
            "folders"
        }
    )
}

/// A path plus its permissions, for callers that only need the data.
pub fn describe(path: &Path) -> (PathBuf, Option<Permissions>) {
    (path.to_path_buf(), read_permissions(path))
}

/// The error sentence for an I/O failure, for the window's error surface.
pub fn describe_error(error: &std::io::Error) -> String {
    describe_io_error(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_round_trip_through_mode_bits() {
        let permissions = Permissions::from_mode(0o755);
        assert!(permissions.owner_read);
        assert!(permissions.owner_execute);
        // 0o755 is `rwxr-xr-x`: the owner keeps write.
        assert!(permissions.owner_write);
        assert!(!permissions.group_write);
        assert_eq!(permissions.to_mode(), 0o755);

        let read_only = Permissions::from_mode(0o444);
        assert_eq!(read_only.to_mode(), 0o444);
        assert!(!read_only.is_executable());
    }

    #[test]
    fn executable_switch_only_touches_owner_execute() {
        let base = Permissions::from_mode(0o644);
        let executable = base.with_executable(true);
        assert_eq!(executable.to_mode(), 0o744);
        assert!(executable.is_executable());
        let cleared = executable.with_executable(false);
        assert_eq!(cleared.to_mode(), 0o644);
    }

    #[test]
    fn applying_permissions_changes_the_mode() {
        let path = std::env::temp_dir().join(format!(
            "delima-files-perm-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, b"x").unwrap();
        apply_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_permissions(&path).unwrap().to_mode(), 0o600);
        apply_permissions(&path, Permissions::from_mode(0o755)).unwrap();
        assert!(read_permissions(&path).unwrap().is_executable());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn owner_and_group_resolve_to_names() {
        let (owner, group) = owner_and_group(Path::new("/"));
        assert!(!owner.is_empty());
        assert!(!group.is_empty());
        // Root is uid 0 on every Unix; the name must come from /etc/passwd.
        assert_eq!(owner, "root");
    }

    #[test]
    fn missing_paths_report_unknown_owner() {
        let (owner, group) = owner_and_group(Path::new("/definitely/not/here"));
        assert_eq!(owner, "Unknown");
        assert_eq!(group, "Unknown");
    }

    #[test]
    fn volume_for_detects_mount_roots_only() {
        // `/` is always a mount point, so it reports a volume.
        let root = volume_for(Path::new("/"));
        assert!(root.is_some(), "/ must be a mount root");
        let root = root.unwrap();
        assert_eq!(root.mount_point, std::path::PathBuf::from("/"));

        // A temp directory is an ordinary folder, not a drive.
        let scratch = std::env::temp_dir().join("delima-props-volume-probe");
        let _ = std::fs::create_dir_all(&scratch);
        assert!(volume_for(&scratch).is_none());
    }

    #[test]
    fn scan_fraction_advances_without_ever_completing() {
        // An idle walk stays at zero so the bar does not creep on its own.
        assert_eq!(
            scan_fraction(TreeSize {
                files: 0,
                folders: 0,
                bytes: 0,
                partial: false,
            }),
            0.0
        );
        // Real counts advance the bar monotonically.
        let small = scan_fraction(TreeSize {
            files: 100,
            folders: 10,
            bytes: 0,
            partial: false,
        });
        let large = scan_fraction(TreeSize {
            files: 50_000,
            folders: 2_000,
            bytes: 0,
            partial: false,
        });
        assert!(small > 0.0 && small < large, "{small} < {large}");
        // Only completion reports a full bar; a walk never guesses 100%.
        assert!(large < 1.0);
    }

    #[test]
    fn size_summary_is_readable() {
        let total = TreeSize {
            files: 3,
            folders: 2,
            bytes: 1_500_000,
            partial: false,
        };
        assert_eq!(size_summary(total), "1.5 MB · 3 files, 2 folders");
        let single = TreeSize {
            files: 1,
            folders: 0,
            bytes: 10,
            partial: false,
        };
        assert_eq!(size_summary(single), "10 B · 1 file, 0 folders");
    }

    #[test]
    fn describe_returns_path_and_permissions() {
        let (path, permissions) = describe(Path::new("/"));
        assert_eq!(path, PathBuf::from("/"));
        assert!(permissions.is_some());
    }

    #[test]
    fn multi_summary_counts_files_folders_and_bytes() {
        use crate::entry::{Entry, Kind};
        let file = |name: &str, size: u64| {
            Entry::new(
                name.into(),
                PathBuf::from("/tmp").join(name),
                Kind::File,
                size,
                0,
                false,
            )
        };
        let folder = Entry::new(
            "dir".into(),
            PathBuf::from("/tmp/dir"),
            Kind::Directory,
            0,
            0,
            false,
        );
        let summary = multi_summary(&[file("a", 1_000), file("b", 2_500), folder]);
        assert_eq!(summary.count, 3);
        assert_eq!(summary.files, 2);
        assert_eq!(summary.folders, 1);
        assert_eq!(summary.bytes, 3_500);
        assert_eq!(multi_summary(&[]).count, 0);
    }
}

#[cfg(test)]
mod dialog_tests {
    use super::*;
    use crate::entry::{Entry, Kind};

    fn entry_for(path: &Path) -> Entry {
        let meta = std::fs::metadata(path).unwrap();
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let kind = if meta.is_dir() {
            Kind::Directory
        } else {
            Kind::File
        };
        Entry::new(name, path.to_path_buf(), kind, meta.len(), 0, false)
    }

    /// A mount root opens with volume info and no automatic crawl.
    #[gtk::test]
    fn mount_root_shows_volume_instead_of_scanning() {
        let entry = entry_for(Path::new("/"));
        assert!(volume_for(&entry.path).is_some());
    }

    /// The dialog builds and presents with Tupai chrome.
    #[gtk::test]
    fn properties_dialog_opens_with_tupai_chrome() {
        let scratch = std::env::temp_dir().join("delima-props-dialog-test");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("a.txt"), b"hello").unwrap();
        let entry = entry_for(&scratch);

        let parent = gtk::Window::new();
        PropertiesDialog::open(&parent, &entry, |_| {});
        // The dialog is a real toplevel with the Tupai window class.
        let window = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|candidate| {
                candidate.title().as_deref() == Some("delima-props-dialog-test Properties")
            });
        assert!(window.is_some(), "the properties dialog must exist");
        let window = window.unwrap();
        assert!(window.has_css_class("tupai-dialog"));
        assert!(window.is_resizable());
        assert!(
            !window.is_modal(),
            "Properties must be non-modal so the parent window remains draggable"
        );
        assert!(window.transient_for().is_some());
    }

    #[gtk::test]
    fn protected_location_disables_name_editing_in_properties() {
        let entry = entry_for(Path::new("/"));
        let parent = gtk::Window::new();
        PropertiesDialog::open(&parent, &entry, |_| {});
        let window = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|candidate| candidate.title().as_deref() == Some("/ Properties"))
            .expect("root properties dialog");

        fn find_entry(widget: &gtk::Widget) -> Option<GtkEntry> {
            if let Ok(entry) = widget.clone().downcast::<GtkEntry>() {
                return Some(entry);
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if let Some(found) = find_entry(&current) {
                    return Some(found);
                }
                child = current.next_sibling();
            }
            None
        }

        fn has_caption(widget: &gtk::Widget, needle: &str) -> bool {
            if let Ok(label) = widget.clone().downcast::<Label>()
                && label.text().as_str() == needle
            {
                return true;
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                if has_caption(&current, needle) {
                    return true;
                }
                child = current.next_sibling();
            }
            false
        }

        let root: gtk::Widget = window.upcast();
        let name_entry = find_entry(&root).expect("name entry exists");
        assert!(!name_entry.is_editable());
        assert!(name_entry.has_css_class("tupai-readonly"));
        assert!(has_caption(
            &root,
            "Protected location — path cannot be changed"
        ));
    }

    #[test]
    fn staged_edits_report_dirtiness_against_the_baseline() {
        let entry = Entry::new(
            "report.txt".to_string(),
            PathBuf::from("/tmp/report.txt"),
            crate::Kind::File,
            0,
            0,
            false,
        );
        let mut saved = Staged::baseline(&entry);
        saved.permissions = Permissions::from_mode(0o644);
        let mut staged = saved.clone();

        assert!(!staged.is_dirty(&saved), "an untouched dialog is clean");

        staged.name = "renamed.txt".to_string();
        assert!(staged.name_changed(&saved));
        assert!(staged.is_dirty(&saved), "a typed name is a pending edit");

        // A blank name is not a rename, so it must not offer Apply.
        staged.name = "   ".to_string();
        assert!(!staged.name_changed(&saved));
        assert!(!staged.is_dirty(&saved));

        // Whitespace around a real change is insignificant.
        staged.name = " renamed.txt ".to_string();
        assert!(staged.name_changed(&saved));

        staged.name = saved.name.clone();
        staged.permissions.owner_write = !saved.permissions.owner_write;
        assert!(staged.permissions_changed(&saved));
        assert!(
            staged.is_dirty(&saved),
            "a permission bit is a pending edit"
        );

        // Round-tripping a bit back to its baseline clears the dirtiness.
        staged.permissions = saved.permissions;
        assert!(!staged.is_dirty(&saved));
    }

    #[test]
    fn staged_executable_switch_only_touches_the_owner_bit() {
        let baseline = Permissions::from_mode(0o644);
        let executable = baseline.with_executable(true);
        assert_eq!(executable.to_mode(), 0o744);
        assert!(executable.is_executable());
        assert!(!executable.other_execute);
        assert_eq!(executable.with_executable(false).to_mode(), 0o644);
    }
}
