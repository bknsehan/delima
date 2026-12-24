//! DELIMA shell — Phase 2 preview.
//!
//! Default mode is a regular GTK window (Preview Mode) hosting the complete
//! shell UI. The `layer-shell` feature adds a native wlr-layer-shell mount when
//! the system library is available.

use gtk::gio::prelude::ApplicationExtManual;

mod alt_tab;
mod app_editor;
mod calc_eval;
mod clipboard;
mod desktop_apps;
mod desktop_icons;
mod drawer;
#[cfg(test)]
mod gtk_test_lock;
mod island;
pub(crate) use delima_shell::launch_placeholder;
#[cfg(feature = "layer-shell")]
mod keymapper_overlay;
mod launcher;
mod launcher_store;
#[cfg(feature = "layer-shell")]
mod layer_mount;
mod notifications;
mod osk;
mod panel;
mod pin_state;
mod resources;
mod session_bar;
mod settings_launch;
mod shell_config;
mod shell_ipc;
mod shell_state;
mod shell_ui;
mod shell_view;
mod side_panel;
mod taskbar;
mod tray_popover;
mod workspaces;

// Shared with the standalone `delima-capture` binary through the library.
pub(crate) use delima_shell::{backends, layer_preload, quick_state, recorder, screenshot};

use std::cell::Cell;
use std::rc::Rc;

use tupai::TupaiApplication;

/// The compositor ⇄ shell protocol, shared with `delima-compositor`.
pub(crate) use delima_ipc as ipc;

const APP_ID: &str = "io.delima.DelimaShell";

/// Command line, parsed without extra dependencies.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    wallpaper: Option<std::path::PathBuf>,
    /// Requested native layer-shell mounting.
    layer_shell: bool,
    /// Print usage and exit.
    help: bool,
}

impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--wallpaper" => options.wallpaper = args.next().map(Into::into),
                "--layer-shell" => options.layer_shell = true,
                "--help" | "-h" => options.help = true,
                other if other.starts_with("--wallpaper=") => {
                    options.wallpaper = Some(other["--wallpaper=".len()..].into());
                }
                _ => {}
            }
        }
        options
    }
}

fn usage() -> &'static str {
    "\
DELIMA shell (preview)

USAGE:
    delima-shell [OPTIONS]

OPTIONS:
    --wallpaper <PATH>   Use an image as the desktop backdrop
    --layer-shell        Mount as wlr-layer-shell surfaces (needs the
                         gtk4-layer-shell library and the `layer-shell` feature)
    -h, --help           Show this help
"
}

fn main() -> gtk::glib::ExitCode {
    let options = Options::parse(std::env::args().skip(1));
    if options.help {
        print!("{}", usage());
        return gtk::glib::ExitCode::SUCCESS;
    }

    // Must run before GTK initializes: the layer-shell shim has to precede
    // `libwayland-client` in the loaded object order.
    #[cfg(feature = "layer-shell")]
    layer_preload::ensure_preloaded(options.layer_shell);

    let app = TupaiApplication::new(APP_ID);
    install_shell_css();

    let layer_shell = options.layer_shell;
    app.connect_activate(move |gtk_app, theme| {
        let apps = desktop_apps::load_apps();
        let wallpaper = options.wallpaper.clone().filter(|path| path.is_file());
        let view =
            shell_view::ShellView::new_with_mode(apps, theme.clone(), wallpaper, layer_shell);
        // The compositor drives the drawer and workspaces when it is running.
        // Serve `org.freedesktop.Notifications` so incoming notifications reach
        // the desktop's own feed. Never fatal: a nested session keeps the host
        // daemon, and the harnesses stay out of the way entirely.
        view.start_notification_server();
        // A nested session usually finds the host daemon already holding the
        // name; the object still answers on this connection's unique name, so
        // the status line reports both facts instead of failing.
        eprintln!(
            "delima-shell: org.freedesktop.Notifications {}",
            view.notification_server_status()
        );
        start_ipc_bridge(&view);
        view.start_recorder_listener();
        mount(gtk_app, &view, layer_shell);
    });
    // Hand GTK only the program name: our parser owns the CLI, otherwise
    // GApplication rejects `--wallpaper`/`--layer-shell` before activation.
    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "delima-shell".into());
    app.application().run_with_args(&[program])
}

