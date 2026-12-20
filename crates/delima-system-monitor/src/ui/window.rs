//! The System Monitor window: header controls, tabs and telemetry timer.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use tupai::{TupaiDialog, TupaiWindow, ThemeManager};
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DropDown, Label, Orientation, PolicyType, ScrolledWindow, Stack,
    ToggleButton,
};

use crate::procfs::{ProcessInfo, ProcessState, Signal, read_process_details, send_signal};
use crate::telemetry::{Collector, Snapshot, format_bytes};
use crate::ui::filesystems::FilesystemsView;
use crate::ui::processes::{ProcessAction, ProcessView};
use crate::ui::resources::ResourcesView;

fn copy_to_clipboard(text: &str) {
    if let Some(display) = gtk::gdk::Display::default() {
        display.clipboard().set_text(text);
    }
}

fn detail_row(caption: &str, value: &str) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 12);
    row.add_css_class("sysmon-detail-row");
    let key = Label::new(Some(caption));
    key.add_css_class("tupai-caption");
    key.add_css_class("sysmon-detail-key");
    key.set_width_chars(17);
    key.set_xalign(0.0);
    key.set_valign(Align::Start);
    let value = Label::new(Some(value));
    value.add_css_class("sysmon-detail-value");
    value.set_hexpand(true);
    value.set_xalign(0.0);
    value.set_wrap(true);
    value.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    value.set_selectable(true);
    row.append(&key);
    row.append(&value);
    row
}

/// Top-level tabs in the main stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewTab {
    Resources,
    Processes,
    Filesystems,
}

impl ViewTab {
    fn stack_name(self) -> &'static str {
        match self {
            Self::Resources => "resources",
            Self::Processes => "processes",
            Self::Filesystems => "filesystems",
        }
    }

    fn button_index(self) -> usize {
        match self {
            Self::Resources => 0,
            Self::Processes => 1,
            Self::Filesystems => 2,
        }
    }
}

/// The main application window.
pub struct SysmonWindow {
    window: TupaiWindow,
    resources: ResourcesView,
    processes: ProcessView,
    filesystems: FilesystemsView,
    stack: Stack,
    view_buttons: [ToggleButton; 3],
    collector: RefCell<Collector>,
    timer: RefCell<Option<glib::SourceId>>,
    interval_secs: Cell<u64>,
}

