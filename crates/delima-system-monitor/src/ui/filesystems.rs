//! Filesystems tab: mounted storage volumes with usage bars.

use std::path::Path;
use std::process::{Command, Stdio};

use tupai::TupaiCard;
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Label, Orientation, PolicyType, ProgressBar, ScrolledWindow};

use crate::telemetry::{Snapshot, format_bytes};

fn open_mount_point(path: &Path) {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let launched = Command::new("delima-files")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !launched {
            let _ = Command::new("xdg-open")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    });
}

/// The mounted-filesystems list.
#[derive(Clone)]
pub struct FilesystemsView {
    scroller: ScrolledWindow,
    list: GtkBox,
}

impl FilesystemsView {
    pub fn new() -> Self {
        let list = GtkBox::new(Orientation::Vertical, 10);
        list.add_css_class("sysmon-filesystems");
        list.set_margin_top(12);
        list.set_margin_bottom(12);
        list.set_margin_start(12);
        list.set_margin_end(12);
        let scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .hexpand(true)
            .child(&list)
            .build();
        Self { scroller, list }
    }

    pub fn widget(&self) -> &ScrolledWindow {
        &self.scroller
    }

    /// Rebuilds the volume cards from one telemetry frame.
    pub fn apply(&self, snapshot: &Snapshot) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        if snapshot.filesystems.is_empty() {
            let empty = Label::new(Some("No mounted filesystems detected."));
            empty.add_css_class("tupai-caption");
            empty.set_halign(Align::Start);
            empty.set_margin_top(8);
            empty.set_margin_start(4);
            self.list.append(&empty);
            return;
        }
        for filesystem in &snapshot.filesystems {
            let card = TupaiCard::new();
            card.widget().add_css_class("sysmon-card");

            let mount = filesystem.mount_point.display().to_string();
            let title = Label::new(Some(&mount));
            title.add_css_class("tupai-card-title");
            title.set_hexpand(true);
            title.set_halign(Align::Start);
            title.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let percent = Label::new(Some(&format!("{:.1}%", filesystem.usage_percent())));
            percent.add_css_class("sysmon-fs-percent");
            percent.set_halign(Align::End);
            let open = gtk::Button::new();
            let open_content = GtkBox::new(Orientation::Horizontal, 4);
            open_content.append(&gtk::Image::from_icon_name("folder-open-symbolic"));
            open_content.append(&Label::new(Some("Open")));
            open.set_child(Some(&open_content));
            open.add_css_class("tupai-flat");
            open.add_css_class("sysmon-fs-open");
            open.set_tooltip_text(Some("Open in Files"));
            open.update_property(&[gtk::accessible::Property::Label("Open in Files")]);
            open.set_valign(Align::Center);
            let mount_path = filesystem.mount_point.clone();
            open.connect_clicked(move |_| open_mount_point(&mount_path));
            let header = GtkBox::new(Orientation::Horizontal, 8);
            header.append(&title);
            header.append(&percent);
            header.append(&open);
            card.add(&header);

            let device = Label::new(Some(&format!(
                "{} · {}",
                filesystem.device, filesystem.filesystem
            )));
            device.add_css_class("tupai-caption");
            device.set_halign(Align::Start);
            device.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            card.add(&device);

            let bar = ProgressBar::new();
            bar.set_show_text(false);
            bar.set_fraction(filesystem.usage_percent() / 100.0);
            bar.add_css_class("sysmon-fs-bar");
            card.add(&bar);

            let details = Label::new(Some(&format!(
                "{} of {} used · {} free",
                format_bytes(filesystem.used),
                format_bytes(filesystem.total),
                format_bytes(filesystem.free)
            )));
            details.add_css_class("tupai-caption");
            details.set_halign(Align::Start);
            card.add(&details);

            self.list.append(card.widget());
        }
    }
}

impl Default for FilesystemsView {
    fn default() -> Self {
        Self::new()
    }
}