fn install_shell_css() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("shell.css"));
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        // Above tupai's provider, and above USER priority (800), where
        // `~/.config/gtk-4.0/gtk.css` lands: the shell's layer surfaces must
        // stay transparent no matter what the external-app stylesheet says.
        gtk::STYLE_PROVIDER_PRIORITY_USER + 11,
    );
}

/// Coalesces socket wakeups into a single pending UI idle callback.
///
/// `GSocketSource` invokes its Rust closure from a C callback where panicking
/// or re-entering GTK widget work is unsafe. The socket side only flips this
/// guard and schedules an idle; repeated wakeups while an idle is already
/// queued are dropped until the idle clears the guard and drains.
#[derive(Default)]
struct DrainCoalescer {
    scheduled: Cell<bool>,
}

impl DrainCoalescer {
    /// Records a wakeup, returning `true` when the caller must queue the idle.
    fn request(&self) -> bool {
        !self.scheduled.replace(true)
    }

    /// Clears the guard before the drain runs so a wakeup arriving during the
    /// drain still schedules another idle turn.
    fn run(&self) {
        self.scheduled.set(false);
    }
}

/// Applies one gamepad command to the shell view.
///
/// Returns `false` for every other command so the IPC loop falls through to
/// its full match without duplicating the arms here.
fn apply_gamepad_command(view: &shell_view::ShellView, command: &ipc::Command) -> bool {
    match command {
        ipc::Command::GamepadPrompt => {
            view.handle_gamepad_prompt();
            true
        }
        ipc::Command::GamepadMode(mode) => {
            view.handle_gamepad_mode(*mode);
            true
        }
        _ => false,
    }
}