impl SysmonWindow {
    /// Builds the window and starts the refresh timer.
    pub fn new(application: &gtk::Application, theme: &ThemeManager) -> Rc<Self> {
        let window = TupaiWindow::new(application, crate::APP_NAME);
        window.window().set_icon_name(Some(crate::APP_ICON));
        window.window().set_default_size(1000, 680);
        window.window().set_size_request(720, 480);
        window.window().add_css_class("sysmon-window");
        window.set_header_title_visible(false);
        window.content().set_spacing(0);

        // View switcher in the header start slot.
        let switcher = GtkBox::new(Orientation::Horizontal, 0);
        switcher.add_css_class("sysmon-switcher");
        switcher.set_valign(Align::Center);
        let resources_button = ToggleButton::with_label("Resources");
        let processes_button = ToggleButton::with_label("Processes");
        let filesystems_button = ToggleButton::with_label("Filesystems");
        processes_button.set_group(Some(&resources_button));
        filesystems_button.set_group(Some(&resources_button));
        resources_button.set_active(true);
        for button in [&resources_button, &processes_button, &filesystems_button] {
            button.add_css_class("sysmon-view-button");
            switcher.append(button);
        }
        window.header().pack_start(&switcher);

        // Refresh interval control in the header end slot.
        let interval_label = Label::new(Some("Refresh"));
        interval_label.add_css_class("sysmon-header-label");
        let interval = DropDown::from_strings(&["1s", "2s", "5s", "Pause"]);
        interval.set_selected(0);
        interval.add_css_class("sysmon-interval");
        interval.set_valign(Align::Center);
        interval.set_tooltip_text(Some("Refresh interval"));
        let interval_box = GtkBox::new(Orientation::Horizontal, 6);
        interval_box.set_valign(Align::Center);
        interval_box.append(&interval_label);
        interval_box.append(&interval);
        window.header().pack_end(&interval_box);

        // Tab stack.
        let stack = Stack::new();
        stack.set_vexpand(true);
        stack.set_hexpand(true);

        let resources = ResourcesView::new();
        resources.widget().set_margin_top(12);
        resources.widget().set_margin_bottom(12);
        resources.widget().set_margin_start(12);
        resources.widget().set_margin_end(12);
        let resources_scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .hexpand(true)
            .child(resources.widget())
            .build();

        let processes = ProcessView::new();
        let filesystems = FilesystemsView::new();
        stack.add_named(&resources_scroller, Some("resources"));
        stack.add_named(processes.widget(), Some("processes"));
        stack.add_named(filesystems.widget(), Some("filesystems"));
        stack.set_visible_child_name("resources");
        window.content().append(&stack);

        let view_buttons = [resources_button, processes_button, filesystems_button];
        let this = Rc::new(Self {
            window,
            resources,
            processes,
            filesystems,
            stack,
            view_buttons,
            collector: RefCell::new(Collector::new("/")),
            timer: RefCell::new(None),
            interval_secs: Cell::new(1),
        });

        for (index, button) in this.view_buttons.iter().enumerate() {
            let weak = Rc::downgrade(&this);
            let tab = match index {
                0 => ViewTab::Resources,
                1 => ViewTab::Processes,
                _ => ViewTab::Filesystems,
            };
            button.connect_toggled(move |button| {
                if !button.is_active() {
                    return;
                }
                if let Some(window) = weak.upgrade() {
                    window.stack.set_visible_child_name(tab.stack_name());
                }
            });
        }

        {
            let weak = Rc::downgrade(&this);
            interval.connect_selected_notify(move |dropdown| {
                if let Some(window) = weak.upgrade() {
                    let seconds = match dropdown.selected() {
                        0 => 1,
                        1 => 2,
                        2 => 5,
                        _ => 0,
                    };
                    window.set_interval(seconds);
                }
            });
        }

        {
            let weak = Rc::downgrade(&this);
            this.processes
                .connect_action_handler(move |action, process| {
                    if let Some(window) = weak.upgrade() {
                        window.handle_process_action(action, &process);
                    }
                });
        }

        // Theme changes repaint custom Cairo widgets.
        {
            let weak = Rc::downgrade(&this);
            theme.connect_changed(move |_| {
                if let Some(window) = weak.upgrade() {
                    window.resources.redraw();
                }
            });
        }
        {
            let weak = Rc::downgrade(&this);
            theme.connect_appearance_changed(move || {
                if let Some(window) = weak.upgrade() {
                    window.resources.redraw();
                }
            });
        }

        this.refresh_now();
        this.schedule_next();
        this
    }

    /// The underlying Tupai window.
    pub fn tupai_window(&self) -> &TupaiWindow {
        &self.window
    }

    /// Shows the window.
    pub fn present(&self) {
        self.window.present();
    }

    /// Switches to a tab and syncs its toggle button.
    pub fn show_tab(&self, tab: ViewTab) {
        self.view_buttons[tab.button_index()].set_active(true);
        self.stack.set_visible_child_name(tab.stack_name());
    }

    /// Applies one snapshot to every tab.
    pub fn apply_snapshot(&self, snapshot: &Snapshot) {
        self.resources.apply(snapshot);
        self.processes.apply(snapshot);
        self.filesystems.apply(snapshot);
    }

    /// Collects and applies a fresh live snapshot immediately.
    pub fn refresh_now(&self) {
        let snapshot = self.collector.borrow_mut().sample();
        self.apply_snapshot(&snapshot);
    }