/// Bridges the compositor IPC seam into the shell UI.
///
/// The view owns a shared [`shell_ipc::Bridge`] (so taskbar clicks can send
/// requests), and this poller keeps the UI in step with what the compositor
/// reports: the window list and the workspace set.
fn start_ipc_bridge(view: &Rc<shell_view::ShellView>) {
    let bridge = view.bridge().clone();
    if !bridge.connected() {
        eprintln!("delima-shell: compositor IPC unavailable; running standalone");
        return;
    }
    // Ask for the initial snapshot so the taskbar and workspaces start in sync.
    bridge.send(ipc::Command::RequestState);
    bridge.send(ipc::Command::RequestWindows);
    // `SetClipboard` is shell -> compositor only; the compositor never answers
    // with `ClipboardCopied` for a replay, so there is no echo to filter here.

    let view = view.clone();
    // A window-list snapshot arrives as a frame; collect it before applying so
    // a half-received list never flickers into the taskbar.
    let queued_commands: Rc<std::cell::RefCell<std::collections::VecDeque<ipc::Command>>> =
        Rc::new(std::cell::RefCell::new(std::collections::VecDeque::new()));
    let drain_ipc = {
        let bridge = bridge.clone();
        let view = view.clone();
        let queued_commands = queued_commands.clone();
        let pending: Rc<std::cell::RefCell<Vec<taskbar::RunningWindow>>> =
            Rc::new(std::cell::RefCell::new(Vec::new()));
        Rc::new(move || {
            let mut commands: Vec<ipc::Command> = {
                let mut queued = queued_commands.borrow_mut();
                queued.drain(..).collect()
            };
            commands.extend(bridge.poll());
            let mut windows_ready = false;
            for command in commands {
                if apply_gamepad_command(&view, &command) {
                    continue;
                }
                match command {
                    #[cfg(feature = "layer-shell")]
                    event @ (ipc::Command::WaydroidFocusChanged { .. }
                    | ipc::Command::WaydroidKeymapperState { .. }
                    | ipc::Command::WaydroidPixelSampled { .. }) => view.waydroid_event(event),
                    ipc::Command::ToggleDrawer => view.toggle_drawer(),
                    ipc::Command::ToggleClipboard => view.toggle_clipboard(),
                    ipc::Command::ClipboardCopied(text) => view.record_clipboard(&text),
                    ipc::Command::OpenDrawer => view.open_drawer(),
                    ipc::Command::CloseDrawer => {
                        view.apply(crate::shell_state::ShellEvent::CloseDrawer)
                    }
                    ipc::Command::ToggleWorkspaceOverview => {
                        view.apply(crate::shell_state::ShellEvent::ToggleWorkspaceOverview)
                    }
                    ipc::Command::CloseWorkspaceOverview => {
                        view.apply(crate::shell_state::ShellEvent::CloseWorkspaceOverview)
                    }
                    ipc::Command::FullscreenEdgeLockChanged { locked } => {
                        view.apply(crate::shell_state::ShellEvent::FullscreenEdgeLock(locked))
                    }
                    ipc::Command::IslandEdgeHover(hovered) => {
                        view.apply(crate::shell_state::ShellEvent::IslandEdgeHover(hovered))
                    }
                    ipc::Command::X11Display(display) => {
                        delima_ipc::launch::set_x11_display(Some(display));
                    }
                    ipc::Command::CloseQuick => {
                        view.apply(crate::shell_state::ShellEvent::CloseQuick)
                    }
                    ipc::Command::CloseSidePanel => {
                        view.apply(crate::shell_state::ShellEvent::CloseSidePanel)
                    }
                    ipc::Command::SetFullscreen(fullscreen) => view.set_fullscreen(fullscreen),
                    ipc::Command::Workspace(workspace) => view.set_workspace(workspace),
                    ipc::Command::WorkspaceCount(count) => view.set_workspace_count(count),
                    ipc::Command::CameraPos {
                        pos_permille,
                        active,
                        count,
                    } => view.set_camera_pos(pos_permille, active, count),
                    ipc::Command::KeyboardLayout {
                        active,
                        count,
                        code,
                        name,
                    } => view.set_keyboard_layout(active, count, &code, &name),
                    ipc::Command::State { workspace } => view.set_workspace(workspace),
                    ipc::Command::WindowsBegin => {
                        pending.borrow_mut().clear();
                    }
                    ipc::Command::Window(record) => {
                        let window = taskbar::RunningWindow {
                            id: record.id,
                            app_id: record.app_id,
                            title: record.title,
                            workspace: record.workspace,
                            focused: record.focused,
                            minimized: record.minimized,
                            visible: record.visible,
                            geometry: record.geometry,
                            parent_id: record.parent_id,
                            skip_taskbar: record.skip_taskbar,
                        };
                        pending.borrow_mut().push(window);
                    }
                    ipc::Command::WindowsEnd { .. } => windows_ready = true,
                    // Only a resolved `Launch` reaches us: `LaunchOrFocus` is a
                    // request we send, and the compositor answers with either a
                    // focus change or this command. The compositor has already
                    // decided that no window of this app exists, so start it —
                    // sending `LaunchOrFocus` again here would loop forever.
                    ipc::Command::Launch(app_id) => view.launch_app_exec(&app_id),
                    ipc::Command::LaunchMapped { token, x, y, w, h } => {
                        view.launch_mapped(token, x, y, w, h)
                    }
                    ipc::Command::LaunchCancelled { token } => view.launch_cancelled(token),
                    ipc::Command::WindowThumbnail {
                        id,
                        generation,
                        width,
                        height,
                        path,
                    } => view.set_thumbnail(id, generation, width, height, path),
                    ipc::Command::ThumbnailRemoved(id) => view.remove_thumbnail(id),
                    ipc::Command::ScreenshotCaptured {
                        width,
                        height,
                        path,
                        region,
                    } => view.handle_screenshot_captured(width, height, path, region),
                    ipc::Command::AltTabOpen { windows, selected } => {
                        view.alt_tab_open(&windows, selected)
                    }
                    ipc::Command::AltTabCommit | ipc::Command::AltTabCancel => view.alt_tab_hide(),
                    ipc::Command::HardwareAction(action) => view.handle_hardware_action(&action),
                    ipc::Command::RequestLock => {
                        view.run_session_action(crate::session_bar::SessionAction::Lock)
                    }
                    ipc::Command::LockState { locked } => view.handle_lock_state(locked),
                    _ => {}
                }
            }
            if windows_ready {
                let windows = {
                    let mut pending = pending.borrow_mut();
                    std::mem::take(&mut *pending)
                };
                view.set_windows(windows);
            }
        })
    };

    drain_ipc();
    if let Some(fd) = bridge.try_clone_fd()
        && let Ok(socket) = gtk::gio::Socket::from_fd(fd)
    {
        use gtk::gio::prelude::SocketExtManual;
        let ipc_bridge = bridge.clone();
        let scheduler = Rc::new(DrainCoalescer::default());
        let schedule_drain = {
            let drain_ipc = drain_ipc.clone();
            let scheduler = scheduler.clone();
            move || {
                if scheduler.request() {
                    let drain_ipc = drain_ipc.clone();
                    let scheduler = scheduler.clone();
                    gtk::glib::idle_add_local_once(move || {
                        scheduler.run();
                        drain_ipc();
                    });
                }
            }
        };
        let source = socket.create_source(
            gtk::glib::IOCondition::IN
                | gtk::glib::IOCondition::HUP
                | gtk::glib::IOCondition::ERR
                | gtk::glib::IOCondition::NVAL,
            gtk::gio::Cancellable::NONE,
            Some("delima-ipc"),
            gtk::glib::Priority::DEFAULT,
            {
                let ipc_bridge = ipc_bridge.clone();
                let queued_commands = queued_commands.clone();
                move |_, cond| {
                    // Drain raw IPC bytes out of the kernel socket buffer here
                    // (without touching GTK/ShellView) so level-triggered
                    // `IOCondition::IN` clears and never starves the idle
                    // dispatch turn.
                    let polled = ipc_bridge.poll();
                    if !polled.is_empty() {
                        queued_commands.borrow_mut().extend(polled);
                    }
                    schedule_drain();
                    if ipc_bridge.is_disconnected()
                        || cond.intersects(
                            gtk::glib::IOCondition::HUP
                                | gtk::glib::IOCondition::ERR
                                | gtk::glib::IOCondition::NVAL,
                        )
                    {
                        gtk::glib::ControlFlow::Break
                    } else {
                        gtk::glib::ControlFlow::Continue
                    }
                }
            },
        );
        source.attach(None);
    }
}

fn mount(application: &gtk::Application, view: &Rc<shell_view::ShellView>, layer_shell: bool) {
    #[cfg(feature = "layer-shell")]
    if layer_shell {
        // The `zwlr_layer_shell_v1` global is only visible once GDK has
        // processed the display's registry, which can land a frame after
        // activation on a cold start. Retry briefly instead of silently
        // falling back to a floating preview window.
        mount_native_when_supported(application, view, 0, None);
        return;
    }
    #[cfg(not(feature = "layer-shell"))]
    if layer_shell {
        eprintln!("delima-shell: built without the `layer-shell` feature; using preview mode");
    }
    let _ = layer_shell;

    let window = shell_view::mount_preview(application, view);
    window.present();
}

/// Native mount with a bounded wait for the layer-shell global.
///
/// A GApplication quits as soon as it owns no window, so the hold is taken
/// before the first retry is scheduled and released by whichever mount wins.
#[cfg(feature = "layer-shell")]
fn mount_native_when_supported(
    application: &gtk::Application,
    view: &Rc<shell_view::ShellView>,
    attempt: u32,
    hold: Option<gtk::gio::ApplicationHoldGuard>,
) {
    /// Retries before giving up; 20 × 50 ms covers a cold display handshake.
    const MAX_ATTEMPTS: u32 = 20;
    if gtk4_layer_shell::is_supported() {
        // Surfaces: wallpaper, panel, tray popover, side panel, overlay.
        view.mount_native(application);
        drop(hold);
        return;
    }
    if attempt >= MAX_ATTEMPTS {
        eprintln!("delima-shell: compositor lacks wlr-layer-shell; using preview mode");
        shell_view::mount_preview(application, view).present();
        drop(hold);
        return;
    }
    let hold = hold.or_else(|| {
        use gtk::gio::prelude::ApplicationExtManual;
        Some(application.hold())
    });
    let application = application.clone();
    let view = view.clone();
    gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(50), move || {
        mount_native_when_supported(&application, &view, attempt + 1, hold)
    });
}