    fn stop_timer(&self) {
        if let Some(source) = self.timer.borrow_mut().take() {
            source.remove();
        }
    }

    fn set_interval(self: &Rc<Self>, seconds: u64) {
        self.interval_secs.set(seconds);
        self.stop_timer();
        if seconds > 0 {
            self.schedule_next();
        }
    }

    fn schedule_next(self: &Rc<Self>) {
        self.stop_timer();
        let seconds = self.interval_secs.get();
        if seconds == 0 {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(Duration::from_secs(seconds), move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            *window.timer.borrow_mut() = None;
            window.refresh_now();
            window.schedule_next();
        });
        *self.timer.borrow_mut() = Some(source);
    }

    fn handle_process_action(&self, action: ProcessAction, process: &ProcessInfo) {
        match action {
            ProcessAction::Details => self.show_process_details(process),
            ProcessAction::CopyPid => copy_to_clipboard(&process.pid.to_string()),
            ProcessAction::CopyCommand => copy_to_clipboard(&process.command),
            ProcessAction::End => {
                let _ = send_signal(process.pid, Signal::Term);
            }
            ProcessAction::ForceKill => self.confirm_force_kill(process),
            ProcessAction::TogglePause => {
                let signal = if process.state == ProcessState::Stopped {
                    Signal::Cont
                } else {
                    Signal::Stop
                };
                let _ = send_signal(process.pid, signal);
            }
        }
    }

    fn show_process_details(&self, process: &ProcessInfo) {
        let details = read_process_details(Path::new("/proc"), process.pid);
        let title = format!("{} — Details", process.name);
        let dialog = TupaiDialog::new(Some(self.window.window()), &title, 640, 480);
        dialog.set_min_size(500, 360);

        let body = GtkBox::new(Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(14);
        body.set_margin_end(14);

        let heading = Label::new(Some(&format!("{} · PID {}", process.name, process.pid)));
        heading.add_css_class("tupai-card-title");
        heading.set_halign(Align::Start);
        body.append(&heading);

        let cmdline = details
            .as_ref()
            .map(|details| {
                if details.cmdline.is_empty() {
                    format!("[{}]", details.name)
                } else {
                    details.cmdline.clone()
                }
            })
            .unwrap_or_else(|| process.command.clone());
        body.append(&detail_row("Command line", &cmdline));

        let exe = details
            .as_ref()
            .and_then(|details| details.exe.as_ref())
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "Unavailable".to_string());
        body.append(&detail_row("Executable", &exe));

        let cwd = details
            .as_ref()
            .and_then(|details| details.cwd.as_ref())
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "Unavailable".to_string());
        body.append(&detail_row("Working directory", &cwd));

        let ppid = details
            .as_ref()
            .map(|details| details.ppid.to_string())
            .unwrap_or_else(|| "Unavailable".to_string());
        body.append(&detail_row("Parent PID", &ppid));

        let uid = details
            .as_ref()
            .map(|details| details.uid)
            .unwrap_or(process.uid);
        body.append(&detail_row(
            "User",
            &format!("{} (uid {uid})", process.user),
        ));

        let threads = details
            .as_ref()
            .map(|details| details.threads)
            .unwrap_or(process.threads);
        body.append(&detail_row("Threads", &threads.to_string()));

        let nice = details
            .as_ref()
            .map(|details| details.nice.to_string())
            .unwrap_or_else(|| "Unavailable".to_string());
        body.append(&detail_row("Nice", &nice));

        let resident = details
            .as_ref()
            .map(|details| details.vm_rss_bytes)
            .filter(|bytes| *bytes > 0)
            .unwrap_or(process.memory_bytes);
        body.append(&detail_row("Resident memory", &format_bytes(resident)));

        let shared = details
            .as_ref()
            .map(|details| format_bytes(details.rss_shmem_bytes))
            .unwrap_or_else(|| "Unavailable".to_string());
        body.append(&detail_row("Shared memory", &shared));

        let file_backed = details
            .as_ref()
            .map(|details| format_bytes(details.rss_file_bytes))
            .unwrap_or_else(|| "Unavailable".to_string());
        body.append(&detail_row("File-backed memory", &file_backed));

        let scroller = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .vexpand(true)
            .hexpand(true)
            .child(&body)
            .build();
        dialog.content().append(&scroller);

        let close = Button::with_label("Close");
        close.add_css_class("tupai-secondary");
        {
            let dialog = dialog.clone();
            close.connect_clicked(move |_| dialog.close());
        }
        dialog.add_action(&close);
        dialog.present();
    }

    fn confirm_force_kill(&self, process: &ProcessInfo) {
        let dialog = TupaiDialog::new(Some(self.window.window()), "Force Kill Process", 410, 190);
        dialog.set_min_size(360, 170);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 10);
        body.set_margin_top(10);
        body.set_margin_bottom(10);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let message = Label::new(Some(&format!(
            "Force kill {} (PID {}) with SIGKILL?\nUnsaved work in this process will be lost.",
            process.name, process.pid
        )));
        message.set_wrap(true);
        message.set_xalign(0.0);
        message.set_halign(Align::Start);
        body.append(&message);
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let kill = Button::with_label("Force Kill");
        kill.add_css_class("tupai-destructive");

        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        {
            let dialog = dialog.clone();
            let pid = process.pid;
            kill.connect_clicked(move |_| {
                dialog.close();
                let _ = send_signal(pid, Signal::Kill);
            });
        }

        dialog.add_action(&cancel);
        dialog.add_action(&kill);
        dialog.present();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::procfs::ProcessState;
    use crate::sysfs::{Temperature, ThermalKind};
    use crate::telemetry::{
        CpuSnapshot, DiskSnapshot, FilesystemSnapshot, GpuSnapshot, MemorySnapshot, NetworkSnapshot,
    };

    fn sample_process(pid: u32, name: &str, cpu: f64, memory: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            name: name.to_string(),
            command: format!("/usr/bin/{name} --flag"),
            user: "tester".to_string(),
            uid: crate::procfs::current_uid().unwrap_or(1000),
            cpu_percent: cpu,
            memory_bytes: memory,
            state: ProcessState::Sleeping,
            threads: 2,
        }
    }

    fn sample_snapshot(with_optional: bool) -> Snapshot {
        Snapshot {
            cpu: CpuSnapshot {
                usage_percent: 37.5,
                per_core: vec![25.0, 50.0, 12.5, 62.5],
                model: "AMD Ryzen Test CPU".to_string(),
                logical_cores: 4,
                clock_mhz: Some(3200.0),
                load: [0.42, 0.31, 0.25],
                uptime_secs: 90_061.0,
                temperature_c: with_optional.then_some(52.0),
            },
            memory: MemorySnapshot {
                total: 16 * 1024 * 1024 * 1024,
                used: 6 * 1024 * 1024 * 1024,
                available: 10 * 1024 * 1024 * 1024,
                cached_buffers: 2 * 1024 * 1024 * 1024,
                swap_total: 4 * 1024 * 1024 * 1024,
                swap_used: 512 * 1024 * 1024,
            },
            network: NetworkSnapshot {
                rx_per_sec: 2048.0,
                tx_per_sec: 1024.0,
                total_rx: 100_000,
                total_tx: 50_000,
            },
            disk: DiskSnapshot {
                read_per_sec: 4096.0,
                write_per_sec: 8192.0,
                total_read: 1_000_000,
                total_write: 2_000_000,
            },
            gpu: with_optional.then(|| GpuSnapshot {
                name: "amdgpu (1002:1638)".to_string(),
                driver: "amdgpu".to_string(),
                busy_percent: Some(18.0),
                vram_used: Some(1024 * 1024 * 1024),
                vram_total: Some(8 * 1024 * 1024 * 1024),
                temperature_c: Some(56.0),
            }),
            temperatures: if with_optional {
                vec![Temperature {
                    source: "coretemp".to_string(),
                    label: "Package id 0".to_string(),
                    celsius: 52.0,
                    kind: ThermalKind::Cpu,
                }]
            } else {
                Vec::new()
            },
            processes: vec![
                sample_process(100, "Web Content", 12.5, 200 * 1024 * 1024),
                sample_process(200, "osu! (1)", 40.0, 900 * 1024 * 1024),
            ],
            filesystems: vec![FilesystemSnapshot {
                device: "/dev/nvme0n1p2".to_string(),
                mount_point: PathBuf::from("/"),
                filesystem: "ext4".to_string(),
                total: 500 * 1024 * 1024 * 1024,
                used: 200 * 1024 * 1024 * 1024,
                free: 300 * 1024 * 1024 * 1024,
            }],
        }
    }

    fn theme_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "delima-sysmon-{tag}-{}-{nanos}.conf",
            std::process::id()
        ))
    }

    fn build_window(tag: &str) -> (Rc<SysmonWindow>, PathBuf) {
        crate::ui::install_style();
        let path = theme_path(tag);
        let theme = ThemeManager::install_with_path(path.clone());
        let app = gtk::Application::new(None::<&str>, gtk::gio::ApplicationFlags::NON_UNIQUE);
        let slot: Rc<RefCell<Option<Rc<SysmonWindow>>>> = Rc::new(RefCell::new(None));
        let slot_for_activate = Rc::clone(&slot);
        let theme_for_activate = theme.clone();
        app.connect_activate(move |app| {
            let window = SysmonWindow::new(app, &theme_for_activate);
            *slot_for_activate.borrow_mut() = Some(window);
            app.quit();
        });
        app.run_with_args(&["delima-system-monitor-test"]);
        let window = slot
            .borrow()
            .clone()
            .expect("activation must create the window");
        (window, path)
    }

    #[gtk::test]
    fn window_builds_and_feeds_all_three_tabs() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let (window, path) = build_window("ui");

        let snapshot = sample_snapshot(true);
        window.show_tab(ViewTab::Resources);
        window.apply_snapshot(&snapshot);
        window.show_tab(ViewTab::Processes);
        window.apply_snapshot(&snapshot);
        assert_eq!(window.processes.visible_pids(), vec![200, 100]);
        assert!(window.processes.select_pid(100));
        assert_eq!(window.processes.selected_pid(), Some(100));
        window.processes.type_query("osu");
        assert_eq!(window.processes.visible_pids(), vec![200]);
        window.processes.type_query("");
        window
            .processes
            .set_sort(crate::procfs::ProcessSortKey::Pid);
        assert_eq!(window.processes.visible_pids(), vec![100, 200]);

        window.show_tab(ViewTab::Filesystems);
        window.apply_snapshot(&snapshot);

        // A machine without GPU/thermal telemetry still updates cleanly.
        let minimal = sample_snapshot(false);
        for tab in [ViewTab::Resources, ViewTab::Processes, ViewTab::Filesystems] {
            window.show_tab(tab);
            window.apply_snapshot(&minimal);
        }

        assert!(
            window
                .tupai_window()
                .window()
                .has_css_class("sysmon-window")
        );
        let _ = std::fs::remove_file(path);
    }

    #[gtk::test]
    fn empty_snapshot_does_not_panic() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let (window, path) = build_window("empty-ui");
        let empty = Snapshot::default();
        for tab in [ViewTab::Resources, ViewTab::Processes, ViewTab::Filesystems] {
            window.show_tab(tab);
            window.apply_snapshot(&empty);
        }
        assert!(window.processes.visible_pids().is_empty());
        let _ = std::fs::remove_file(path);
    }
}