#[cfg(test)]
mod tests {
    use super::{DrainCoalescer, Options, apply_gamepad_command};

    fn parse(args: &[&str]) -> Options {
        Options::parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn defaults_to_preview() {
        assert_eq!(parse(&[]), Options::default());
        assert!(!parse(&[]).layer_shell);
    }

    #[test]
    fn parses_wallpaper_in_both_forms() {
        assert_eq!(
            parse(&["--wallpaper", "/tmp/a.png"]).wallpaper.as_deref(),
            Some(std::path::Path::new("/tmp/a.png"))
        );
        assert_eq!(
            parse(&["--wallpaper=/tmp/a.png"]).wallpaper.as_deref(),
            Some(std::path::Path::new("/tmp/a.png"))
        );
    }

    #[test]
    fn parses_layer_shell_and_help() {
        assert!(parse(&["--layer-shell"]).layer_shell);
        assert!(parse(&["--help"]).help);
        assert!(parse(&["-h"]).help);
    }

    #[test]
    fn ignores_unknown_arguments() {
        let options = parse(&["--nope", "stray", "--layer-shell"]);
        assert!(options.layer_shell);
        assert!(options.wallpaper.is_none());
    }

    #[test]
    fn drain_requests_coalesce_until_the_idle_guard_is_cleared() {
        let coalescer = DrainCoalescer::default();
        assert!(coalescer.request(), "the first wakeup schedules an idle");
        assert!(
            !coalescer.request(),
            "bursts while the idle is pending stay coalesced"
        );
        assert!(!coalescer.request());

        coalescer.run();
        assert!(
            coalescer.request(),
            "after the idle runs, the next wakeup schedules again"
        );
    }

    #[gtk::test]
    fn gamepad_commands_route_through_the_view() {
        let _gtk = crate::gtk_test_lock::lock();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-main-gamepad-{}-{unique}.conf",
            std::process::id()
        ));
        let theme = tupai::ThemeManager::install_with_path(path.clone());
        let view = crate::shell_view::ShellView::new_with_mode(Vec::new(), theme, None, false);

        assert!(apply_gamepad_command(
            &view,
            &crate::ipc::Command::GamepadPrompt
        ));
        assert!(apply_gamepad_command(
            &view,
            &crate::ipc::Command::GamepadMode(crate::ipc::ControlModeWire::Armed)
        ));
        assert!(!apply_gamepad_command(
            &view,
            &crate::ipc::Command::ToggleDrawer
        ));

        view.shutdown();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn wakeups_during_a_drain_schedule_a_follow_up_idle() {
        let coalescer = DrainCoalescer::default();
        assert!(coalescer.request());
        // The idle clears the guard before running `drain_ipc`; a wakeup that
        // lands while the drain is in progress must not be swallowed.
        coalescer.run();
        assert!(coalescer.request());
        assert!(!coalescer.request());
    }
}
