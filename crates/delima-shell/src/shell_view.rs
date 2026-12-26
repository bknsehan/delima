//! Shell composition: wallpaper, panel, islands, drawer and the preview HUD.
//!
//! [`ShellView`] builds every surface and reacts to [`ShellState`] changes.
//! It has no knowledge of how it is mounted: [`mount_preview`] wraps it in a
//! `TupaiWindow`, while a compositor/layer-shell backend can feed
//! [`ShellView::widget`] into its own surfaces unchanged.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Orientation, Overlay, Revealer, RevealerTransitionType};
use tupai::{ThemeManager, TupaiSwitch};

use crate::alt_tab::{AltTab, filter_panel_visible_ids, resolve_items};
use crate::backends::runtime::Runtime;
use crate::clipboard::ClipboardStore;
use crate::desktop_apps::DesktopApp;
use crate::drawer::Drawer;
use crate::island::{FullscreenIsland, NotificationToast, VolumeOsd};
use crate::launcher_store::{LauncherStore, launcher_config_path};
use crate::notifications::NotificationStore;
use crate::panel::{BottomPanel, Clock};
use crate::pin_state::{self, PinState};
use crate::quick_state::QuickState;
use crate::session_bar::{SessionAction, direct_command};
use crate::shell_config::ShellConfig;
use crate::shell_ipc::Bridge;
use crate::shell_state::{ShellEvent, ShellMode, ShellState, TrayPage};
use crate::side_panel::{SidePanel, TrayAppItem};
use crate::taskbar::{RunningWindow, TaskbarAction, TrayOnlyWindows, WindowFeed};
use crate::tray_popover::TrayPopover;
use crate::workspaces::{WorkspaceActions, WorkspaceOverviewHandle};

use crate::shell_ui::{glass_box, icon_button, label};

use delima_system::sound::{self, SoundEvent};

/// Slide duration shared by panel/island/drawer transitions.
pub const TRANSITION_MS: u32 = 240;

/// Duration of the crisp `Super` overlay animations (fade + sheet reveal).
///
/// Short enough to feel instant, long enough that the collapse to `1x1` is not
/// what the eye sees: the surface only shrinks after these finished.
pub const OVERLAY_ANIM_MS: u32 = 170;

/// One bounded delayed retry when an Overview opening's thumbnails did not all
/// arrive on the first `RequestThumbnails` pass.
pub const OVERVIEW_THUMBNAIL_RETRY_MS: u64 = 350;

/// Fully built shell, mountable in any window/layer.
pub struct ShellView {
    root: Overlay,
    /// True when mounted as native wlr-layer-shell surfaces.
    native: bool,
    state: RefCell<ShellState>,
    clock: Clock,
    drawer: Drawer,
    ws_overview: WorkspaceOverviewHandle,
    panel: BottomPanel,
    island: FullscreenIsland,
    /// On-screen keyboard model and trigger state.
    osk: Rc<RefCell<crate::osk::Osk>>,
    /// On-screen keyboard GTK key grid.
    osk_widget: crate::osk::OskWidget,
    /// Monotonic epoch for the 1-second controller hold timer.
    osk_epoch: std::time::Instant,
    /// Whether the gamepad evdev watcher was installed once.
    osk_watcher_started: Cell<bool>,
    /// Live window snapshot shared by the panel and the workspace overview.
    windows: WindowFeed,
    /// Windows explicitly hidden through their own tray menu. Kept separate
    /// from `minimized` so an ordinary minimize never loses its taskbar slot.
    tray_only: Rc<RefCell<TrayOnlyWindows>>,
    toast: NotificationToast,
    osd: VolumeOsd,
    alt_tab: AltTab,
    /// Local microphone mute state, kept in an `Rc` so a host refresh can
    /// correct it after the hardware key fires.
    mic_muted: Rc<Cell<bool>>,
    tray_popover: TrayPopover,
    side_panel: SidePanel,
    quick_state: QuickState,
    revealers: Revealers,
    fullscreen_switch: TupaiSwitch,
    /// Guards the fullscreen switch while it is updated from code.
    syncing_switch: Rc<Cell<bool>>,
    notifications: NotificationStore,
    /// Clipboard history, fed by the compositor's `ClipboardCopied` reports.
    clipboard_store: Rc<RefCell<ClipboardStore>>,
    pins: PinState,
    /// Every installed desktop entry, so a resolved `Launch` can start an app
    /// the panel never pinned (a binary id such as `delima-settings`).
    apps: Vec<DesktopApp>,
    config: ShellConfig,
    /// Host bridges: audio, Wi-Fi, power, backlight and MPRIS media.
    runtime: Rc<Runtime>,
    /// `org.freedesktop.Notifications` server, when this shell owns it.
    notify_server: RefCell<Option<crate::backends::notify_dbus::Server>>,
    /// Whether the startup cue already played, so a remount cannot repeat it.
    login_cued: Cell<bool>,
    /// Weak self handle for callbacks built before the `Rc` existed.
    ///
    /// Installed once, immediately after construction; a weak reference cannot
    /// keep the view alive, so it never forms an ownership cycle.
    self_weak: RefCell<std::rc::Weak<Self>>,
    /// Pending one-shot Overview thumbnail retry, if any.
    overview_thumbnail_retry: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    /// Bumped on every Overview open/close so stale retry timers become no-ops.
    overview_open_generation: Cell<u64>,
    /// Compositor connection; disconnected in standalone preview mode.
    bridge: Bridge,
    #[cfg(feature = "layer-shell")]
    keymapper: RefCell<Option<Rc<crate::keymapper_overlay::Overlay>>>,
    #[cfg(feature = "layer-shell")]
    pending_waydroid: RefCell<Vec<delima_ipc::Command>>,
    /// Shell-side launch attempt tokens and their timing state.
    launches: RefCell<crate::launch_placeholder::LaunchPlaceholders>,
    /// One-shot timer driving launch timeout/morph-finish cleanup.
    launch_tick: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    theme: ThemeManager,
    placeholder: GtkBox,
    /// Last observed primary setting. Keep a CLI backdrop until this key changes.
    backdrop_mode: RefCell<String>,
    wallpaper_path: RefCell<Option<std::path::PathBuf>>,
    /// Palette inputs that last forced a repaint of every shell surface.
    ///
    /// Glass Opacity drags, wallpaper picks and panel presets reach the same
    /// appearance watcher but change no surface fill, so they must not walk
    /// every mounted surface's widget tree on each slider step.
    palette: Cell<Option<PaletteKey>>,
    background: Overlay,
    icons: Rc<crate::desktop_icons::DesktopIcons>,
    rotation: RefCell<Option<(u32, gtk::glib::SourceId)>>,
    desktop_paused: Cell<bool>,
    /// Native layer-shell windows, when mounted that way.
    #[cfg(feature = "layer-shell")]
    native_windows: RefCell<Option<crate::layer_mount::NativeWindows>>,
    /// Active interactive screenshot region overlay, if any.
    screenshot_overlay: RefCell<Option<Rc<crate::screenshot::ScreenshotOverlay>>>,
    /// Dedicated native layer-shell surface hosting the region picker.
    #[cfg(feature = "layer-shell")]
    screenshot_window: RefCell<Option<gtk::Window>>,
    /// Shared recording owner synchronized with `delima-recorder.sock`.
    recorder: crate::recorder::RecorderHost,
    /// Control-socket listener, started once by the shell entry point.
    recorder_listener: RefCell<Option<crate::recorder::RecorderListener>>,
    /// Periodic UI/status poll for the live REC pills and saved toast.
    recording_tick: RefCell<Option<gtk::glib::SourceId>>,
    /// When the last "brightness unsupported" notice was surfaced.
    brightness_notice_at: Cell<Option<std::time::Instant>>,
    /// Store id of the live brightness-unsupported notification, if any.
    brightness_notice_id: Cell<Option<u64>>,
    /// Whether the previous tick observed an active recording.
    recording_was_active: Cell<bool>,
    /// Whether the next region capture should start a recording.
    recording_overlay_region: Cell<bool>,
    /// Latest compositor `LockState`; true only after a protected frame has
    /// been presented on every output.
    session_locked: Cell<bool>,
    /// A Suspend action is waiting for the compositor to report locked.
    pending_suspend: Cell<bool>,
    /// Last `(overlay, tray, sidepanel)` interactive state sent to the compositor.
    #[cfg(feature = "layer-shell")]
    last_layer_state: Cell<(bool, bool, bool)>,
}

/// Deferred one-shot callback slot (drawer close, settings entry).
type CallbackSlot = Rc<RefCell<Option<Box<dyn Fn()>>>>;
/// Deferred settings entry slot that optionally targets a `--page`.
type TraySettingsSlot = Rc<RefCell<Option<Box<dyn Fn(Option<&str>)>>>>;
/// Deferred clipboard-copy callback (text picked in the history view).
type CopySlot = Rc<RefCell<Option<Box<dyn Fn(&str)>>>>;
/// Deferred notification-action callback `(dbus_id, action_key)`.
///
/// The Side Panel and the toast are built before the `Rc<ShellView>` exists, so
/// they call through this slot once it is installed.
type ActionSlot = Rc<RefCell<Option<Box<dyn Fn(u32, &str)>>>>;
/// Deferred notification-dismissal callback `(dbus_id)`.
type DismissSlot = Rc<RefCell<Option<Box<dyn Fn(u32)>>>>;
/// Deferred session action callback (footer buttons in the Start Sheet).
type SessionSlot = Rc<RefCell<Option<Box<dyn Fn(SessionAction)>>>>;

#[derive(Clone)]
struct Revealers {
    panel: Revealer,
    bottom_island: Revealer,
    drawer: Revealer,
    ws_overview: Revealer,
    toast: Revealer,
    osd: Revealer,
    alt_tab: Revealer,
    quick: Revealer,
    side_panel: Revealer,
    scrim: GtkBox,
    quick_scrim: GtkBox,
}

impl ShellView {
    /// Creates the view, optionally in native layer-shell mode.
    pub fn new_with_mode(
        apps: Vec<DesktopApp>,
        theme: ThemeManager,
        wallpaper: Option<std::path::PathBuf>,
        native: bool,
    ) -> Rc<Self> {
        let notifications = NotificationStore::new();
        let recorder = crate::recorder::RecorderHost::new();
        let config = ShellConfig::new();
        // The appearance file is the desktop-wide source of truth; adopt the
        // mode and panel preset it loaded before building the surfaces.
        config.set_surface_mode(theme.surface_mode());
        config.set_panel_size(theme.panel_size());
        config.set_panel_height(theme.panel_height());
        config.set_panel_icon_size(theme.panel_icon_size());
        // A `--wallpaper` on the command line wins over an empty `wallpaper=`
        // in the shared file, and is written back so the next save by any other
        // process (a tint toggle, a panel preset) cannot erase the backdrop.
        // `None` from the CLI never clears a wallpaper the file already has.
        if let Some(path) = wallpaper.clone()
            && theme.wallpaper().is_none()
        {
            theme.set_wallpaper(Some(path));
        }
        let quick_state = QuickState::new();
        // Probes the host once (sysfs + one async D-Bus subscribe) and owns
        // every debouncer, so no widget ever spawns a process itself.
        let runtime = Runtime::new(quick_state.clone());
        #[cfg(not(test))]
        {
            // Load the persisted Quick Settings, re-apply them through the real
            // backend appliers, then let `refresh_all()` below fold the host's
            // actual state back in. Persistence is enabled only after restore so
            // the restore itself does not rewrite the file.
            let quick_path = crate::quick_state::quick_persist::quick_config_path();
            let saved = crate::quick_state::quick_persist::load(&quick_path);
            let backends = crate::quick_state::quick_persist::RuntimeBackends::new(&runtime);
            crate::quick_state::quick_persist::restore(&quick_state, &backends, &saved);
            quick_state.enable_persistence(quick_path);
            if quick_state.brightness_available() {
                // `brightnessctl` writes are debounced and fire-and-forget;
                // re-read the panel once so a refused write leaves the UI at
                // the hardware's real level instead of the requested one.
                let quick = quick_state.clone();
                gtk::glib::timeout_add_local_once(
                    std::time::Duration::from_millis(500),
                    move || {
                        let probe = crate::backends::backlight::State::probe();
                        if probe.present() {
                            quick.set_brightness(probe.percent());
                        }
                    },
                );
            }
        }
        let clock = Clock::new();
        clock.set_24h(theme.clock_24h());
        let panel = BottomPanel::new(&clock);
        let windows = WindowFeed::default();

        let close_slot: CallbackSlot = Rc::new(RefCell::new(None));
        // Persisted pins win; the preferred-apps seed only fills the very first
        // run, when `pins.conf` does not exist yet.
        let pins = PinState::load(pin_state::pins_file_path(), &apps, pinned(&apps));
        let bridge = Bridge::connect();
        let osk = Rc::new(RefCell::new(crate::osk::Osk::new(quick_state.clone())));
        let osk_widget = crate::osk::OskWidget::new(osk.clone(), bridge.clone());
        let island =
            FullscreenIsland::new(&clock, quick_state.clone(), config.clone(), pins.clone());
        let workspace_actions = {
            let select = {
                let pins = pins.clone();
                let bridge = bridge.clone();
                move |index| {
                    pins.set_workspace(index);
                    bridge.send(delima_ipc::Command::SwitchWorkspace(index + 1));
                }
            };
            let add = {
                let pins = pins.clone();
                let bridge = bridge.clone();
                move || {
                    if pins.add_workspace() {
                        bridge.send(delima_ipc::Command::AddWorkspace);
                    }
                }
            };
            let remove = {
                let pins = pins.clone();
                let bridge = bridge.clone();
                let windows = windows.clone();
                move |index| {
                    if crate::workspaces::workspace_has_waydroid_window(&windows.get(), index + 1) {
                        return;
                    }
                    if bridge.connected() {
                        // The compositor owns workspace count and will refuse a
                        // Waydroid workspace; wait for its WorkspaceCount /
                        // CameraPos broadcast instead of mutating locally so a
                        // refusal can never desync the shell UI.
                        bridge.send(delima_ipc::Command::RemoveWorkspace(index + 1));
                    } else if pins.remove_workspace(index).is_some() {
                        // Standalone preview without a compositor.
                    }
                }
            };
            let focus = {
                // Focusing a miniature focuses its window and closes the
                // overview, like picking a window from a task switcher.
                let bridge = bridge.clone();
                let slot = close_slot.clone();
                move |id: u32| {
                    bridge.send(delima_ipc::Command::FocusWindow(id));
                    if let Some(callback) = slot.borrow().as_ref() {
                        callback();
                    }
                }
            };
            let move_window = {
                let bridge = bridge.clone();
                move |id: u32, workspace: usize| {
                    bridge.send(delima_ipc::Command::MoveWindowToWorkspace { id, workspace });
                }
            };
            let snap = {
                let bridge = bridge.clone();
                move || bridge.send(delima_ipc::Command::SnapDominant)
            };
            WorkspaceActions::new(select, add, remove, focus, move_window, snap)
        };
        // Persistent Start canvas: groups, tile sizes, hidden apps.
        let launcher_store = LauncherStore::load(launcher_config_path(), &apps);
        let settings_open: CallbackSlot = Rc::new(RefCell::new(None));
        let session_slot: SessionSlot = Rc::new(RefCell::new(None));
        let ws_overview = WorkspaceOverviewHandle::new(
            pins.clone(),
            windows.clone(),
            Rc::new(apps.clone()),
            workspace_actions,
        );
        let drawer = {
            let slot = close_slot.clone();
            let settings_slot = settings_open.clone();
            let session_slot = session_slot.clone();
            Drawer::new(
                apps.clone(),
                launcher_store,
                pins.clone(),
                move || {
                    if let Some(callback) = settings_slot.borrow().as_ref() {
                        callback();
                    }
                },
                move |action| {
                    if let Some(callback) = session_slot.borrow().as_ref() {
                        callback(action);
                    }
                },
                move || {
                    if let Some(callback) = slot.borrow().as_ref() {
                        callback();
                    }
                },
            )
        };
        drawer.set_scale(theme.launcher_scale());
        // Deferred Settings entry: tray pages can deep-link directly to
        // `network` or `audio`, while fallback entry points open the default page.
        let settings_slot: TraySettingsSlot = Rc::new(RefCell::new(None));
        let clipboard_store: Rc<RefCell<ClipboardStore>> = Rc::new(RefCell::new(
            ClipboardStore::open(crate::clipboard::pins_file_path()),
        ));
        // The popover is built before the view exists, so the copy callback
        // reaches the view through a weak handle installed after construction.
        let copy_slot: CopySlot = Rc::new(RefCell::new(None));
        // Same for the sound cue: a slot the view fills once it is built.
        let cue_slot: Rc<RefCell<std::rc::Weak<Self>>> =
            Rc::new(RefCell::new(std::rc::Weak::new()));
        let tray_popover = {
            let slot = settings_slot.clone();
            let store = clipboard_store.clone();
            let copy_slot = copy_slot.clone();
            // The popover is built before the view exists; the cue goes through
            // a weak handle so a closed popover cannot keep the shell alive.
            let cue_slot = cue_slot.clone();
            let on_cue: crate::tray_popover::CueSlot = Rc::new(move |event| {
                if let Some(view) = cue_slot.borrow().upgrade() {
                    view.cue(event);
                }
            });
            TrayPopover::new(
                quick_state.clone(),
                runtime.clone(),
                store,
                move |text| {
                    if let Some(callback) = copy_slot.borrow().as_ref() {
                        callback(text);
                    }
                },
                move |page| {
                    if let Some(callback) = slot.borrow().as_ref() {
                        callback(page);
                    }
                },
                on_cue,
            )
        };
        tray_popover.set_clock_24h(theme.clock_24h());
        let action_slot: ActionSlot = Rc::new(RefCell::new(None));
        let dismiss_slot: DismissSlot = Rc::new(RefCell::new(None));
        let side_panel = {
            let slot = action_slot.clone();
            let dismiss = dismiss_slot.clone();
            SidePanel::new(
                notifications.clone(),
                quick_state.clone(),
                runtime.clone(),
                move |id, action| {
                    if let Some(callback) = slot.borrow().as_ref() {
                        callback(id, action);
                    }
                },
                move |id| {
                    if let Some(callback) = dismiss.borrow().as_ref() {
                        callback(id);
                    }
                },
            )
        };
        // Tray chip clicks route back through the live SNI service once the
        // shell is mounted. Right-clicks are handled by the Side Panel itself
        // because they need the tray icon as their popover anchor.
        {
            let activate_runtime = runtime.clone();
            let tray_windows = windows.clone();
            let tray_bridge = bridge.clone();
            side_panel.tray_apps().set_activate_handler(move |key, restore_id| {
                activate_runtime.activate_tray_item(key);
                restore_tray_window(&tray_windows, &tray_bridge, restore_id);
            });
            let restore_windows = windows.clone();
            let restore_bridge = bridge.clone();
            side_panel
                .tray_apps()
                .set_restore_handler(move |id| {
                    restore_tray_window(&restore_windows, &restore_bridge, id);
                });
        }

        let scrim = GtkBox::new(Orientation::Vertical, 0);
        scrim.add_css_class("tupai-scrim");
        scrim.set_hexpand(true);
        scrim.set_vexpand(true);
        scrim.set_can_target(false);
        scrim.set_visible(false);

        let quick_scrim = GtkBox::new(Orientation::Vertical, 0);
        quick_scrim.set_hexpand(true);
        quick_scrim.set_vexpand(true);
        quick_scrim.set_can_target(false);
        quick_scrim.set_visible(false);

        let quick_revealer = revealer(RevealerTransitionType::SlideUp, Align::End);
        quick_revealer.set_halign(Align::End);
        quick_revealer.set_margin_end(10);
        quick_revealer.set_margin_bottom(48);

        let osd_revealer = revealer(RevealerTransitionType::SlideUp, Align::End);
        osd_revealer.set_halign(Align::Center);
        osd_revealer.set_can_target(false);

        let alt_tab_revealer = revealer(RevealerTransitionType::Crossfade, Align::Center);
        alt_tab_revealer.set_halign(Align::Center);
        alt_tab_revealer.set_can_target(false);

        let side_panel_revealer = revealer(RevealerTransitionType::SlideLeft, Align::Fill);
        side_panel_revealer.set_halign(Align::End);
        side_panel_revealer.set_margin_top(10);
        side_panel_revealer.set_margin_end(10);
        side_panel_revealer.set_margin_bottom(48);

        let panel_revealer = revealer(RevealerTransitionType::SlideUp, Align::End);
        let bottom_island = revealer(RevealerTransitionType::SlideUp, Align::End);
        if native {
            // Native panel visibility is driven directly by `panel_window`, so
            // avoiding a 240ms slide-up keeps the panel clickable immediately.
            panel_revealer.set_transition_duration(0);
            // The nested Alt+Tab HUD is also driven by its own layer surface;
            // showing it with no transition keeps a quick Alt+Tab instant.
            alt_tab_revealer.set_transition_duration(0);
            // Keep the island's slide shorter than `OVERLAY_ANIM_MS` (170ms) so
            // collapsing the overlay never leaves a mid-slide island behind if
            // a toast or OSD re-expands `overlay_window` right after.
            bottom_island.set_transition_duration(140);
        }

        let launches = crate::launch_placeholder::LaunchPlaceholders::new(
            theme.window_animation(),
            appearance_reduced_motion(),
        );
        let tray_only = {
            #[cfg(not(test))]
            {
                TrayOnlyWindows::load(crate::taskbar::tray_only_file_path())
            }
            #[cfg(test)]
            {
                TrayOnlyWindows::default()
            }
        };
        let view = Rc::new(Self {
            root: Overlay::new(),
            native,
            state: RefCell::new(ShellState::new()),
            clock,
            drawer,
            ws_overview,
            panel,
            island,
            osk,
            osk_widget,
            osk_epoch: std::time::Instant::now(),
            osk_watcher_started: Cell::new(false),
            windows,
            tray_only: Rc::new(RefCell::new(tray_only)),
            toast: NotificationToast::new(),
            osd: VolumeOsd::new(),
            alt_tab: AltTab::new(),
            mic_muted: Rc::new(Cell::new(false)),
            tray_popover,
            clipboard_store: clipboard_store.clone(),
            side_panel,
            quick_state,
            revealers: Revealers {
                panel: panel_revealer,
                bottom_island,
                drawer: drawer_revealer(),
                ws_overview: drawer_revealer(),
                toast: revealer(
                    toast_placement(ShellMode::Normal, config.panel_height()).transition,
                    Align::End,
                ),
                osd: osd_revealer,
                alt_tab: alt_tab_revealer,
                quick: quick_revealer,
                side_panel: side_panel_revealer,
                scrim,
                quick_scrim,
            },
            fullscreen_switch: TupaiSwitch::new(),
            syncing_switch: Rc::new(Cell::new(false)),
            notifications,
            pins,
            apps: apps.clone(),
            config: config.clone(),
            runtime: runtime.clone(),
            notify_server: RefCell::new(None),
            login_cued: Cell::new(false),
            self_weak: RefCell::new(std::rc::Weak::new()),
            overview_thumbnail_retry: Rc::new(RefCell::new(None)),
            overview_open_generation: Cell::new(0),
            bridge,
            #[cfg(feature = "layer-shell")]
            keymapper: RefCell::new(None),
            #[cfg(feature = "layer-shell")]
            pending_waydroid: RefCell::new(Vec::new()),
            launches: RefCell::new(launches),
            launch_tick: Rc::new(RefCell::new(None)),
            theme,
            placeholder: sample_window(),
            backdrop_mode: RefCell::new(String::new()),
            wallpaper_path: RefCell::new(None),
            background: Overlay::new(),
            icons: crate::desktop_icons::DesktopIcons::new(),
            rotation: RefCell::new(None),
            desktop_paused: Cell::new(false),
            palette: Cell::new(None),
            #[cfg(feature = "layer-shell")]
            native_windows: RefCell::new(None),
            screenshot_overlay: RefCell::new(None),
            #[cfg(feature = "layer-shell")]
            screenshot_window: RefCell::new(None),
            #[cfg(feature = "layer-shell")]
            last_layer_state: Cell::new((false, false, false)),
            recorder,
            recorder_listener: RefCell::new(None),
            recording_tick: RefCell::new(None),
            brightness_notice_at: Cell::new(None),
            brightness_notice_id: Cell::new(None),
            recording_was_active: Cell::new(false),
            recording_overlay_region: Cell::new(false),
            session_locked: Cell::new(false),
            pending_suspend: Cell::new(false),
        });

        let weak = Rc::downgrade(&view);
        *view.self_weak.borrow_mut() = weak.clone();
        *cue_slot.borrow_mut() = weak.clone();
        {
            // Explicit tray menu actions are confirmed by the window snapshot.
            let weak = weak.clone();
            view.side_panel
                .tray_apps()
                .set_hide_to_tray_handler(move |restore_id| {
                    if let Some(view) = weak.upgrade() {
                        view.mark_tray_only(restore_id);
                    }
                });
        }
        {
            // Serein queues `Quit` while minimized and only runs it once its
            // tray item is activated, exactly like a tray left-click. Replay
            // that path after the app has handled the menu event, while the app
            // still owns its confirmation dialog and exit.
            let weak = weak.clone();
            view.side_panel
                .tray_apps()
                .set_activate_when_hidden_handler(move |key, restore_id| {
                    if let Some(view) = weak.upgrade() {
                        view.activate_tray_after_action(key, restore_id);
                    }
                });
        }
        {
            let weak = weak.clone();
            *session_slot.borrow_mut() = Some(Box::new(move |action| {
                if let Some(view) = weak.upgrade() {
                    view.run_session_action(action);
                }
            }));
        }
        {
            let weak = weak.clone();
            *settings_slot.borrow_mut() = Some(Box::new(move |page| {
                if let Some(view) = weak.upgrade() {
                    // Settings is a separate process: it writes the shared
                    // appearance file and the shell repaints from its own
                    // monitor event.
                    if let Err(message) = crate::settings_launch::launch_settings(page) {
                        view.show_toast("Settings unavailable", &message);
                    }
                    view.apply(ShellEvent::CloseQuick);
                }
            }));
        }
        {
            // The picker sends the chosen text as the desktop clipboard and then
            // closes; only the shell knows which mode it was opened in.
            let weak = weak.clone();
            *copy_slot.borrow_mut() = Some(Box::new(move |text: &str| {
                if let Some(view) = weak.upgrade() {
                    view.copy_from_history(text);
                }
            }));
        }
        {
            // Notification action buttons live in the Side Panel, which is
            // built before the `Rc` exists; they call through this slot.
            let weak = weak.clone();
            *action_slot.borrow_mut() = Some(Box::new(move |id: u32, action: &str| {
                if let Some(view) = weak.upgrade() {
                    view.run_notification_action(id, action);
                }
            }));
        }
        {
            let weak = weak.clone();
            *dismiss_slot.borrow_mut() = Some(Box::new(move |id: u32| {
                if let Some(view) = weak.upgrade() {
                    view.close_notification(id);
                }
            }));
        }
        view.build_surfaces(wallpaper, &weak);
        {
            let weak = weak.clone();
            let mut clear = delima_ipc::prefs::get("clear_history", "");
            let mut last = String::new();
            gtk::glib::timeout_add_seconds_local(1, move || {
                let Some(view) = weak.upgrade() else {
                    return gtk::glib::ControlFlow::Break;
                };
                let next = delima_ipc::prefs::get("clear_history", "");
                let limit = delima_ipc::prefs::get("clipboard_limit", "25");
                if next != clear || limit != last {
                    if next != clear {
                        // Reloading from disk keeps pinned entries while
                        // dropping the in-memory unpinned history.
                        *view.clipboard_store.borrow_mut() = ClipboardStore::open(
                            crate::clipboard::pins_file_path(),
                        );
                    }
                    view.clipboard_store.borrow_mut().trim_unpinned();
                    if view.active_tray() == Some(TrayPage::Clipboard) {
                        view.tray_popover.refresh_clipboard();
                    }
                    clear = next;
                    last = limit;
                }
                view.sync_backdrop_preferences();
                gtk::glib::ControlFlow::Continue
            });
        }
        view.wire(&weak, close_slot);
        view.sync_desktop();
        view.update_mode_ui();
        view.start_recording_tick();
        // The overview cells mirror the current wallpaper from the start.
        {
            let weak = weak.clone();
            let initial = view.theme.wallpaper();
            if let Some(view) = weak.upgrade() {
                view.ws_overview.refresh_wallpaper(initial.clone());
            }
            *settings_open.borrow_mut() = Some(Box::new(move || {
                if let Some(view) = weak.upgrade() {
                    if let Err(message) = crate::settings_launch::launch_settings(None) {
                        view.show_toast("Settings unavailable", &message);
                    }
                    view.apply(ShellEvent::Escape);
                }
            }));
        }
        // Route Launcher tile clicks through the shell launch path so they get
        // launch tokens and placeholder feedback like every other entry point.
        crate::launcher::set_launch_hook({
            let weak = weak.clone();
            Rc::new(move |app: &crate::desktop_apps::DesktopApp| {
                if let Some(view) = weak.upgrade() {
                    view.launch_desktop_app(app);
                }
                true
            })
        });
        // Pin/unpin feedback is transient and announced, never a persistent
        // line at the bottom of the Start sheet.
        crate::launcher::set_toast_hook({
            let weak = weak.clone();
            Rc::new(move |title: &str, body: &str| {
                if let Some(view) = weak.upgrade() {
                    view.show_status_toast(title, body);
                }
            })
        });
        // The inline calculator copies through the same compositor clipboard
        // command as the history picker, so every client sees the result.
        crate::launcher::set_copy_hook({
            let weak = weak.clone();
            Rc::new(move |text: &str| {
                if let Some(view) = weak.upgrade() {
                    view.bridge
                        .send(delima_ipc::Command::SetClipboard(text.to_string()));
                    true
                } else {
                    false
                }
            })
        });
        // Read the host once the UI can receive the answers.
        view.runtime.refresh_all();
        view
    }

    fn build_surfaces(&self, wallpaper: Option<std::path::PathBuf>, weak: &Weak<Self>) {
        self.root.set_hexpand(true);
        self.root.set_vexpand(true);
        self.apply_glass_scheme();
        {
            // Keep the shell glass in step with Tupai's palette. The tray
            // popover and the Side Panel are separate roots (and, natively,
            // separate windows), so they are repainted here too: a palette
            // flip while they are closed would otherwise leave them with the
            // previous scheme's frame.
            let surfaces: [gtk::Widget; 3] = [
                self.root.clone().upcast(),
                self.tray_popover.widget().clone().upcast(),
                self.side_panel.widget().clone().upcast(),
            ];
            self.theme.connect_changed(move |dark| {
                for widget in &surfaces {
                    set_light_glass(widget, dark);
                }
            });
        }

        let desktop = GtkBox::new(Orientation::Vertical, 0);
        desktop.add_css_class("tupai-desktop");
        let initial_wallpaper = resolve_initial_wallpaper(wallpaper, self.theme.wallpaper());
        let stack = wallpaper_stack();
        stack.add_child(&self.wallpaper(initial_wallpaper));
        self.background.set_child(Some(&stack));
        self.icons.mount(&self.background);
        *self.wallpaper_path.borrow_mut() = self.theme.wallpaper();
        desktop.append(&self.background);

        let backdrop = Overlay::new();
        backdrop.set_child(Some(&desktop));
        backdrop.add_overlay(&self.placeholder);

        // Native mounts host the panel directly in the `delima-shell` layer
        // window; attaching it to the preview revealer as well leaves the
        // revealer holding a stale child pointer, and hiding/reshowing the
        // preview revealer (e.g. entering Workspace Overview) then unmaps the
        // live native panel even though its surface stays mapped. Keep the
        // preview tree empty in native mode.
        if !self.native {
            self.revealers.panel.set_child(Some(self.panel.widget()));
            self.revealers
                .bottom_island
                .set_child(Some(self.island.widget()));
        }
        self.revealers.drawer.set_child(Some(self.drawer.widget()));
        let ws_widget = self.ws_overview.widget();
        ws_widget.set_valign(Align::Center);
        ws_widget.set_halign(Align::Center);
        self.revealers.ws_overview.set_child(Some(&ws_widget));
        self.revealers.toast.set_child(Some(self.toast.widget()));
        // Informational only while hidden: a full-size revealer above the
        // island must never swallow its clicks. Showing a toast enables both
        // the revealer and its content so action buttons are clickable.
        self.revealers.toast.set_can_target(false);
        self.toast.widget().set_can_target(false);
        // Both the overview and the island revealers span the whole surface,
        // so each is only pickable while its own surface is up; otherwise it
        // would swallow clicks meant for the layer underneath.
        self.revealers.drawer.set_can_target(false);
        self.revealers.ws_overview.set_can_target(false);
        self.revealers.bottom_island.set_can_target(false);
        self.revealers.osd.set_child(Some(self.osd.widget()));
        self.revealers
            .alt_tab
            .set_child(Some(self.alt_tab.widget()));
        self.revealers.alt_tab.set_can_target(false);
        self.revealers
            .quick
            .set_child(Some(self.tray_popover.widget()));
        self.revealers
            .side_panel
            .set_child(Some(self.side_panel.widget()));

        self.root.set_child(Some(&backdrop));
        self.root.add_overlay(&self.revealers.scrim);
        self.root.add_overlay(&self.revealers.bottom_island);
        self.root.add_overlay(&self.revealers.quick_scrim);
        self.root.add_overlay(&self.revealers.panel);
        self.root.add_overlay(&self.revealers.quick);
        self.root.add_overlay(&self.revealers.side_panel);
        self.root.add_overlay(&self.revealers.drawer);
        self.root.add_overlay(&self.revealers.ws_overview);
        self.root.add_overlay(&self.revealers.toast);
        self.root.add_overlay(&self.revealers.osd);
        self.root.add_overlay(&self.revealers.alt_tab);
        // The preview HUD is above every shell surface so its controls stay
        // clickable while the drawer and scrim are open. Native layer-shell
        // mounts have no HUD at all.
        if !self.native {
            self.root.add_overlay(&self.build_hud(weak));
        }
    }

    /// True when mounted as native wlr-layer-shell surfaces.
    #[must_use]
    pub fn is_native(&self) -> bool {
        self.native
    }

    /// Applies the chrome treatment to the preview root and every native
    /// layer surface.
    ///
    /// A mode change rewrites the palette tokens under every shell surface, so
    /// each one is invalidated and repainted; a window that stays closed keeps
    /// its old frame buffer until it is asked to redraw, which is what made a
    /// tray popover or Side Panel open with the previous tint.
    fn apply_surface_mode(&self, mode: tupai::SurfaceMode) {
        for class in tupai::SurfaceMode::ALL {
            self.root.remove_css_class(class.css_class());
        }
        self.root.add_css_class(mode.css_class());
        self.root.queue_draw();
        self.tray_popover.widget().queue_resize();
        self.tray_popover.widget().queue_draw();
        self.side_panel.widget().queue_resize();
        self.side_panel.widget().queue_draw();
        #[cfg(feature = "layer-shell")]
        if let Some(windows) = self.native_windows.borrow().as_ref() {
            windows.apply_surface_mode(mode);
        }
    }

    /// Applies the light/dark glass scope to the root and every native surface.
    fn apply_glass_scheme(&self) {
        let dark = self.theme.is_dark();
        set_light_glass(self.root.upcast_ref(), dark);
        #[cfg(feature = "layer-shell")]
        if let Some(windows) = self.native_windows.borrow().as_ref() {
            windows.apply_glass_scheme(dark);
        }
    }

    /// Re-applies the palette to every surface and repaints it.
    ///
    /// Called from the appearance watcher: toggling Tinted Surfaces, switching
    /// the scheme or changing the accent reloads the stylesheet, but a widget
    /// that is not on screen (a closed tray popover, the Side Panel) keeps the
    /// frame it painted with the old tokens until something asks it to redraw.
    fn refresh_surfaces(&self) {
        let key = PaletteKey {
            dark: self.theme.is_dark(),
            mode: self.theme.surface_mode(),
            accent: self.theme.accent(),
            tinted: self.theme.tinted_surfaces(),
            glass_opacity: self.theme.glass_opacity(),
        };
        let previous = self.palette.replace(Some(key));
        if previous == Some(key) {
            // A wallpaper pick or a panel preset: no surface fill moved, so a
            // repaint of the visible root is all that is needed.
            self.root.queue_draw();
            return;
        }
        // Both helpers invalidate the root and the two popup roots.
        self.apply_glass_scheme();
        self.apply_surface_mode(self.theme.surface_mode());
        #[cfg(feature = "layer-shell")]
        if let Some(windows) = self.native_windows.borrow().as_ref() {
            // Only a structural change rewrites every token; an opacity step
            // reaches the popups that can open later, while the surfaces
            // already on screen repaint from the provider reload themselves.
            let structural = previous.is_none_or(|previous| {
                previous.dark != key.dark
                    || previous.mode != key.mode
                    || previous.accent != key.accent
                    || previous.tinted != key.tinted
            });
            if structural {
                windows.refresh_all();
            } else {
                windows.refresh_popups();
            }
        }
    }

    /// Builds the desktop wallpaper: a real image, or the built-in gradient.
    fn backdrop_preferences(&self) -> ((i32, i32), Option<PathBuf>, String) {
        let monitor = self
            .background
            .native()
            .and_then(|n| n.surface())
            .and_then(|s| s.display().monitor_at_surface(&s));
        let size = monitor
            .as_ref()
            .map(|m| {
                (
                    m.geometry().width() * m.scale_factor(),
                    m.geometry().height() * m.scale_factor(),
                )
            })
            .unwrap_or((1920, 1080));
        let key = monitor.and_then(|m| m.connector()).unwrap_or_default();
        let custom = PathBuf::from(delima_ipc::prefs::get(&format!("output.{key}"), ""));
        let image = if custom.is_file() {
            Some(custom)
        } else {
            self.theme.wallpaper()
        };
        (size, image, delima_ipc::prefs::get("placement", "Fill"))
    }

    fn sync_backdrop_preferences(&self) {
        let (size, path, mode) = self.backdrop_preferences();
        if *self.backdrop_mode.borrow() != format!("{size:?}{mode}")
            || path != *self.wallpaper_path.borrow()
        {
            self.sync_desktop();
        }
    }

    fn wallpaper(&self, path: Option<std::path::PathBuf>) -> gtk::Widget {
        let container = GtkBox::new(Orientation::Vertical, 0);
        container.add_css_class("tupai-wallpaper");
        container.set_vexpand(true);

        match path {
            Some(path) => {
                let (screen, _, mode) = self.backdrop_preferences();
                container.append(&delima_greeter::wallpaper::backdrop(
                    &path, &mode, screen, false,
                ));
            }
            None => {
                // Overlay, not a box: two vexpand children in a box would each
                // get half the height and produce a hard seam.
                let layers = Overlay::new();
                layers.set_vexpand(true);
                let base = GtkBox::new(Orientation::Vertical, 0);
                base.add_css_class("tupai-wallpaper-base");
                base.set_vexpand(true);
                layers.set_child(Some(&base));
                let glow = GtkBox::new(Orientation::Vertical, 0);
                glow.add_css_class("tupai-wallpaper-glow");
                glow.set_vexpand(true);
                layers.add_overlay(&glow);
                container.append(&layers);
            }
        }
        container.upcast()
    }

    fn desktop_blocked(&self) -> bool {
        self.session_locked.get() || self.state.borrow().in_fullscreen()
    }

    fn stop_rotation(&self) {
        if let Some((_, source)) = self.rotation.borrow_mut().take() {
            source.remove();
        }
    }

    fn sync_desktop(&self) {
        let paused = self.desktop_blocked();
        let was_paused = self.desktop_paused.replace(paused);
        self.icons.configure(
            self.theme.desktop_icons_enabled(),
            paused,
            self.config.panel_size().height(),
        );
        let mut stack = self
            .background
            .child()
            .unwrap()
            .downcast::<gtk::Stack>()
            .unwrap();
        let effect =
            if paused || was_paused || self.theme.window_animation() == tupai::WindowAnimation::Off
            {
                gtk::StackTransitionType::None
            } else {
                use tupai::WallpaperTransition::*;
                match self.theme.wallpaper_transition() {
                    None => gtk::StackTransitionType::None,
                    Crossfade => gtk::StackTransitionType::Crossfade,
                    SlideLeft => gtk::StackTransitionType::SlideLeft,
                    SlideUp => gtk::StackTransitionType::SlideUp,
                }
            };
        // Changing transition-type alone doesn't cancel an existing frame clock tick.
        // Dispose the running stack, retaining only its destination picture.
        if effect == gtk::StackTransitionType::None && stack.is_transition_running() {
            let current = stack.visible_child().unwrap();
            self.background.set_child(gtk::Widget::NONE);
            stack.remove(&current);
            stack = wallpaper_stack();
            stack.add_child(&current);
            self.background.set_child(Some(&stack));
        }
        if paused {
            self.stop_rotation();
            return;
        }
        let (size, desired, mode) = self.backdrop_preferences();
        let signature = format!("{size:?}{mode}");
        if *self.wallpaper_path.borrow() != desired || *self.backdrop_mode.borrow() != signature {
            *self.backdrop_mode.borrow_mut() = signature;
            self.stop_rotation();
            self.ws_overview.refresh_wallpaper(desired.clone());
            *self.wallpaper_path.borrow_mut() = desired.clone();
            let widget = self.wallpaper(desired);
            stack.set_transition_type(effect);
            stack.add_child(&widget);
            stack.set_visible_child(&widget);
            prune_wallpapers(&stack);
        }
        let seconds = self.theme.wallpaper_interval_secs();
        if seconds == 0 || self.theme.wallpaper_playlist().len() < 2 {
            self.stop_rotation();
        } else if self
            .rotation
            .borrow()
            .as_ref()
            .is_none_or(|(delay, _)| *delay != seconds)
        {
            self.stop_rotation();
            let weak = self.self_weak.borrow().clone();
            let source = gtk::glib::timeout_add_seconds_local_once(seconds, move || {
                let Some(view) = weak.upgrade() else { return };
                view.rotation.borrow_mut().take();
                if view.desktop_blocked() {
                    return;
                }
                let next = if delima_ipc::prefs::enabled("shuffle") {
                    let options: Vec<_> = view
                        .theme
                        .wallpaper_playlist()
                        .into_iter()
                        .filter(|p| p.is_file() && Some(p) != view.theme.wallpaper().as_ref())
                        .collect();
                    let seed = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .subsec_nanos() as usize;
                    options.get(seed % options.len().max(1)).cloned()
                } else {
                    view.theme.appearance().next_wallpaper()
                };
                if let Some(next) = next
                    && let Err(error) =
                        delima_greeter::config::set_desktop_wallpaper(&view.theme, Some(next))
                {
                    eprintln!("Could not sync login wallpaper: {error}");
                }
                // Also rearm if all other files are temporarily unavailable.
                view.sync_desktop();
            });
            *self.rotation.borrow_mut() = Some((seconds, source));
        }
    }

    /// The root widget, used by the preview mount.
    pub fn widget(&self) -> &Overlay {
        &self.root
    }

    /// Current shell mode.
    pub fn mode(&self) -> ShellMode {
        self.state.borrow().mode()
    }

    /// Whether the reusable tray popover is currently open.
    pub fn quick_open(&self) -> bool {
        self.state.borrow().quick_open()
    }

    /// Which tray popover page is currently active, if any.
    pub fn active_tray(&self) -> Option<TrayPage> {
        self.state.borrow().active_tray()
    }

    /// Whether the right-edge Side Panel is open.
    pub fn side_panel_open(&self) -> bool {
        self.state.borrow().side_panel_open()
    }

    /// Toggles the drawer from the compositor's shortcut.
    pub fn toggle_drawer(&self) {
        self.apply(ShellEvent::Super);
    }

    /// Opens or closes the Clipboard History view (`Super+V` / `Alt+V`).
    ///
    /// Works in every mode. The view is the reusable tray popover, so in
    /// fullscreen it anchors above the quick-control island instead of
    /// replacing it.
    pub fn toggle_clipboard(&self) {
        self.apply(ShellEvent::ToggleTray(TrayPage::Clipboard));
    }

    /// Records a copy reported by the compositor.
    ///
    /// An open clipboard view re-renders immediately, so the entry a user just
    /// copied is there the moment they open the picker.
    pub fn record_clipboard(&self, text: &str) {
        if delima_ipc::prefs::enabled("clipboard_disabled") {
            return;
        }
        let recorded = self.clipboard_store.borrow_mut().record_now(text);
        if let Some(event) = clipboard_cue(recorded) {
            self.cue(event);
        }
        if recorded != crate::clipboard::Recorded::Rejected
            && self.active_tray() == Some(TrayPage::Clipboard)
        {
            self.tray_popover.refresh_clipboard();
        }
    }

    /// Puts a history entry on the desktop clipboard and closes the picker.
    fn copy_from_history(&self, text: &str) {
        self.bridge
            .send(delima_ipc::Command::SetClipboard(text.to_string()));
        self.apply(ShellEvent::CloseQuick);
    }

    /// Opens the drawer if it is closed.
    pub fn open_drawer(&self) {
        if !self.mode().drawer_open() {
            self.apply(ShellEvent::Super);
        }
    }

    /// Applies the compositor's fullscreen state for the active workspace.
    ///
    /// Repeated transitions during workspace scrolling cleanly switch between
    /// fullscreen mode and the normal desktop panel, clearing any transient
    /// popovers along the way.
    pub fn set_fullscreen(&self, fullscreen: bool) {
        let was_fullscreen = self.state.borrow().in_fullscreen();
        self.apply(if fullscreen {
            ShellEvent::EnterFullscreen
        } else {
            ShellEvent::ExitFullscreen
        });
        if fullscreen && !was_fullscreen {
            self.show_toast(
                "Panel Hidden",
                "Press Super to show the panel, or Super again for the launcher.",
            );
        }
    }

    /// Reflects the compositor's active workspace (`1..=n`).
    pub fn set_workspace(&self, workspace: usize) {
        self.pins.set_workspace(workspace.saturating_sub(1));
        self.refresh_workspace_indicators();
    }

    /// Adopts the compositor's workspace count.
    pub fn set_workspace_count(&self, count: usize) {
        self.pins.set_workspace_count(count);
        self.refresh_workspace_indicators();
    }

    /// Updates the continuous fractional workspace indicator from `CameraPos`.
    pub fn set_camera_pos(&self, pos_permille: u32, active: usize, count: usize) {
        let count = count.max(1);
        let active_idx = active.saturating_sub(1).min(count - 1);
        self.pins.set_workspace_count(count);
        self.pins.set_workspace(active_idx);
        self.panel.set_active_workspace(active_idx + 1);
        self.panel.set_camera_pos(pos_permille, active_idx, count);
        self.island.set_camera_pos(pos_permille, active_idx, count);
    }

    /// Updates the panel's conditional keyboard layout pill.
    pub fn set_keyboard_layout(&self, active: usize, count: usize, code: &str, name: &str) {
        self.panel.set_keyboard_layout(active, count, code, name);
    }

    /// Replaces the taskbar's and the overview's running-window snapshot.
    pub fn set_windows(&self, windows: Vec<RunningWindow>) {
        if self.tray_only.borrow().is_empty() {
            self.panel.set_windows(windows.clone());
            self.island.set_windows(windows.clone());
            self.windows.set(windows);
            return;
        }
        self.tray_only.borrow_mut().observe(&windows);
        let taskbar_windows = self.tray_only.borrow().taskbar_windows(&windows);
        self.panel.set_windows(taskbar_windows.clone());
        self.island.set_windows(taskbar_windows);
        self.windows.set(windows);
    }

    /// Marks an app whose tray menu explicitly hid its window.
    fn mark_tray_only(&self, identity: &str) {
        if identity.trim().is_empty() {
            return;
        }
        self.tray_only.borrow_mut().mark(identity);
        self.refresh_tray_only();
    }

    /// Completes a quit/close menu row for an app whose window is not visible.
    ///
    /// The first call waits for the application to process the menu event; a
    /// second bounded attempt covers a window that was still animating its
    /// minimize when the first activation landed. No force-kill and no bypass:
    /// the application still runs its own quit/confirmation path.
    fn activate_tray_after_action(&self, key: &str, restore_id: &str) {
        let key = key.to_string();
        let restore_id = restore_id.to_string();
        self.activate_tray_once(key.clone(), restore_id.clone(), 350);
        self.activate_tray_once(key, restore_id, 1_600);
    }

    fn activate_tray_once(&self, key: String, restore_id: String, delay_ms: u64) {
        let weak = self.self_weak.borrow().clone();
        gtk::glib::timeout_add_local_once(
            std::time::Duration::from_millis(delay_ms),
            move || {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                // The app may have completed the quit before this attempt.
                // Do not call a dead bus name or focus a vanished window.
                if !view
                    .side_panel
                    .tray_apps()
                    .snapshot()
                    .iter()
                    .any(|item| item.id == key)
                {
                    return;
                }
                // A quit/close row is an explicit request, so a retry may
                // re-activate the window even if a confirmation dialog is
                // already visible. The application still owns the decision.
                view.runtime.activate_tray_item(&key);
                restore_tray_window(&view.windows, &view.bridge, &restore_id);
            },
        );
    }

    /// Re-applies tray-only markers to the current snapshot.
    fn refresh_tray_only(&self) {
        let windows = self.windows.get();
        self.tray_only.borrow_mut().observe(&windows);
        let taskbar_windows = self.tray_only.borrow().taskbar_windows(&windows);
        self.panel.set_windows(taskbar_windows.clone());
        self.island.set_windows(taskbar_windows);
    }

    /// Adopts one live window thumbnail from the compositor.
    ///
    /// The pixels are a top-down RGBA8 file; `gdk::MemoryTexture` maps them
    /// without an extra copy, and the Workspace Overview only repaints when it
    /// is open.
    pub fn set_thumbnail(&self, id: u32, generation: u64, width: u32, height: u32, path: PathBuf) {
        if width == 0 || height == 0 {
            return;
        }
        let stride = width as usize * 4;
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        if bytes.len() < stride * height as usize {
            return;
        }
        let bytes = gtk::glib::Bytes::from_owned(bytes);
        let texture: gtk::gdk::Texture = gtk::gdk::MemoryTexture::new(
            width as i32,
            height as i32,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            stride,
        )
        .upcast();
        self.ws_overview
            .set_thumbnail(id, generation, texture.clone());
        if self.alt_tab.is_open() {
            self.alt_tab.set_thumbnail(id, generation, texture);
        }
    }

    /// Drops a window's thumbnail after it closed.
    pub fn remove_thumbnail(&self, id: u32) {
        self.ws_overview.remove_thumbnail(id);
    }

    /// Shows/updates the visual `Alt+Tab` switcher HUD.
    ///
    /// `skip_taskbar` windows are dropped and the compositor's `selected`
    /// index is remapped onto the surviving list. When nothing survives, the
    /// HUD closes instead of showing an empty row.
    pub fn alt_tab_open(&self, windows: &[u32], selected: usize) {
        let snapshot = self.windows.get();
        let (visible, selected) = filter_panel_visible_ids(&snapshot, windows, selected);
        if visible.is_empty() {
            self.alt_tab_hide();
            return;
        }
        let (items, selected) = resolve_items(&snapshot, &self.apps, &visible, selected);
        let fresh = !self.alt_tab.is_open();
        let ws = self.ws_overview.clone();
        self.alt_tab
            .show(items, selected, move |id| ws.cached_thumbnail(id));
        self.revealers.alt_tab.set_reveal_child(true);
        if fresh && self.bridge.connected() {
            self.bridge.send(delima_ipc::Command::RequestThumbnails);
        }
        self.sync_native_windows();
    }

    /// Hides the `Alt+Tab` HUD (commit or cancel).
    pub fn alt_tab_hide(&self) {
        self.alt_tab.hide();
        self.revealers.alt_tab.set_reveal_child(false);
        self.sync_native_windows();
    }

    /// Whether the interactive screenshot region overlay is open.
    #[must_use]
    pub fn screenshot_open(&self) -> bool {
        self.screenshot_overlay.borrow().is_some()
    }

    /// Requests a full or region screenshot from the compositor.
    pub fn request_screenshot(&self, region: bool) {
        self.recording_overlay_region.set(false);
        if self.bridge.connected() {
            self.bridge
                .send(delima_ipc::Command::RequestScreenshot { region });
            return;
        }
        self.show_toast(
            if region {
                "Region screenshot unavailable"
            } else {
                "Screenshot unavailable"
            },
            "Connect to the DELIMA compositor to capture the screen.",
        );
    }

    /// Triggers a full-screen screenshot capture.
    pub fn take_screenshot(&self) {
        self.request_screenshot(false);
    }

    /// Triggers an interactive region screenshot capture.
    pub fn take_region_screenshot(&self) {
        self.request_screenshot(true);
    }

    /// Requests an interactive region picker that starts recording on confirm.
    pub fn take_region_recording(&self) {
        let snapshot = self.recorder.snapshot();
        if snapshot.recording || snapshot.stopping {
            self.show_toast("Recording", "Stop the active recording first.");
            return;
        }
        if !self.bridge.connected() {
            self.show_toast(
                "Region recording unavailable",
                "Connect to the DELIMA compositor to select a recording region.",
            );
            return;
        }
        self.recording_overlay_region.set(true);
        self.bridge
            .send(delima_ipc::Command::RequestScreenshot { region: true });
    }

    /// Starts the shared control-socket listener for `delima-capture`.
    pub fn start_recorder_listener(&self) {
        if self.recorder_listener.borrow().is_some() {
            return;
        }
        match crate::recorder::start_listener(self.recorder.clone()) {
            Ok(listener) => *self.recorder_listener.borrow_mut() = Some(listener),
            Err(error) => eprintln!("delima-shell: recorder IPC unavailable: {error}"),
        }
    }

    /// Starts a full-screen recording with the quick-start defaults off the GTK thread.
    pub fn start_full_recording(&self) {
        let snapshot = self.recorder.snapshot();
        if snapshot.recording || snapshot.starting || snapshot.stopping {
            self.show_toast("Recording", "A recording is already in progress.");
            return;
        }
        let weak = self.self_weak.borrow().clone();
        gtk::glib::spawn_future_local(async move {
            let result = gtk::gio::spawn_blocking(crate::recorder::quick_recording_options).await;
            let Some(view) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(Ok(options)) => view.start_recording_options(options),
                Ok(Err(error)) => view.show_toast("Recording unavailable", &error),
                Err(_) => view.show_toast("Recording unavailable", "Could not prepare recording."),
            }
        });
    }

    /// Toggles recording (`Super+Shift+R`): stops when active, cancels when starting,
    /// otherwise starts.
    pub fn toggle_recording(&self) {
        let snapshot = self.recorder.snapshot();
        if snapshot.recording {
            self.stop_recording();
        } else if snapshot.starting {
            let _ = self.recorder.cancel_start();
            self.refresh_recording_ui();
        } else if !snapshot.stopping {
            self.start_full_recording();
        }
    }

    /// Stops the active recording on a background thread.
    pub fn stop_recording(&self) {
        if self.recorder.stop_async() {
            // Even if this stop happened before the periodic tick observed the
            // recording, the completion tick must still show "Recording Saved".
            self.recording_was_active.set(true);
            self.refresh_recording_ui();
        }
    }

    fn start_recording_options(&self, options: crate::recorder::RecordingOptions) {
        let weak = self.self_weak.borrow().clone();
        let (tx, rx) = std::sync::mpsc::channel();
        match self.recorder.start_async(options, move |result| {
            let _ = tx.send(result);
        }) {
            Ok(_) => {
                self.refresh_recording_ui();
                gtk::glib::timeout_add_local(
                    std::time::Duration::from_millis(25),
                    move || match rx.try_recv() {
                        Ok(result) => {
                            if let Some(view) = weak.upgrade() {
                                view.refresh_recording_ui();
                                if let Err(error) = result
                                    && error != crate::recorder::RECORDING_START_CANCELLED
                                {
                                    view.show_toast("Recording failed", &error);
                                }
                            }
                            gtk::glib::ControlFlow::Break
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            gtk::glib::ControlFlow::Continue
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            if let Some(view) = weak.upgrade() {
                                view.refresh_recording_ui();
                            }
                            gtk::glib::ControlFlow::Break
                        }
                    },
                );
            }
            Err(error) => self.show_toast("Recording failed", &error),
        }
    }

    fn start_recording_from_capture(
        &self,
        capture: &crate::screenshot::CapturedScreenshot,
        rect: Option<(i32, i32, i32, i32)>,
    ) {
        let capture_width = capture.width;
        let capture_height = capture.height;
        let weak = self.self_weak.borrow().clone();
        gtk::glib::spawn_future_local(async move {
            let result = gtk::gio::spawn_blocking(crate::recorder::list_outputs).await;
            let Some(view) = weak.upgrade() else {
                return;
            };
            let outputs = match result {
                Ok(Ok(outputs)) => outputs,
                Ok(Err(error)) => {
                    view.show_toast("Recording unavailable", &error);
                    return;
                }
                Err(_) => {
                    view.show_toast("Recording unavailable", "Could not query outputs.");
                    return;
                }
            };
            let Some(output) = crate::recorder::select_output_for_capture(
                &outputs,
                capture_width,
                capture_height,
            ) else {
                view.show_toast(
                    "Recording unavailable",
                    "The capture daemon reported no outputs.",
                );
                return;
            };
            let prefs = crate::recorder::load_preferences();
            let target = match rect {
                Some((x, y, width, height)) => crate::recorder::RecordTarget::Region {
                    output: output.name,
                    x,
                    y,
                    width: width.max(0) as u32,
                    height: height.max(0) as u32,
                },
                None => crate::recorder::RecordTarget::Full(output.name),
            };
            view.start_recording_options(crate::recorder::RecordingOptions {
                target,
                fps: 60,
                include_cursor: true,
                audio: prefs.audio,
                encoder: prefs.encoder,
            });
        });
    }

    fn start_recording_tick(&self) {
        let weak = self.self_weak.borrow().clone();
        let source =
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(500), move || {
                let Some(view) = weak.upgrade() else {
                    return gtk::glib::ControlFlow::Break;
                };
                view.refresh_recording_ui();
                gtk::glib::ControlFlow::Continue
            });
        *self.recording_tick.borrow_mut() = Some(source);
    }

    fn refresh_recording_ui(&self) {
        let snapshot = self.recorder.snapshot();
        if snapshot.recording {
            self.recording_was_active.set(true);
            self.panel.set_recording(Some(snapshot.elapsed_secs));
            self.island.set_recording(Some(snapshot.elapsed_secs));
        } else if snapshot.starting || snapshot.stopping {
            self.panel.set_recording(None);
            self.island.set_recording(None);
        } else {
            self.panel.set_recording(None);
            self.island.set_recording(None);
            if self.recording_was_active.replace(false) {
                if let Some(error) = &snapshot.last_error {
                    self.show_toast("Recording failed", error);
                } else if let Some(path) = snapshot.last {
                    self.show_recording_saved_toast(&path);
                }
            }
        }
    }

    fn show_recording_saved_toast(&self, path: &Path) {
        let target = path.to_path_buf();
        let body = format!("{} · ready to play", path.display());
        let weak_revealer = self.revealers.toast.downgrade();
        let weak_toast = self.toast.widget().downgrade();
        let weak_view = self.self_weak.borrow().clone();
        let weak_dismiss = self.self_weak.borrow().clone();
        self.toast.show_with_actions(
            "Recording Saved",
            &body,
            &[
                ("open-folder".to_string(), "Open Folder".to_string()),
                ("play".to_string(), "Play".to_string()),
            ],
            move |_, action| {
                let target = target.clone();
                let weak_view = weak_view.clone();
                if let Some(view) = weak_view.upgrade() {
                    view.hide_toast();
                    view.sync_native_windows();
                }
                match action {
                    "open-folder" => {
                        eprintln!("delima-shell: Open Folder clicked for {}", target.display());
                        crate::screenshot::open_folder(&target);
                    }
                    "play" => crate::screenshot::play_file(&target),
                    _ => {}
                }
            },
            move || {
                if let Some(view) = weak_dismiss.upgrade() {
                    view.hide_toast();
                    return;
                }
                if let Some(revealer) = weak_revealer.upgrade() {
                    revealer.set_can_target(false);
                    revealer.set_reveal_child(false);
                }
                if let Some(toast) = weak_toast.upgrade() {
                    toast.set_can_target(false);
                }
            },
            6_000,
        );
        self.set_toast_targetable(true);
        self.revealers.toast.set_reveal_child(true);
        self.sync_native_windows();
    }

    /// Adopts a compositor screenshot capture and finishes or opens the picker.
    pub fn handle_screenshot_captured(&self, width: u32, height: u32, path: PathBuf, region: bool) {
        let record_region = self.recording_overlay_region.replace(false);
        if width == 0 || height == 0 {
            self.show_toast(
                "Screenshot failed",
                "The compositor returned an empty capture.",
            );
            return;
        }
        let capture = match crate::screenshot::CapturedScreenshot::load(&path, width, height) {
            Ok(capture) => capture,
            Err(error) => {
                self.show_toast("Screenshot failed", &error);
                return;
            }
        };
        if region {
            self.open_screenshot_overlay(Rc::new(capture), record_region);
        } else if record_region {
            self.start_recording_from_capture(&capture, None);
        } else {
            self.finish_screenshot(&capture, None);
        }
    }

    fn open_screenshot_overlay(
        &self,
        capture: Rc<crate::screenshot::CapturedScreenshot>,
        record_region: bool,
    ) {
        if self.screenshot_open() {
            self.close_screenshot_overlay();
        }
        let weak = self.self_weak.borrow().clone();
        let on_capture = {
            let weak = weak.clone();
            let capture = capture.clone();
            move |choice| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if record_region {
                    view.close_screenshot_overlay();
                    match choice {
                        crate::screenshot::CaptureChoice::Full => {
                            view.start_recording_from_capture(&capture, None)
                        }
                        crate::screenshot::CaptureChoice::Region(rect) => {
                            view.start_recording_from_capture(&capture, Some(rect))
                        }
                    }
                    return;
                }
                match choice {
                    crate::screenshot::CaptureChoice::Full => {
                        view.finish_screenshot(&capture, None)
                    }
                    crate::screenshot::CaptureChoice::Region(rect) => {
                        view.finish_screenshot(&capture, Some(rect));
                    }
                }
            }
        };
        let on_cancel = {
            let weak = weak.clone();
            move || {
                if let Some(view) = weak.upgrade() {
                    view.close_screenshot_overlay();
                }
            }
        };
        let overlay = crate::screenshot::ScreenshotOverlay::new(
            &capture.texture,
            capture.width,
            capture.height,
            on_capture,
            on_cancel,
        );
        *self.screenshot_overlay.borrow_mut() = Some(overlay.clone());
        self.present_screenshot_widget(&overlay);
        self.sync_native_windows();
    }

    fn present_screenshot_widget(&self, overlay: &Rc<crate::screenshot::ScreenshotOverlay>) {
        #[cfg(feature = "layer-shell")]
        if self.native {
            self.present_native_screenshot(overlay);
            return;
        }
        self.root.add_overlay(overlay.widget());
        overlay.widget().set_visible(true);
        overlay.widget().grab_focus();
    }

    #[cfg(feature = "layer-shell")]
    fn present_native_screenshot(&self, overlay: &Rc<crate::screenshot::ScreenshotOverlay>) {
        use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

        // Attach the picker to the same GApplication as the shell surfaces:
        // an unassociated toplevel can let GApplication drop its hold or
        // destabilize the layer-shell session when the picker closes.
        let application = self
            .native_windows
            .borrow()
            .as_ref()
            .and_then(|windows| windows.panel_window.application());
        let mut builder = gtk::Window::builder().decorated(false);
        if let Some(application) = application.as_ref() {
            builder = builder.application(application);
        }
        let window = builder.build();
        window.add_css_class("delima-layer");
        window.add_css_class("delima-native");
        window.set_child(Some(overlay.widget()));
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
            window.set_margin(edge, 0);
        }
        window.set_exclusive_zone(-1);
        window.set_keyboard_mode(KeyboardMode::Exclusive);
        window.set_namespace(Some("delima-screenshot"));

        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = self.self_weak.borrow().clone();
        key.connect_key_pressed(move |_, keyval, _, _| {
            if let Some(view) = weak.upgrade() {
                view.handle_screenshot_key(keyval)
            } else {
                gtk::glib::Propagation::Proceed
            }
        });
        window.add_controller(key);
        window.present();
        overlay.widget().grab_focus();
        *self.screenshot_window.borrow_mut() = Some(window);
    }

    fn close_screenshot_overlay(&self) {
        let overlay = self.screenshot_overlay.borrow_mut().take();
        if let Some(overlay) = overlay {
            #[cfg(feature = "layer-shell")]
            if self.native {
                if let Some(window) = self.screenshot_window.borrow_mut().take() {
                    use gtk4_layer_shell::{KeyboardMode, LayerShell};
                    window.set_keyboard_mode(KeyboardMode::None);
                    window.set_child(None::<&gtk::Widget>);
                    window.close();
                }
            } else if overlay.widget().parent().is_some() {
                self.root.remove_overlay(overlay.widget());
            }
            #[cfg(not(feature = "layer-shell"))]
            if overlay.widget().parent().is_some() {
                self.root.remove_overlay(overlay.widget());
            }
        }
        self.sync_native_windows();
    }

    fn handle_screenshot_key(&self, keyval: gtk::gdk::Key) -> gtk::glib::Propagation {
        if !self.screenshot_open() {
            return gtk::glib::Propagation::Proceed;
        }
        match keyval {
            gtk::gdk::Key::Escape => {
                self.close_screenshot_overlay();
                gtk::glib::Propagation::Stop
            }
            gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter => {
                if let Some(overlay) = self.screenshot_overlay.borrow().clone() {
                    let _ = overlay.complete_current();
                }
                gtk::glib::Propagation::Stop
            }
            // Modal while the region picker is visible: never let a stray
            // shortcut reach the shell behind the frozen frame.
            _ => gtk::glib::Propagation::Stop,
        }
    }

    fn finish_screenshot(
        &self,
        capture: &crate::screenshot::CapturedScreenshot,
        rect: Option<(i32, i32, i32, i32)>,
    ) {
        let texture = match rect {
            Some(rect) => match capture.cropped_texture(rect) {
                Ok((texture, _, _)) => texture,
                Err(error) => {
                    self.close_screenshot_overlay();
                    self.show_toast("Screenshot failed", &error);
                    return;
                }
            },
            None => capture.texture.clone(),
        };
        self.close_screenshot_overlay();
        let auto_copy = delima_ipc::prefs::get("screenshot_auto_copy", "true") == "true";
        match crate::screenshot::save_texture(&texture) {
            Ok(path) => {
                if auto_copy {
                    self.copy_screenshot(&path, &texture);
                }
                self.show_screenshot_toast(&path, &texture, auto_copy);
                self.cue(SoundEvent::ScreenCapture);
            }
            Err(error) => {
                if auto_copy {
                    crate::screenshot::copy_texture(&texture);
                }
                self.show_toast("Screenshot failed", &error);
            }
        }
    }

    fn copy_screenshot(&self, path: &Path, texture: &gtk::gdk::Texture) {
        if self.bridge.connected() && let Some(path) = path.to_str() {
            self.bridge.send(delima_ipc::Command::SetClipboardPng(path.into()));
        } else {
            crate::screenshot::copy_texture(texture);
        }
    }

    fn show_screenshot_toast(&self, path: &Path, texture: &gtk::gdk::Texture, auto_copy: bool) {
        let target = path.to_path_buf();
        let texture = (!auto_copy).then(|| texture.clone());
        let body = if auto_copy {
            format!("{} · copied to clipboard", path.display())
        } else {
            path.display().to_string()
        };
        let mut actions = vec![("open-folder".into(), "Open Folder".into())];
        if !auto_copy {
            actions.insert(0, ("copy".into(), "Copy to Clipboard".into()));
        }
        let weak_revealer = self.revealers.toast.downgrade();
        let weak_toast = self.toast.widget().downgrade();
        let weak_view = self.self_weak.borrow().clone();
        let weak_dismiss = self.self_weak.borrow().clone();
        self.toast.show_with_actions(
            "Screenshot saved",
            &body,
            &actions,
            move |_, action| {
                if action == "copy" {
                    if let (Some(view), Some(texture)) = (weak_view.upgrade(), texture.as_ref()) {
                        view.copy_screenshot(&target, texture);
                        view.hide_toast();
                    }
                    return;
                }
                if action != "open-folder" {
                    return;
                }
                // Hide the toast before launching so it cannot linger over the
                // file manager or race the new window for focus.
                if let Some(view) = weak_view.upgrade() {
                    view.hide_toast();
                    view.sync_native_windows();
                }
                eprintln!("delima-shell: Open Folder clicked for {}", target.display());
                crate::screenshot::open_folder(&target);
            },
            move || {
                if let Some(view) = weak_dismiss.upgrade() {
                    view.hide_toast();
                    return;
                }
                if let Some(revealer) = weak_revealer.upgrade() {
                    revealer.set_can_target(false);
                    revealer.set_reveal_child(false);
                }
                if let Some(toast) = weak_toast.upgrade() {
                    toast.set_can_target(false);
                }
            },
            5_000,
        );
        self.set_toast_targetable(true);
        self.revealers.toast.set_reveal_child(true);
        self.sync_native_windows();
    }

    /// The shared compositor connection.
    #[must_use]
    pub fn bridge(&self) -> &Bridge {
        &self.bridge
    }

    /// Keeps the panel dots and the drawer strip in step with the model.
    fn refresh_workspace_indicators(&self) {
        self.panel
            .set_workspace(self.pins.workspace(), self.pins.workspace_count());
        self.panel.set_active_workspace(self.pins.workspace() + 1);
    }

    /// Asks the compositor to focus a running app, or to start it.
    ///
    /// This is what a taskbar click means. The compositor answers with
    /// [`delima_ipc::Command::Launch`] when nothing of that app is running, so
    /// the actual start happens in [`Self::launch_app_exec`] — sending
    /// `LaunchOrFocus` again from there would loop forever.
    pub fn launch_app(&self, app_id: &str) {
        if self.bridge.connected() {
            self.bridge
                .send(delima_ipc::Command::LaunchOrFocus(app_id.to_string()));
            return;
        }
        // Standalone preview: there is no compositor to answer, so start it.
        self.launch_app_exec(app_id);
    }

    /// Starts a desktop app by id, without asking the compositor first.
    ///
    /// Called when the compositor has already decided that no window of this
    /// app exists. Resolution order: the pinned entries, every installed
    /// desktop entry, then the id itself as a program name, which is how a
    /// binary app id (`delima-settings`) launches.
    pub fn launch_app_exec(&self, app_id: &str) {
        let Some(exec) = self.launch_command(app_id) else {
            eprintln!("delima-shell: no desktop entry or program matches `{app_id}`");
            return;
        };
        let app = self.launch_metadata(app_id, &exec);
        self.spawn_launch(&app, &exec);
    }

    /// Launches a resolved desktop app from a shell surface (the Launcher).
    pub fn launch_desktop_app(&self, app: &DesktopApp) {
        self.spawn_launch(app, &app.exec);
    }

    /// App metadata for an id the compositor asked us to launch.
    fn launch_metadata(&self, app_id: &str, exec: &str) -> DesktopApp {
        let matches = |app: &&DesktopApp| {
            delima_ipc::app_ids_match(&app.id, app_id) || app.id.eq_ignore_ascii_case(app_id)
        };
        if let Some(app) = self.pins.pinned().iter().find(matches).cloned() {
            return app;
        }
        if let Some(app) = self.apps.iter().find(matches).cloned() {
            return app;
        }
        DesktopApp {
            name: app_id.to_string(),
            icon: "application-x-executable-symbolic".into(),
            exec: exec.to_string(),
            id: app_id.to_string(),
            wm_class: None,
        }
    }

    /// Spawns `exec` and tracks a launch token while a compositor is connected.
    ///
    /// A standalone preview has no compositor to draw a placeholder or answer
    /// `LaunchMapped`, so it keeps the direct-spawn behavior with no timer.
    fn spawn_launch(&self, app: &DesktopApp, exec: &str) {
        if !self.bridge.connected() {
            if let Err(error) = crate::desktop_apps::launch_exec(exec) {
                eprintln!("delima-shell: failed to launch {}: {error}", app.name);
            }
            return;
        }
        let workspace = self.pins.workspace() + 1;
        let now = std::time::Instant::now();
        let token = {
            let mut launches = self.launches.borrow_mut();
            launches.set_motion(self.theme.window_animation(), appearance_reduced_motion());
            launches.begin_at(
                app.id.clone(),
                app.name.clone(),
                app.icon.clone(),
                workspace,
                now,
            )
        };
        let icon_file = write_launch_icon_file(&app.icon, token);
        let icon_hint = icon_file.as_ref().map_or_else(
            || app.icon.clone(),
            |path| path.to_string_lossy().into_owned(),
        );
        self.launches
            .borrow_mut()
            .set_icon(token, icon_hint.clone(), icon_file);
        self.bridge.send(delima_ipc::Command::LaunchPending {
            token,
            app_id: app.id.clone(),
            name: app.name.clone(),
            icon: icon_hint,
            workspace,
        });
        if let Err(error) = crate::desktop_apps::launch_exec(exec) {
            eprintln!("delima-shell: failed to launch {}: {error}", app.name);
            self.retire_launch(token, true);
            return;
        }
        self.schedule_launch_tick();
    }

    /// Handles the compositor reporting the launched window's final geometry.
    pub fn launch_mapped(&self, token: u64, _x: i32, _y: i32, _w: i32, _h: i32) {
        let outcome = self
            .launches
            .borrow_mut()
            .on_mapped(token, std::time::Instant::now());
        match outcome {
            crate::launch_placeholder::MapOutcome::CancelledBeforeShow(icon_file)
            | crate::launch_placeholder::MapOutcome::Finished(icon_file) => {
                if let Some(path) = icon_file {
                    let _ = std::fs::remove_file(path);
                }
            }
            crate::launch_placeholder::MapOutcome::Morphing { .. }
            | crate::launch_placeholder::MapOutcome::Unknown => {}
        }
        self.schedule_launch_tick();
    }

    /// Handles the compositor cancelling a launch attempt (focus/timeout).
    pub fn launch_cancelled(&self, token: u64) {
        self.retire_launch(token, false);
    }

    /// Drops a token, removes its temporary icon file, and optionally tells the
    /// compositor.
    fn retire_launch(&self, token: u64, notify: bool) {
        if let Some(entry) = self.launches.borrow_mut().cancel(token)
            && let Some(path) = entry.icon_file
        {
            let _ = std::fs::remove_file(path);
        }
        if notify && self.bridge.connected() {
            self.bridge
                .send(delima_ipc::Command::LaunchCancelled { token });
        }
        self.schedule_launch_tick();
    }

    /// Advances launch timers: timeout cancellation and morph-finish cleanup.
    fn tick_launches(&self) {
        let events = self.launches.borrow_mut().tick(std::time::Instant::now());
        for event in events {
            match event {
                crate::launch_placeholder::Event::Show(_) => {}
                crate::launch_placeholder::Event::Timeout { token, icon_file } => {
                    if let Some(path) = icon_file {
                        let _ = std::fs::remove_file(path);
                    }
                    if self.bridge.connected() {
                        self.bridge
                            .send(delima_ipc::Command::LaunchCancelled { token });
                    }
                }
                crate::launch_placeholder::Event::MorphFinished { icon_file, .. } => {
                    if let Some(path) = icon_file {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
        }
        self.schedule_launch_tick();
    }

    /// Arms one one-shot timer for the earliest pending launch deadline.
    fn schedule_launch_tick(&self) {
        if let Some(source) = self.launch_tick.borrow_mut().take() {
            source.remove();
        }
        let now = std::time::Instant::now();
        let Some(deadline) = self.launches.borrow().next_deadline(now) else {
            return;
        };
        let delay = deadline
            .saturating_duration_since(now)
            .max(std::time::Duration::from_millis(1));
        let weak = self.self_weak.borrow().clone();
        let slot = self.launch_tick.clone();
        let source = gtk::glib::timeout_add_local_once(delay, move || {
            *slot.borrow_mut() = None;
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.tick_launches();
        });
        *self.launch_tick.borrow_mut() = Some(source);
    }

    /// The `Exec` line to run for `app_id`, if the id resolves at all.
    ///
    /// Pure apart from the final `PATH` probe, so the resolution order is
    /// unit-tested directly.
    #[must_use]
    pub fn launch_command(&self, app_id: &str) -> Option<String> {
        resolve_launch_command(&self.pins.pinned(), &self.apps, app_id)
    }

    /// Applies a shell event and refreshes the UI when the mode or tray page changed.
    pub fn apply(&self, event: ShellEvent) {
        if let ShellEvent::FullscreenEdgeLock(locked) = event {
            self.fullscreen_edge_lock_changed(locked);
            return;
        }
        let changed = {
            let mut state = self.state.borrow_mut();
            state.handle(event).changed()
        };
        if self.desktop_blocked() != self.desktop_paused.get() {
            self.sync_desktop();
        }
        if changed {
            match self.active_tray() {
                Some(page) => self.tray_popover.set_page(page),
                // Every close path (Escape, scrim click, another page) stops
                // the Calendar's one-second timer here.
                None => self.tray_popover.suspend(),
            }
            self.update_mode_ui();
            // A freshly shown picker takes the keyboard, so Up/Down/Enter work
            // without a first click.
            if self.active_tray() == Some(TrayPage::Clipboard) {
                self.tray_popover.focus_clipboard();
            }
        }
    }

    fn update_mode_ui(&self) {
        let mode = self.mode();
        let drawer = mode.drawer_open();
        let ws_overview = mode.workspace_overview_open();
        let peek = mode == ShellMode::FullscreenPeek;
        let active_tray = self.active_tray();
        let quick = active_tray.is_some();
        let side_panel = self.side_panel_open();
        if mode != ShellMode::Normal {
            // The taskbar's hover preview belongs to the desktop panel only;
            // close it before switching to the island/overlay/hidden bar so a
            // stale popup cannot cover or block the new surface.
            self.panel.dismiss_window_preview();
        }

        self.revealers
            .panel
            .set_reveal_child(matches!(mode, ShellMode::Normal | ShellMode::Drawer));
        self.revealers
            .panel
            .set_can_target(matches!(mode, ShellMode::Normal | ShellMode::Drawer));
        self.revealers.bottom_island.set_reveal_child(peek);
        self.revealers.bottom_island.set_can_target(peek);
        // Send `LayerState { overlay: true, .. }` before requesting thumbnails
        // so a compositor coming from fullscreen is already in overlay mode
        // when it handles `RequestThumbnails`.
        self.sync_native_windows();
        self.set_overview_open(ws_overview);
        self.revealers.drawer.set_reveal_child(drawer);
        self.revealers.drawer.set_can_target(drawer);
        self.revealers.ws_overview.set_reveal_child(ws_overview);
        self.revealers.ws_overview.set_can_target(ws_overview);
        self.revealers.scrim.set_visible(drawer || ws_overview);
        self.revealers.scrim.set_can_target(drawer || ws_overview);

        if !self.native {
            // Calendar and the clipboard picker sit on the left so they never
            // cover the indicators that opened them; Wi-Fi, Bluetooth, Audio
            // and Power hug the right-hand tray cluster.
            let align = match active_tray {
                Some(TrayPage::Calendar | TrayPage::Clipboard) => Align::Start,
                Some(TrayPage::Wifi | TrayPage::Bluetooth | TrayPage::Audio | TrayPage::Power)
                | None => Align::End,
            };
            self.revealers.quick.set_halign(align);
            if align == Align::Start {
                self.revealers.quick.set_margin_start(10);
                self.revealers.quick.set_margin_end(0);
            } else {
                self.revealers.quick.set_margin_start(0);
                self.revealers.quick.set_margin_end(10);
            }
            self.revealers.quick.set_reveal_child(quick);
            self.revealers.quick.set_can_target(quick);
            self.revealers.side_panel.set_reveal_child(side_panel);
            self.revealers.side_panel.set_can_target(side_panel);
            self.revealers.side_panel.set_margin_bottom(
                if matches!(mode, ShellMode::Normal | ShellMode::Drawer) {
                    48
                } else {
                    10
                },
            );
            let scrim_active = quick || side_panel;
            self.revealers.quick_scrim.set_visible(scrim_active);
            self.revealers.quick_scrim.set_can_target(scrim_active);
        }

        // The toast always stays bottom-right and slides up; only its bottom
        // margin follows the mode's chrome. Natively the toast has its own
        // layer surface and the placement is applied there instead.
        if !self.native {
            let placement = toast_placement(mode, self.config.panel_height());
            self.apply_preview_toast_placement(placement);
        }

        // A state update while a toast is already visible must never wipe it
        // (e.g. taking a screenshot while the Launcher is open): the toast is
        // re-anchored to Bottom | Right by the placement above and stays usable.

        // Never let the desktop placeholder text sit behind overlay content.
        self.placeholder
            .set_opacity(if drawer || ws_overview { 0.0 } else { 1.0 });
        self.placeholder.set_can_target(!drawer && !ws_overview);

        self.syncing_switch.set(true);
        self.fullscreen_switch
            .set_active(self.state.borrow().in_fullscreen() || mode.fullscreen());
        self.syncing_switch.set(false);

        if drawer {
            self.drawer.focus_search();
        } else {
            self.drawer.clear_search();
        }
    }

    /// Builds the preview-only HUD chip row.
    fn build_hud(&self, weak: &Weak<Self>) -> GtkBox {
        let hud = glass_box(Orientation::Horizontal, 8, "tupai-preview-hud");
        hud.set_halign(Align::Start);
        hud.set_valign(Align::Start);
        hud.set_margin_start(12);
        hud.set_margin_top(12);

        let drawer = Button::with_label("Ctrl+Space");
        drawer.set_tooltip_text(Some("Open the drawer"));
        drawer.update_property(&[gtk::accessible::Property::Label("Open the drawer")]);
        {
            let weak = weak.clone();
            drawer.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.toggle_drawer();
                }
            });
        }
        hud.append(&drawer);

        let fullscreen_label = label("Fullscreen", Some("tupai-caption"));
        fullscreen_label.set_valign(Align::Center);
        hud.append(&fullscreen_label);
        {
            let weak = weak.clone();
            let syncing = self.syncing_switch.clone();
            self.fullscreen_switch.connect_toggled(move |active| {
                if syncing.get() {
                    return;
                }
                if let Some(view) = weak.upgrade() {
                    view.apply(if active {
                        ShellEvent::ToggleFullscreen
                    } else {
                        ShellEvent::ExitFullscreen
                    });
                }
            });
        }
        hud.append(self.fullscreen_switch.widget());

        let notify = icon_button("dialog-information-symbolic", "Send test notification");
        {
            let weak = weak.clone();
            notify.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.test_notification();
                }
            });
        }
        hud.append(&notify);

        let rss = label("", Some("tupai-caption"));
        hud.append(&rss);
        gtk::glib::timeout_add_seconds_local(2, move || {
            if let Some(mb) = crate::resources::rss_mb() {
                rss.set_label(&format!("{mb:.0} MB"));
            }
            gtk::glib::ControlFlow::Continue
        });

        hud
    }

    /// Connects the shell's interactive pieces.
    fn wire(&self, weak: &Weak<Self>, close_slot: CallbackSlot) {
        // Drawer self-close (Esc inside it, or after launching an app).
        {
            let weak = weak.clone();
            *close_slot.borrow_mut() = Some(Box::new(move || {
                if let Some(view) = weak.upgrade() {
                    view.apply(ShellEvent::Escape);
                }
            }));
        }

        // Tray/clock item click opens or switches the reusable Tray Popover.
        {
            let weak = weak.clone();
            self.panel.set_indicators(move |page| {
                if let Some(view) = weak.upgrade() {
                    view.apply(ShellEvent::ToggleTray(page));
                }
            });
        }

        // Far-right panel button & Fullscreen Island button toggle Side Panel.
        {
            let weak = weak.clone();
            self.panel.set_sidepanel_click(move || {
                if let Some(view) = weak.upgrade() {
                    view.apply(ShellEvent::ToggleSidePanel);
                }
            });
        }
        // Keyboard indicator: primary click always toggles; non-primary
        // buttons feed the optional configurable mouse trigger.
        {
            let click_weak = weak.clone();
            self.panel.set_osk_click(move || {
                if let Some(view) = click_weak.upgrade() {
                    view.toggle_osk();
                }
            });
            let pointer_weak = weak.clone();
            self.panel.set_osk_pointer_click(move |button| {
                if let Some(view) = pointer_weak.upgrade() {
                    view.handle_osk_pointer_button(button);
                }
            });
        }
        // Panel quick control: click is a full screenshot; the right-click
        // menu offers Screenshot/Record Full & Region plus DELIMA Capture.
        {
            let weak = weak.clone();
            self.panel.set_screenshot_click(move |region| {
                if let Some(view) = weak.upgrade() {
                    if region {
                        view.take_region_screenshot();
                    } else {
                        view.take_screenshot();
                    }
                }
            });
        }
        {
            let weak = weak.clone();
            self.panel.set_record_click(move |region| {
                if let Some(view) = weak.upgrade() {
                    if region {
                        view.take_region_recording();
                    } else {
                        view.start_full_recording();
                    }
                }
            });
        }
        {
            let weak = weak.clone();
            self.panel.set_open_capture_click(move || {
                if let Some(view) = weak.upgrade()
                    && let Err(error) = crate::recorder::launch_capture_app()
                {
                    view.show_toast("DELIMA Capture unavailable", &error);
                }
            });
        }
        {
            let weak = weak.clone();
            self.panel.set_recording_stop_click(move || {
                if let Some(view) = weak.upgrade() {
                    view.stop_recording();
                }
            });
        }
        {
            let weak = weak.clone();
            self.island.set_recording_stop_click(move || {
                if let Some(view) = weak.upgrade() {
                    view.stop_recording();
                }
            });
        }
        {
            let weak = weak.clone();
            self.island.set_sidepanel_click(move || {
                if let Some(view) = weak.upgrade() {
                    view.apply(ShellEvent::ToggleSidePanel);
                }
            });
        }
        {
            let weak = weak.clone();
            self.island.set_edge_lock_click(move || {
                if let Some(view) = weak.upgrade() {
                    view.bridge
                        .send(delima_ipc::Command::ToggleFullscreenEdgeLock);
                }
            });
        }
        // Fullscreen Island: Clipboard History above the island.
        {
            let weak = weak.clone();
            self.island.set_clipboard_click(move || {
                if let Some(view) = weak.upgrade() {
                    view.toggle_clipboard();
                }
            });
        }
        // Fullscreen Island: clicking workspace dots opens Workspace Overview;
        // scrolling anywhere on the island pans workspaces identically to Panel.
        {
            let clicked = weak.clone();
            self.island.set_workspace_overview_click(move || {
                if let Some(view) = clicked.upgrade() {
                    view.apply(ShellEvent::ToggleWorkspaceOverview);
                }
            });
            let panned = weak.clone();
            self.island.set_pan_scroll(move |delta| {
                if let Some(view) = panned.upgrade() {
                    view.bridge.send(delima_ipc::Command::PanWorkspace(delta));
                }
            });
            let stepped = weak.clone();
            self.island.set_workspace_scroll(move |step| {
                let Some(view) = stepped.upgrade() else {
                    return;
                };
                if let Some(target) = step_workspace_ring(&view.pins, step) {
                    view.refresh_workspace_indicators();
                    view.bridge
                        .send(delima_ipc::Command::SwitchWorkspace(target));
                }
            });
            let seeking = weak.clone();
            self.island.set_camera_seek(move |permille| {
                if let Some(view) = seeking.upgrade() {
                    let count = view.pins.workspace_count().max(1);
                    let active_idx = ((f64::from(permille) / 1000.0).round() as usize) % count;
                    view.pins.set_workspace(active_idx);
                    view.panel.set_active_workspace(active_idx + 1);
                    view.island.set_camera_pos(permille, active_idx, count);
                    view.bridge
                        .send(delima_ipc::Command::SetCameraPos(permille));
                }
            });
            // The island's speaker opens the same Audio page as the panel's.
            let audio = weak.clone();
            self.island.set_audio_click(move || {
                if let Some(view) = audio.upgrade() {
                    view.apply(ShellEvent::ToggleTray(TrayPage::Audio));
                }
            });
            let volumes = weak.clone();
            self.island.set_volume_change(move |percent| {
                if let Some(view) = volumes.upgrade() {
                    // Volume and mute are separate writes: scrolling a muted
                    // sink changes its level and leaves the mute flag alone.
                    view.runtime.set_volume(percent);
                    view.show_volume_osd();
                    view.cue(SoundEvent::AudioVolumeChange);
                }
            });
        }

        // Hover-scroll on the speaker icon adjusts volume and shows OSD.
        {
            let weak = weak.clone();
            self.panel.set_volume_scroll(move |delta| {
                if let Some(view) = weak.upgrade()
                    && let Some(percent) = view.quick_state.step_volume(delta)
                {
                    view.runtime.set_volume(percent);
                    view.show_volume_osd();
                    view.cue(SoundEvent::AudioVolumeChange);
                }
            });
        }

        // Plain vertical/horizontal wheel scroll on the workspace pill snaps per workspace across the ring.
        {
            let weak = weak.clone();
            self.panel.set_workspace_scroll(move |step| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if let Some(target) = step_workspace_ring(&view.pins, step) {
                    view.refresh_workspace_indicators();
                    view.bridge
                        .send(delima_ipc::Command::SwitchWorkspace(target));
                }
            });
        }

        // The workspace indicator's middle-click and the overview's Center
        // Workspace button dispatch the same compositor command.
        {
            let snap = self.ws_overview.snap_action();
            self.island.set_workspace_snap(move || snap());
        }
        {
            let snap = self.ws_overview.snap_action();
            self.panel.set_workspace_snap(move || snap());
        }
        // Clicking the workspace indicator on the panel toggles Workspace Overview.
        {
            let weak = weak.clone();
            self.panel.set_workspace_overview_click(move || {
                if let Some(view) = weak.upgrade() {
                    view.apply(ShellEvent::ToggleWorkspaceOverview);
                }
            });
        }

        // Plain click fallback (unused when overview handler is installed).
        {
            let weak = weak.clone();
            self.panel.set_workspace_click(move |index| {
                if let Some(view) = weak.upgrade() {
                    view.pins.set_workspace(index);
                    view.refresh_workspace_indicators();
                    view.bridge
                        .send(delima_ipc::Command::SwitchWorkspace(index + 1));
                }
            });
        }

        // Smooth touchpad scroll or pointer drag across the workspace pill seeks continuously.
        {
            let weak = weak.clone();
            self.panel.set_camera_seek(move |permille| {
                if let Some(view) = weak.upgrade() {
                    let count = view.pins.workspace_count().max(1);
                    let active_idx = ((f64::from(permille) / 1000.0).round() as usize) % count;
                    view.pins.set_workspace(active_idx);
                    view.panel.set_active_workspace(active_idx + 1);
                    view.island.set_camera_pos(permille, active_idx, count);
                    view.bridge
                        .send(delima_ipc::Command::SetCameraPos(permille));
                }
            });
        }

        // Keyboard layout pill click cycles to the next layout.
        {
            let weak = weak.clone();
            self.panel.set_layout_click(move || {
                if let Some(view) = weak.upgrade() {
                    view.bridge.send(delima_ipc::Command::SwitchKeyboardLayout);
                }
            });
        }

        // Scrolling the bare panel chrome pans the continuous workspace strip,
        // so the taskbar scrolls the desktop exactly like the wallpaper does.
        {
            let weak = weak.clone();
            self.panel.set_pan_scroll(move |delta| {
                if let Some(view) = weak.upgrade() {
                    view.bridge.send(delima_ipc::Command::PanWorkspace(delta));
                }
            });
        }

        // Keep panel volume and Bluetooth indicators synced with QuickState.
        self.panel.set_volume_display(
            self.quick_state.volume_icon(),
            self.quick_state.volume_percent(),
            self.quick_state.is_muted(),
        );
        self.panel.set_bluetooth_display(
            self.quick_state.bt_available(),
            self.quick_state.bt_powered(),
        );
        {
            let weak = weak.clone();
            self.quick_state.connect_changed(move || {
                if let Some(view) = weak.upgrade() {
                    view.panel.set_volume_display(
                        view.quick_state.volume_icon(),
                        view.quick_state.volume_percent(),
                        view.quick_state.is_muted(),
                    );
                    view.panel.set_bluetooth_display(
                        view.quick_state.bt_available(),
                        view.quick_state.bt_powered(),
                    );
                }
            });
        }

        // Clicking the scrim outside the drawer closes the full overlay.
        {
            let weak = weak.clone();
            let click = gtk::GestureClick::new();
            click.connect_released(move |_, _, _, _| {
                if let Some(view) = weak.upgrade() {
                    view.apply(ShellEvent::Escape);
                }
            });
            self.revealers.scrim.add_controller(click);
        }

        // Preview-mode click outside the Quick Popover or Side Panel closes them.
        {
            let weak = weak.clone();
            let click = gtk::GestureClick::new();
            click.connect_pressed(move |_, _, _, _| {
                if let Some(view) = weak.upgrade() {
                    view.apply(ShellEvent::CloseQuick);
                    view.apply(ShellEvent::CloseSidePanel);
                }
            });
            self.revealers.quick_scrim.add_controller(click);
        }

        // Clicking the panel outside the relevant triggers dismisses active overlays.
        // While Workspace Overview owns the screen, every panel click only
        // dismisses the overview: claiming the sequence keeps the press/release
        // from activating the panel control underneath.
        {
            let weak = weak.clone();
            let click = gtk::GestureClick::new();
            click.set_name(Some("tupai-panel-overlay-dismiss"));
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            click.connect_pressed(move |gesture, _, x, y| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if view.mode().workspace_overview_open() {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    view.apply(ShellEvent::CloseWorkspaceOverview);
                    return;
                }
                if !view.quick_open() && !view.side_panel_open() {
                    return;
                }
                let picked = view.panel.widget().pick(x, y, gtk::PickFlags::DEFAULT);
                if view.quick_open()
                    && !picked
                        .as_ref()
                        .is_some_and(|w| view.panel.is_tray_trigger(w))
                {
                    view.apply(ShellEvent::CloseQuick);
                }
                if view.side_panel_open()
                    && !picked
                        .as_ref()
                        .is_some_and(|w| view.panel.is_sidepanel_trigger(w))
                {
                    view.apply(ShellEvent::CloseSidePanel);
                }
            });
            self.panel.widget().add_controller(click);
        }

        // Re-focus SearchEntry once the drawer finishes mapping/revealing.
        {
            let weak = weak.clone();
            self.revealers
                .drawer
                .connect_child_revealed_notify(move |rev| {
                    if rev.is_child_revealed()
                        && let Some(view) = weak.upgrade()
                        && view.mode().drawer_open()
                    {
                        view.drawer.focus_search();
                    }
                });
        }

        // Collapse the native transient surfaces once they finish hiding.
        for rev in [
            &self.revealers.toast,
            &self.revealers.osd,
            &self.revealers.alt_tab,
        ] {
            let weak = weak.clone();
            rev.connect_child_revealed_notify(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.sync_native_windows();
                }
            });
        }

        // Clicking empty space outside the FullscreenPeek island dismisses the
        // peek back to bare Fullscreen. Clicks inside the island or an open
        // popover keep working normally. In preview mode the overview also
        // lives over the panel, so its outside-card dismissal routes here.
        {
            let weak = weak.clone();
            let click = gtk::GestureClick::new();
            click.set_name(Some("tupai-root-overlay-dismiss"));
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            click.connect_pressed(move |gesture, _, x, y| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                view.panel.dismiss_window_preview();
                if view.mode().workspace_overview_open() {
                    let on_card = gesture.widget().is_some_and(|root| {
                        workspace_overview_card_hit(&root, &view.ws_overview.card_widgets(), x, y)
                    });
                    if !on_card {
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        view.apply(ShellEvent::CloseWorkspaceOverview);
                    }
                    return;
                }
                if view.mode() != ShellMode::FullscreenPeek {
                    return;
                }
                let picked = gesture
                    .widget()
                    .and_then(|root| root.pick(x, y, gtk::PickFlags::DEFAULT));
                let island = view.island.widget();
                let on_island = picked
                    .as_ref()
                    .is_some_and(|widget| *widget == *island || widget.is_ancestor(island));
                let side_panel = view.side_panel.widget();
                let on_side_panel = picked
                    .as_ref()
                    .is_some_and(|widget| *widget == *side_panel || widget.is_ancestor(side_panel));
                let quick = view.tray_popover.widget();
                let on_quick = picked
                    .as_ref()
                    .is_some_and(|widget| *widget == *quick || widget.is_ancestor(quick));
                if on_island || on_side_panel || on_quick {
                    return;
                }
                if view.side_panel_open() {
                    view.apply(ShellEvent::CloseSidePanel);
                } else if view.quick_open() {
                    view.apply(ShellEvent::CloseQuick);
                } else {
                    view.apply(ShellEvent::CloseDrawer);
                }
            });
            self.root.add_controller(click);
        }

        // Pin model before the first render: the taskbar menus and the panel's
        // own pin listener need it, and a pin change anywhere in the shell
        // (launcher menu, Start canvas edit pane) redraws the panel at once.
        self.panel.set_pins(self.pins.clone(), self.apps.clone());
        self.island.set_installed_apps(self.apps.clone());
        {
            let weak = weak.clone();
            self.island
                .set_window_activate(move |action: &TaskbarAction| {
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    match action {
                        TaskbarAction::Launch(app_id) => view.launch_app(app_id),
                        TaskbarAction::Focus(id) => {
                            view.bridge.send(delima_ipc::Command::FocusWindow(*id));
                        }
                        TaskbarAction::BringOrFocus(id) => {
                            view.bridge
                                .send(delima_ipc::Command::BringOrFocusWindow(*id));
                        }
                        TaskbarAction::Minimize(id) => {
                            view.tray_only.borrow_mut().panel_minimize(*id, &view.windows);
                            view.bridge.send(delima_ipc::Command::MinimizeWindow(*id));
                        }
                        TaskbarAction::MoveWindow { id, workspace } => {
                            view.bridge
                                .send(delima_ipc::Command::MoveWindowToWorkspace {
                                    id: *id,
                                    workspace: *workspace,
                                });
                        }
                        TaskbarAction::CloseWindow(id) | TaskbarAction::ForceQuit(id) => {
                            view.bridge.send(delima_ipc::Command::ForceKillWindow(*id));
                        }
                    }
                });
        }
        {
            // Reuse the compositor thumbnails already cached by Workspace
            // Overview / Alt+Tab; preview rows fall back to an app icon card
            // whenever no texture is available.
            let ws_overview = self.ws_overview.clone();
            self.panel
                .set_thumbnail_provider(move |id| ws_overview.cached_thumbnail(id));
        }

        // Panel taskbar: pinned launchers plus the compositor's windows.
        {
            let weak = weak.clone();
            self.panel
                .set_taskbar(&self.pins.pinned(), move |action: &TaskbarAction| {
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    match action {
                        TaskbarAction::Launch(app_id) => view.launch_app(app_id),
                        TaskbarAction::Focus(id) => {
                            view.bridge.send(delima_ipc::Command::FocusWindow(*id));
                        }
                        TaskbarAction::BringOrFocus(id) => {
                            view.bridge
                                .send(delima_ipc::Command::BringOrFocusWindow(*id));
                        }
                        TaskbarAction::Minimize(id) => {
                            view.tray_only.borrow_mut().panel_minimize(*id, &view.windows);
                            view.bridge.send(delima_ipc::Command::MinimizeWindow(*id));
                        }
                        TaskbarAction::MoveWindow { id, workspace } => {
                            view.bridge
                                .send(delima_ipc::Command::MoveWindowToWorkspace {
                                    id: *id,
                                    workspace: *workspace,
                                });
                        }
                        // The compositor currently exposes only ForceKillWindow;
                        // both Close and Force Quit route through it so the
                        // destructive request is never silently dropped.
                        TaskbarAction::CloseWindow(id) | TaskbarAction::ForceQuit(id) => {
                            view.bridge.send(delima_ipc::Command::ForceKillWindow(*id));
                        }
                    }
                });
        }
        self.panel
            .set_workspace(self.pins.workspace(), self.pins.workspace_count());

        // Notification badges on the panel and the peek island.
        {
            let weak = weak.clone();
            let store = self.notifications.downgrade();
            self.notifications.connect_changed(move || {
                let count = store.len();
                if let Some(view) = weak.upgrade() {
                    view.panel.set_badge(count);
                    view.island.set_badge(count);
                    view.refresh_native_quick();
                }
            });
        }

        // Panel size preset and surface mode from the shell configuration.
        {
            let weak = weak.clone();
            let config = self.config.clone();
            let apply = move |config: &crate::shell_config::ShellConfig| {
                if let Some(view) = weak.upgrade() {
                    let preset = config.panel_size();
                    view.panel.set_metrics(
                        preset,
                        config.panel_height(),
                        config.panel_icon_size(),
                    );
                    view.sync_native_panel_height(config.panel_height());
                    view.theme.set_surface_mode(config.surface_mode());
                    view.apply_surface_mode(config.surface_mode());
                    view.refresh_native_quick();
                }
            };
            apply(&config);
            let config_for_listener = config.clone();
            config.connect_changed(move || apply(&config_for_listener));
        }

        // Accent, mode, panel-size and wallpaper edits from any process arrive
        // through the appearance file; mirror them so glass, CSS, the panel
        // height and the backdrop follow live, without restarting the shell.
        {
            let weak = weak.clone();
            let config = self.config.clone();
            self.theme.connect_appearance_changed(move || {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                config.set_surface_mode(view.theme.surface_mode());
                config.set_panel_size(view.theme.panel_size());
                config.set_panel_height(view.theme.panel_height());
                config.set_panel_icon_size(view.theme.panel_icon_size());
                view.drawer.set_scale(view.theme.launcher_scale());
                // Glass Opacity from another process: the CSS provider reloads
                // itself, and the backdrop may have changed too.
                let clock_24h = view.theme.clock_24h();
                view.clock.set_24h(clock_24h);
                view.tray_popover.set_clock_24h(clock_24h);
                view.launches
                    .borrow_mut()
                    .set_motion(view.theme.window_animation(), appearance_reduced_motion());
                view.sync_desktop();
                view.refresh_surfaces();
            });
        }

        // Keyboard: Ctrl+Space / Super toggle, Esc closes.
        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let weak = weak.clone();
            key.connect_key_pressed(move |_, keyval, _, state| {
                let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                let super_down = state.intersects(
                    gtk::gdk::ModifierType::SUPER_MASK | gtk::gdk::ModifierType::META_MASK,
                );
                let Some(view) = weak.upgrade() else {
                    return gtk::glib::Propagation::Proceed;
                };
                if view.screenshot_open() {
                    return view.handle_screenshot_key(keyval);
                }
                match keyval {
                    gtk::gdk::Key::space if ctrl || super_down => {
                        view.apply(ShellEvent::Super);
                        gtk::glib::Propagation::Stop
                    }
                    gtk::gdk::Key::Super_L | gtk::gdk::Key::Super_R => {
                        view.apply(ShellEvent::Super);
                        gtk::glib::Propagation::Stop
                    }
                    gtk::gdk::Key::Escape => {
                        view.apply(ShellEvent::Escape);
                        gtk::glib::Propagation::Stop
                    }
                    _ => gtk::glib::Propagation::Proceed,
                }
            });
        }
        self.root.add_controller(key);
    }

    /// Applies the compositor's fullscreen bottom-edge lock state.
    ///
    /// The keymapper HUD mirrors it, the Fullscreen Island updates its compact
    /// lock control/hint, and a fullscreen change surfaces a brief toast.
    pub fn fullscreen_edge_lock_changed(&self, locked: bool) {
        let was_locked = self.state.borrow().edge_locked();
        let _ = self
            .state
            .borrow_mut()
            .handle(ShellEvent::FullscreenEdgeLock(locked));
        #[cfg(feature = "layer-shell")]
        if let Some(overlay) = self.keymapper.borrow().as_ref() {
            overlay.event(delima_ipc::Command::FullscreenEdgeLockChanged { locked });
        }
        self.island.set_edge_locked(locked);
        if locked && !was_locked && self.mode() == ShellMode::FullscreenPeek {
            self.apply(ShellEvent::CloseDrawer);
        }
        if was_locked != locked && self.state.borrow().in_fullscreen() {
            self.show_toast(
                "Panel Hidden",
                "Press Super to show the panel, or Super again for the launcher.",
            );
        }
    }

    #[cfg(feature = "layer-shell")]
    pub fn waydroid_event(&self, event: delima_ipc::Command) {
        if let delima_ipc::Command::FullscreenEdgeLockChanged { locked } = event {
            self.fullscreen_edge_lock_changed(locked);
            return;
        }
        if let Some(overlay) = self.keymapper.borrow().as_ref() {
            overlay.event(event);
        } else {
            // Native mounting can lag the initial IPC snapshot. Keep only
            // the latest focus and state events during registry discovery.
            let mut pending = self.pending_waydroid.borrow_mut();
            pending.retain(|old| std::mem::discriminant(old) != std::mem::discriminant(&event));
            pending.push(event);
        }
    }

    /// Starts the StatusNotifierWatcher and mirrors registered tray apps into
    /// the Side Panel's Background Apps slot.
    fn start_tray_apps(&self) {
        let registry = self.side_panel.tray_apps().clone();
        let tray_only = self.tray_only.clone();
        let weak = self.self_weak.borrow().clone();
        self.runtime.start_tray_apps(move |items| {
            let mapped: Vec<TrayAppItem> = items.into_iter().map(tray_app_item).collect();
            let live: Vec<String> = mapped.iter().map(|item| item.restore_id.clone()).collect();
            registry.set_items(mapped);
            // A vanished tray icon is the only recovery path left for a
            // tray-only window: clear its marker so the taskbar slot returns.
            tray_only.borrow_mut().retain_trays(&live);
            if let Some(view) = weak.upgrade() {
                view.refresh_tray_only();
            }
        });
    }

    /// Mounts the native layer surfaces and reparents the widgets.
    #[cfg(feature = "layer-shell")]
    pub fn mount_native(self: &Rc<Self>, application: &gtk::Application) {
        self.start_tray_apps();
        if !self.osk_watcher_started.replace(true) {
            let weak = self.self_weak.borrow().clone();
            crate::osk::install_gamepad_watcher(Rc::new(move |button, pressed| {
                if let Some(view) = weak.upgrade() {
                    view.handle_gamepad_button(button, pressed);
                }
            }));
        }
        self.keymapper
            .replace(Some(crate::keymapper_overlay::Overlay::new(
                application,
                self.bridge.clone(),
            )));
        if let Some(overlay) = self.keymapper.borrow().as_ref() {
            overlay.edge_lock_changed(self.state.borrow().edge_locked());
        }
        for event in self.pending_waydroid.take() {
            self.waydroid_event(event);
        }
        let parts = crate::layer_mount::NativeParts {
            panel: self.panel.widget().clone().upcast(),
            island: self.island.widget().clone().upcast(),
            scrim: self.revealers.scrim.clone().upcast(),
            drawer: self.revealers.drawer.clone().upcast(),
            ws_overview: self.revealers.ws_overview.clone().upcast(),
            toast: self.revealers.toast.clone().upcast(),
            osd: self.revealers.osd.clone().upcast(),
            alt_tab: self.revealers.alt_tab.clone().upcast(),
            quick_popover: self.tray_popover.widget().clone().upcast(),
            side_panel: self.side_panel.widget().clone().upcast(),
            wallpaper: Some(self.background.clone().upcast()),
            osk: self.osk_widget.widget().clone().upcast(),
        };
        let mut to_detach: Vec<&gtk::Widget> = vec![
            &parts.panel,
            &parts.island,
            &parts.scrim,
            &parts.drawer,
            &parts.ws_overview,
            &parts.toast,
            &parts.osd,
            &parts.alt_tab,
            &parts.quick_popover,
            &parts.side_panel,
            &parts.osk,
        ];
        if let Some(wallpaper) = parts.wallpaper.as_ref() {
            to_detach.push(wallpaper);
        }
        for widget in to_detach {
            if widget.parent().is_some() {
                widget.unparent();
            }
        }
        let windows =
            crate::layer_mount::mount(application, parts, self.config.panel_size().height());
        if let Some(primary) = windows.wallpaper_window.as_ref() {
            crate::layer_mount::follow_outputs(primary, self.theme.clone());
        }
        // Ready cue: once per process, whichever mount won.
        self.play_login_cue();

        // Sync light/dark glass class across all mounted native layer windows.
        // The helper repaints each one, so a popover that is closed at the
        // moment the scheme flips opens with the new palette.
        let apply_scheme = {
            let windows = windows.clone();
            move |dark: bool| windows.apply_glass_scheme(dark)
        };
        apply_scheme(self.theme.is_dark());
        self.theme.connect_changed(apply_scheme);

        // Keyboard handling on the overlay window (Super tap itself is owned by
        // delima-compositor via IPC, so bare Super press is not bound here).
        {
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            key.connect_key_pressed(move |_, keyval, _, state| {
                let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                let Some(view) = weak.upgrade() else {
                    return gtk::glib::Propagation::Proceed;
                };
                if view.screenshot_open() {
                    return view.handle_screenshot_key(keyval);
                }
                match keyval {
                    gtk::gdk::Key::Escape => {
                        view.apply(ShellEvent::Escape);
                        gtk::glib::Propagation::Stop
                    }
                    gtk::gdk::Key::space if ctrl => {
                        view.apply(ShellEvent::Super);
                        gtk::glib::Propagation::Stop
                    }
                    _ => gtk::glib::Propagation::Proceed,
                }
            });
            windows.overlay_window.add_controller(key);
        }

        // Fit the drawer sheet to the compositor-assigned overlay size.
        {
            let weak = Rc::downgrade(self);
            let overlay_win = windows.overlay_window.clone();
            let refit = Rc::new(move || {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let w = overlay_win.width();
                let h = overlay_win.height();
                if w > 100 && h > 100 {
                    view.fit_overview(w, h);
                }
            });
            let r1 = refit.clone();
            windows.overlay_window.connect_realize(move |win| {
                if let Some(surface) = win.surface() {
                    let r2 = r1.clone();
                    surface.connect_notify_local(Some("width"), move |_, _| r2());
                    let r3 = r1.clone();
                    surface.connect_notify_local(Some("height"), move |_, _| r3());
                }
            });
        }

        // Nested verification reads the launcher chrome geometry and page
        // state from `DELIMA_OVERLAY_PROBE` instead of guessing pixels. The
        // report is written after a layout pass, when every allocation of the
        // new page is final, and only when it changed, so a settled desktop
        // performs no writes.
        if let Some(path) = std::env::var_os("DELIMA_OVERLAY_PROBE") {
            let weak = Rc::downgrade(self);
            let path = std::path::PathBuf::from(path);
            let window = windows.overlay_window.clone();
            let last = Rc::new(std::cell::RefCell::new(String::new()));
            let write = Rc::new(move || {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let Some(report) = view.drawer.probe_report(&window) else {
                    return;
                };
                let mut last = last.borrow_mut();
                if *last != report {
                    let _ = std::fs::write(&path, &report);
                    *last = report;
                }
            });
            let install_layout = {
                let write = write.clone();
                move |win: &gtk::Window| {
                    if let Some(surface) = win.surface() {
                        let write = write.clone();
                        surface.connect_layout(move |_, _, _| write());
                    }
                }
            };
            // A page switch (All Apps → Edit → Done) changes allocations
            // without changing the surface size, so `layout` alone is not
            // enough: after-paint runs on every frame those switches produce.
            let install_clock = {
                let write = write.clone();
                move |win: &gtk::Window| {
                    if let Some(clock) = win.frame_clock() {
                        let write = write.clone();
                        clock.connect_after_paint(move |_| write());
                    }
                }
            };
            if windows.overlay_window.surface().is_some() {
                install_layout(&windows.overlay_window);
            } else {
                windows
                    .overlay_window
                    .connect_realize(move |win| install_layout(win));
            }
            if windows.overlay_window.frame_clock().is_some() {
                install_clock(&windows.overlay_window);
            } else {
                windows
                    .overlay_window
                    .connect_map(move |win| install_clock(win));
            }
            // Page switches that keep the surface size (Done → Start tab) do
            // not reach the layout hook, so follow the stack directly.
            self.drawer.watch_probe(write.clone());
            // The window is already presented at this point, so record the
            // current state once without waiting for the next frame.
            write();
        }

        // Workspace Overview / FullscreenPeek: clicks outside the active strip
        // or island close the overlay cleanly.
        {
            let click = gtk::GestureClick::new();
            click.set_name(Some("tupai-overlay-outside-dismiss"));
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            let overlay_win = windows.overlay_window.clone();
            click.connect_pressed(move |gesture, _, x, y| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if view.mode().workspace_overview_open() {
                    let root: gtk::Widget = gesture
                        .widget()
                        .unwrap_or_else(|| overlay_win.clone().upcast());
                    let strip_hit =
                        workspace_overview_card_hit(&root, &view.ws_overview.card_widgets(), x, y);
                    if !strip_hit {
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        view.apply(ShellEvent::CloseWorkspaceOverview);
                    }
                } else if view.mode() == ShellMode::FullscreenPeek {
                    if view.side_panel_open() {
                        view.apply(ShellEvent::CloseSidePanel);
                    } else if view.quick_open() {
                        view.apply(ShellEvent::CloseQuick);
                    } else {
                        view.apply(ShellEvent::CloseDrawer);
                    }
                }
            });
            windows.overlay_window.add_controller(click);
        }
        // The FullscreenPeek island lives in `panel_window`. A click on the
        // wrapper outside the island itself dismisses the peek (or first
        // closes an open popover) without leaving fullscreen.
        {
            let click = gtk::GestureClick::new();
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            let panel_win = windows.panel_window.clone();
            click.connect_pressed(move |gesture, _, x, y| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                view.panel.dismiss_window_preview();
                if view.mode() != ShellMode::FullscreenPeek {
                    return;
                }
                let picked = gesture
                    .widget()
                    .and_then(|root| root.pick(x, y, gtk::PickFlags::DEFAULT));
                let island = view.island.widget();
                if picked
                    .as_ref()
                    .is_some_and(|widget| *widget == *island || widget.is_ancestor(island))
                {
                    return;
                }
                if view.side_panel_open() {
                    view.apply(ShellEvent::CloseSidePanel);
                } else if view.quick_open() {
                    view.apply(ShellEvent::CloseQuick);
                } else {
                    view.apply(ShellEvent::CloseDrawer);
                }
            });
            panel_win.add_controller(click);
        }
        {
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gtk::gdk::Key::Escape
                    && let Some(view) = weak.upgrade()
                {
                    view.apply(ShellEvent::CloseQuick);
                    return gtk::glib::Propagation::Stop;
                }
                gtk::glib::Propagation::Proceed
            });
            windows.tray_window.add_controller(key);
        }
        {
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gtk::gdk::Key::Escape
                    && let Some(view) = weak.upgrade()
                {
                    view.apply(ShellEvent::CloseSidePanel);
                    return gtk::glib::Propagation::Stop;
                }
                gtk::glib::Propagation::Proceed
            });
            windows.sidepanel_window.add_controller(key);
        }

        // Clicking empty desktop wallpaper dismisses open tray / Side Panel.
        if let Some(wallpaper_win) = windows.wallpaper_window.as_ref() {
            let click = gtk::GestureClick::new();
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            click.connect_pressed(move |_, _, _, _| {
                if let Some(view) = weak.upgrade() {
                    view.panel.dismiss_window_preview();
                    let mut dismissed_popover = false;
                    if view.quick_open() {
                        view.apply(ShellEvent::CloseQuick);
                        dismissed_popover = true;
                    }
                    if view.side_panel_open() {
                        view.apply(ShellEvent::CloseSidePanel);
                        dismissed_popover = true;
                    }
                    if !dismissed_popover && view.mode() == ShellMode::FullscreenPeek {
                        view.apply(ShellEvent::CloseDrawer);
                    }
                }
            });
            wallpaper_win.add_controller(click);
        }

        *self.native_windows.borrow_mut() = Some(windows);
        self.apply_surface_mode(self.config.surface_mode());
        self.sync_native_windows();
    }

    /// Composite overlay gate sent to the compositor.
    ///
    /// `overlay` is true only while a full-screen shell sheet (Drawer or
    /// Workspace Overview) or the screenshot picker is actually open. The
    /// FullscreenPeek island and transient surfaces never enable it, so the
    /// compositor's Escape interceptor cannot get stuck.
    #[cfg(any(feature = "layer-shell", test))]
    fn current_layer_gate(&self) -> (bool, bool, bool) {
        layer_gate_state(
            self.mode(),
            self.screenshot_open(),
            self.active_tray(),
            self.side_panel_open(),
        )
    }

    /// Maps a shell mode to the bottom bar state.
    ///
    /// Workspace Overview keeps the panel: it is a desktop-mode overlay, not a
    /// fullscreen surface, so the bar must stay visible and clickable.
    #[cfg(feature = "layer-shell")]
    fn bar_mode_for(mode: ShellMode, in_fullscreen: bool) -> crate::layer_mount::BarMode {
        match mode {
            ShellMode::Normal | ShellMode::Drawer => crate::layer_mount::BarMode::Panel,
            ShellMode::WorkspaceOverview if !in_fullscreen => crate::layer_mount::BarMode::Panel,
            ShellMode::FullscreenPeek | ShellMode::FullscreenDrawer => {
                crate::layer_mount::BarMode::Island
            }
            ShellMode::Fullscreen | ShellMode::WorkspaceOverview => {
                crate::layer_mount::BarMode::Hidden
            }
        }
    }

    /// Keeps native window visibility in step with the shell mode.
    #[cfg(feature = "layer-shell")]
    fn sync_native_windows(&self) {
        let windows = self.native_windows.borrow();
        let Some(windows) = windows.as_ref() else {
            return;
        };
        let mode = self.mode();
        let drawer = mode.drawer_open();
        let ws_overview = mode.workspace_overview_open();
        let overlay_open = drawer || ws_overview;
        let active_tray = self.active_tray();
        let side_panel = self.side_panel_open();
        let toast = self.revealers.toast.reveals_child();
        let osd = self.revealers.osd.reveals_child() || self.revealers.osd.is_child_revealed();
        let alt_tab = self.alt_tab.is_open();

        let next_gate = self.current_layer_gate();
        if self.last_layer_state.replace(next_gate) != next_gate {
            self.bridge.send(delima_ipc::Command::LayerState {
                overlay: next_gate.0,
                tray: next_gate.1,
                sidepanel: next_gate.2,
            });
        }

        let bar_mode = Self::bar_mode_for(mode, self.state.borrow().in_fullscreen());
        windows.set_bar_mode(bar_mode);
        // Start Sheet and Workspace Overview both leave the bottom bar visible.
        // The overlay stops above the panel so its scrim never covers it.
        // `delima-overlay` only carries the Drawer/Overview; Alt+Tab and OSD
        // live on their own pass-through surfaces outside the overlay gate.
        windows.set_overlay_visible(overlay_open, overlay_open, overlay_open);
        windows.set_alt_tab_visible(alt_tab);
        windows.set_osd_visible(osd);
        windows.set_osk_visible(self.osk.borrow().is_visible());
        // The toast has its own `delima-toast` layer surface: unlike
        // `delima-overlay`, it is not gated by `shell_layer_gate.overlay`, so
        // "Open Folder" and other action buttons stay clickable while the
        // Drawer/Workspace Overview are closed. It collapses to `1x1` with an
        // empty input region whenever no toast is shown.
        windows.set_toast_visible(
            toast,
            toast_placement(mode, self.config.panel_height()),
        );
        windows.set_tray_visible(active_tray);
        windows.set_sidepanel_visible(side_panel);
        if overlay_open {
            let w = windows.overlay_window.width();
            let h = windows.overlay_window.height();
            if w > 100 && h > 100 {
                self.fit_overview(w, h);
            }
        }
    }

    /// Applies a toast placement to the preview revealer.
    fn apply_preview_toast_placement(&self, placement: ToastPlacement) {
        self.revealers
            .toast
            .set_transition_type(placement.transition);
        self.revealers.toast.set_valign(placement.valign);
        self.revealers.toast.set_margin_top(placement.margin_top);
        self.revealers
            .toast
            .set_margin_bottom(placement.margin_bottom);
        self.revealers.toast.set_margin_start(0);
        self.revealers.toast.set_margin_end(placement.margin_right);
    }

    #[cfg(feature = "layer-shell")]
    fn sync_native_panel_height(&self, height: i32) {
        let placement = toast_placement(self.mode(), height);
        if !self.native {
            self.apply_preview_toast_placement(placement);
        }
        if let Some(windows) = self.native_windows.borrow().as_ref() {
            windows.set_panel_height(height);
            windows.set_toast_placement(placement);
        }
    }

    #[cfg(not(feature = "layer-shell"))]
    fn sync_native_panel_height(&self, height: i32) {
        let placement = toast_placement(self.mode(), height);
        if !self.native {
            self.apply_preview_toast_placement(placement);
        }
    }

    #[cfg(feature = "layer-shell")]
    fn refresh_native_quick(&self) {
        if let Some(windows) = self.native_windows.borrow().as_ref() {
            windows.refresh_tray();
        }
    }

    #[cfg(not(feature = "layer-shell"))]
    fn refresh_native_quick(&self) {}

    /// Keeps native window visibility in step with the shell mode.
    #[cfg(not(feature = "layer-shell"))]
    fn sync_native_windows(&self) {}

    /// Plays a cue when the shared appearance file allows sound.
    ///
    /// Reads the live `ThemeManager` values on every call, so switching the
    /// theme or turning sounds off in `delima-settings` takes effect on the
    /// next cue without a restart. Never blocks: the player is spawned
    /// detached, and every refusal is a silent `false`.
    fn cue(&self, event: SoundEvent) -> bool {
        if !self.theme.sound_enabled() {
            return false;
        }
        sound::play_event(&self.theme.sound_theme(), event)
    }

    /// Plays the startup cue exactly once per shell process.
    ///
    /// Called from both mount paths: the preview window and the native layer
    /// mount can both happen in one process, and a doubled login chime would
    /// be the first thing the user hears.
    pub fn play_login_cue(&self) {
        if self.login_cued.replace(true) {
            return;
        }
        self.cue(SoundEvent::DesktopLogin);
    }

    /// Shows the speaker OSD, naming mute explicitly while keeping the level.
    fn show_volume_osd(&self) {
        let percent = self.quick_state.volume_percent();
        let muted = self.quick_state.is_muted();
        let text = if muted {
            format!("Muted · {percent}%")
        } else {
            format!("{percent}%")
        };
        self.show_osd_state(
            self.quick_state.volume_icon(),
            &text,
            if muted {
                0.0
            } else {
                f64::from(percent) / 100.0
            },
        );
    }

    fn show_brightness_osd(&self, percent: u8) {
        self.show_osd_state(
            "display-brightness-symbolic",
            &format!("{percent}%"),
            f64::from(percent) / 100.0,
        );
    }

    fn show_osd_state(&self, icon_name: &str, text: &str, fraction: f64) {
        let weak_revealer = self.revealers.osd.downgrade();
        self.osd.show_state(icon_name, text, fraction, move || {
            if let Some(revealer) = weak_revealer.upgrade() {
                revealer.set_reveal_child(false);
            }
        });
        self.revealers.osd.set_reveal_child(true);
        self.sync_native_windows();
    }

    /// Handles a compositor `HardwareAction` (media/volume/brightness keys).
    pub fn handle_hardware_action(&self, action: &str) {
        let Some(action) = parse_hardware_action(action) else {
            return;
        };
        match action {
            HardwareAction::VolumeUp => self.change_volume(5.0),
            HardwareAction::VolumeDown => self.change_volume(-5.0),
            HardwareAction::VolumeMute => {
                let muted = !self.quick_state.is_muted();
                self.quick_state.set_muted(muted);
                self.runtime.set_mute(muted);
                self.show_volume_osd();
                self.cue(SoundEvent::AudioVolumeChange);
            }
            HardwareAction::MicMute => {
                // Microphone mute is its own flag and its own command; it is
                // never folded into the speaker's mute state.
                let muted = !self.mic_muted.get();
                self.mic_muted.set(muted);
                let actual = self.mic_muted.clone();
                self.runtime.set_source_mute(muted, move |state| {
                    actual.set(state);
                });
                self.show_osd_state(
                    if muted {
                        "microphone-disabled-symbolic"
                    } else {
                        "audio-input-microphone-symbolic"
                    },
                    if muted { "Muted" } else { "On" },
                    if muted { 0.0 } else { 1.0 },
                );
            }
            HardwareAction::BrightnessUp => self.change_brightness(10.0),
            HardwareAction::BrightnessDown => self.change_brightness(-10.0),
            HardwareAction::MediaPlayPause => {
                self.runtime
                    .transport(delima_system::mpris::Transport::PlayPause);
            }
            HardwareAction::MediaNext => {
                self.runtime
                    .transport(delima_system::mpris::Transport::Next);
            }
            HardwareAction::MediaPrev => {
                self.runtime
                    .transport(delima_system::mpris::Transport::Previous);
            }
            HardwareAction::Screenshot => self.take_screenshot(),
            HardwareAction::RecordToggle => self.toggle_recording(),
        }
    }

    fn change_volume(&self, delta: f64) {
        if let Some(percent) = self.quick_state.step_volume(delta) {
            self.runtime.set_volume(percent);
            self.show_volume_osd();
            self.cue(SoundEvent::AudioVolumeChange);
        }
    }

    fn change_brightness(&self, delta: f64) {
        if !self.quick_state.brightness_available() {
            self.notify_brightness_unsupported();
            return;
        }
        let next = (self.quick_state.brightness() + delta).clamp(0.0, 100.0);
        self.quick_state.set_brightness(next);
        self.runtime.set_brightness(next);
        self.show_brightness_osd(next.round() as u8);
    }

    /// Tells the user that this display has no adjustable backlight.
    ///
    /// Key repeat can fire brightness actions many times a second, so the
    /// toast and feed notification are throttled; the feed keeps at most one
    /// entry by replacing the previous unsupported notice.
    fn notify_brightness_unsupported(&self) {
        const THROTTLE_MS: u128 = 2_000;
        const TITLE: &str = "Brightness";
        const BODY: &str = "Brightness control is not supported on this display.";
        let now = std::time::Instant::now();
        if self
            .brightness_notice_at
            .get()
            .is_some_and(|last| now.duration_since(last).as_millis() < THROTTLE_MS)
        {
            return;
        }
        self.brightness_notice_at.set(Some(now));
        if let Some(previous) = self.brightness_notice_id.replace(None) {
            self.notifications.dismiss(previous);
        }
        let item = self
            .notifications
            .push_detailed(crate::notifications::Notification {
                id: 0,
                title: TITLE.to_string(),
                body: BODY.to_string(),
                app: "Display".to_string(),
                dbus_id: None,
                actions: Vec::new(),
                icon: "display-brightness-symbolic".to_string(),
                file: None,
                urgency: delima_system::notifications::Urgency::Normal,
            });
        self.brightness_notice_id.set(Some(item.id));
        if self.quick_state.dnd() {
            // DND suppresses notification popups, but a hardware key press still
            // gets direct feedback.
            self.show_toast(TITLE, BODY);
        } else {
            self.surface_notification(&item);
        }
        self.sync_native_windows();
    }

    /// Applies the compositor's lock state.
    ///
    /// A pending Suspend action runs only once the compositor confirms a
    /// protected locked frame; no animation or overlay can reach this path.
    pub fn handle_lock_state(&self, locked: bool) {
        self.session_locked.set(locked);
        if self.desktop_blocked() != self.desktop_paused.get() {
            self.sync_desktop();
        }
        if locked {
            if self.pending_suspend.replace(false) {
                if let Some(command) = direct_command(SessionAction::Suspend, None) {
                    crate::backends::run_quiet(&command);
                }
            }
        } else {
            self.pending_suspend.set(false);
        }
    }

    /// Performs a confirmed Start Sheet session action.
    pub(crate) fn run_session_action(&self, action: SessionAction) {
        if delima_system::mock() {
            return;
        }
        match action {
            SessionAction::Lock => {
                let Some(locker) = delima_system::session_lock::locker_command() else {
                    self.show_toast("Lock unavailable", "No session locker is installed.");
                    return;
                };
                if !self.bridge.connected() {
                    self.show_toast(
                        "Lock unavailable",
                        "The compositor connection is unavailable.",
                    );
                    return;
                }
                // Enter isolation first; the locker then claims the session
                // through the authorized recovery path. If it crashes, the
                // compositor stays locked on fallback frames.
                self.bridge.send(delima_ipc::Command::RequestLock);
                crate::backends::run_quiet(&locker);
            }
            SessionAction::Suspend => {
                let locker = delima_system::session_lock::locker_command();
                let plan = delima_system::session_lock::plan_suspend(
                    self.session_locked.get(),
                    locker.is_some(),
                );
                if plan == delima_system::session_lock::SuspendPlan::LockThenSuspend
                    && self.bridge.connected()
                {
                    self.pending_suspend.set(true);
                    self.bridge.send(delima_ipc::Command::RequestLock);
                    if let Some(locker) = locker {
                        crate::backends::run_quiet(&locker);
                    }
                } else if let Some(command) = direct_command(SessionAction::Suspend, None) {
                    crate::backends::run_quiet(&command);
                }
            }
            SessionAction::LogOut if self.bridge.connected() => {
                self.bridge.send(delima_ipc::Command::SessionLogout);
            }
            _ => {
                let session_id = std::env::var("XDG_SESSION_ID").ok();
                if let Some(command) = direct_command(action, session_id.as_deref()) {
                    crate::backends::run_quiet(&command);
                } else if action == SessionAction::LogOut {
                    self.show_toast(
                        "Log Out unavailable",
                        "No compositor connection and XDG_SESSION_ID is not set.",
                    );
                }
            }
        }
    }

    /// Sends on-screen keyboard key commands to the compositor.
    fn dispatch_osk_commands(&self, commands: Vec<delima_ipc::Command>) {
        for command in commands {
            self.bridge.send(command);
        }
    }

    /// Refreshes every surface that mirrors the keyboard's open/closed state.
    fn after_osk_changed(&self) {
        self.osk_widget.sync_shift();
        let visible = self.osk.borrow().is_visible();
        self.panel.set_osk_visible(visible);
        self.sync_native_windows();
    }

    /// Toggles the on-screen keyboard from the always-available panel button.
    pub fn toggle_osk(&self) {
        let commands = self.osk.borrow_mut().panel_toggle();
        self.dispatch_osk_commands(commands);
        self.after_osk_changed();
    }

    /// Handles a non-primary button on the panel keyboard indicator.
    pub fn handle_osk_pointer_button(&self, button: u32) {
        let Some(button) = crate::osk::mouse_button_from_gtk(button) else {
            return;
        };
        let commands = self.osk.borrow_mut().mouse_trigger(button);
        if let Some(commands) = commands {
            self.dispatch_osk_commands(commands);
            self.after_osk_changed();
        }
    }

    /// Handles a pen barrel button from the optional tablet trigger.
    pub fn handle_osk_tablet_button(
        &self,
        button: crate::quick_state::OskTabletButton,
        pressed: bool,
    ) {
        let commands = self.osk.borrow_mut().tablet_trigger(button, pressed);
        if let Some(commands) = commands {
            self.dispatch_osk_commands(commands);
            self.after_osk_changed();
        }
    }

    fn handle_gamepad_button_at(
        &self,
        button: crate::quick_state::OskGamepadButton,
        pressed: bool,
        now: std::time::Duration,
    ) {
        let commands = self
            .osk
            .borrow_mut()
            .controller_button(button, pressed, now);
        self.dispatch_osk_commands(commands);
        if pressed && self.osk.borrow().controller_pending() {
            let weak = self.self_weak.borrow().clone();
            // Slight slack so GLib firing 1-2ms early still crosses GAMEPAD_HOLD.
            gtk::glib::timeout_add_local_once(
                crate::osk::GAMEPAD_HOLD + std::time::Duration::from_millis(25),
                move || {
                    if let Some(view) = weak.upgrade() {
                        view.tick_osk_triggers();
                    }
                },
            );
        }
    }

    /// Handles a gamepad button edge from the shell-side evdev watcher.
    pub fn handle_gamepad_button(
        &self,
        button: crate::quick_state::OskGamepadButton,
        pressed: bool,
    ) {
        self.handle_gamepad_button_at(button, pressed, self.osk_epoch.elapsed());
    }

    fn tick_osk_triggers_at(&self, now: std::time::Duration) {
        let commands = self.osk.borrow_mut().controller_tick(now);
        if let Some(commands) = commands {
            self.dispatch_osk_commands(commands);
            self.after_osk_changed();
        }
    }

    /// Advances the controller hold timer.
    pub fn tick_osk_triggers(&self) {
        self.tick_osk_triggers_at(self.osk_epoch.elapsed());
    }

    /// Pushes the compositor's "press Start" gamepad prompt notification.
    pub fn handle_gamepad_prompt(&self) {
        let title = tupai::i18n::tr("osk.gamepad.prompt.title");
        let body = tupai::i18n::tr("osk.gamepad.prompt.body");
        let app = tupai::i18n::tr("osk.gamepad.prompt.app");
        let item = self.notifications.push(&title, &body, &app);
        self.surface_notification(&item);
    }

    /// Updates the panel indicator with the compositor's gamepad mode and
    /// notifies the user when exiting control mode back to normal.
    pub fn handle_gamepad_mode(&self, mode: crate::ipc::ControlModeWire) {
        let previous = self.panel.gamepad_mode();
        self.panel.set_gamepad_mode(mode);
        if previous == crate::ipc::ControlModeWire::Control
            && mode == crate::ipc::ControlModeWire::Normal
        {
            let title = tupai::i18n::tr("osk.gamepad.exited.title");
            let body = tupai::i18n::tr("osk.gamepad.exited.body");
            let app = tupai::i18n::tr("osk.gamepad.prompt.app");
            let item = self.notifications.push(&title, &body, &app);
            self.surface_notification(&item);
        }
    }

    /// Adds a preview notification (HUD button).
    pub fn test_notification(&self) {
        let app = ["Preview", "Settings", "Files"][self.notifications.len() % 3];
        let item = self
            .notifications
            .push("Test notification", "Sent from the preview HUD.", app);
        self.surface_notification(&item);
    }

    /// Starts serving `org.freedesktop.Notifications`.
    ///
    /// Returns whether this shell took the name. When another daemon owns it
    /// (a nested session, or the host's own daemon) the shell simply keeps
    /// recording what it is told by its own callers and stays out of the way.
    pub fn start_notification_server(&self) -> bool {
        if self.notify_server.borrow().is_some() {
            return true;
        }
        let weak = self.self_weak.borrow().clone();
        let Some(server) = crate::backends::notify_dbus::Server::start(move |event| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.handle_notification_event(event);
        }) else {
            return false;
        };
        *self.notify_server.borrow_mut() = Some(server);
        true
    }

    /// Applies one bus event to the store and the UI.
    fn handle_notification_event(&self, event: crate::backends::notify_dbus::Event) {
        use crate::backends::notify_dbus::Event;
        match event {
            Event::Received { id, notification } => {
                let item = self
                    .notifications
                    .push_detailed(crate::notifications::Notification {
                        id: 0,
                        title: if notification.summary.trim().is_empty() {
                            notification.body.clone()
                        } else {
                            notification.summary.clone()
                        },
                        body: notification.body.clone(),
                        app: if notification.app_name.trim().is_empty() {
                            notification.desktop_entry.clone().unwrap_or_default()
                        } else {
                            notification.app_name.clone()
                        },
                        dbus_id: Some(id),
                        actions: notification.buttons(),
                        icon: notification.app_icon.clone(),
                        file: notification.file.clone(),
                        urgency: notification.urgency,
                    });
                // Always recorded in the Side Panel; a toast appears only when
                // the user has not silenced them.
                self.surface_notification(&item);
            }
            Event::Closed { id, reason } => {
                // The client closed it: drop it from the feed without echoing
                // another `NotificationClosed` back to the sender.
                self.notifications.dismiss_dbus(id);
                // Reason 2 is "dismissed by the user", which is the only one
                // worth a trace; an expiry is routine.
                if reason == delima_system::notifications::close_reason::DISMISSED {
                    eprintln!("delima-shell: notification {id} dismissed");
                }
            }
            Event::Action { id, action } => {
                self.run_notification_action(id, &action);
            }
        }
    }

    /// Shows a toast for `item` unless Do Not Disturb is on.
    ///
    /// The toast never takes focus and never blocks the desktop: its revealer
    /// is not focusable and the pointer passes through everywhere except the
    /// buttons themselves.
    fn surface_notification(&self, item: &crate::notifications::Notification) {
        if self.quick_state.dnd() {
            return;
        }
        // The toast above already returned under Do Not Disturb, so quiet means
        // quiet in the speakers as well as on screen.
        self.cue(sound::notification_event(item.urgency, &item.icon));
        let dbus_id = item.dbus_id.unwrap_or_default();
        let actions = item.actions.clone();
        let weak_revealer = self.revealers.toast.downgrade();
        let weak_toast = self.toast.widget().downgrade();
        let weak = self.self_weak.borrow().clone();
        let weak_dismiss = weak.clone();
        self.toast.show_with_actions(
            &item.title,
            &item.body,
            &actions,
            move |_, action| {
                if let Some(view) = weak.upgrade() {
                    view.run_notification_action(dbus_id, action);
                }
            },
            move || {
                if let Some(view) = weak_dismiss.upgrade() {
                    view.hide_toast();
                    return;
                }
                if let Some(revealer) = weak_revealer.upgrade() {
                    revealer.set_can_target(false);
                    revealer.set_reveal_child(false);
                }
                if let Some(toast) = weak_toast.upgrade() {
                    toast.set_can_target(false);
                }
            },
            4_500,
        );
        self.set_toast_targetable(true);
        self.revealers.toast.set_reveal_child(true);
        self.sync_native_windows();
    }

    /// Removes a notification and tells its sender it was closed.
    ///
    /// The feed's own dismiss button and the Side Panel's Clear All both mean
    /// "the user dismissed this", so the owning client is told through the
    /// standard signal.
    pub fn close_notification(&self, dbus_id: u32) {
        if let Some(server) = self.notify_server.borrow().as_ref() {
            server.close(
                dbus_id,
                delima_system::notifications::close_reason::DISMISSED,
            );
        }
        self.notifications.dismiss_dbus(dbus_id);
    }

    /// A one-line description of the notification server's state.
    ///
    /// Written to the shell log at startup and read by the verify harness.
    #[must_use]
    pub fn notification_server_status(&self) -> String {
        match self.notify_server.borrow().as_ref() {
            None => "disabled".to_string(),
            Some(server) => format!(
                "exported live={:?} name_lost={}",
                server.live_ids(),
                server.lost()
            ),
        }
    }

    /// Carries out a notification action and reports it to the sender.
    fn run_notification_action(&self, dbus_id: u32, action: &str) {
        let item = self.notifications.find_dbus(dbus_id);
        // Emit first: the sender must learn the action was invoked even if the
        // action itself fails.
        if let Some(server) = self.notify_server.borrow().as_ref() {
            server.invoke_action(dbus_id, action);
        }
        let opens = matches!(action, "open" | "open-in-files" | "default");
        if opens
            && let Some(file) = item.as_ref().and_then(|item| item.file.clone())
            && let Some(server) = self.notify_server.borrow().as_ref()
        {
            let connection = server.connection().clone();
            crate::backends::notify_dbus::open_in_file_manager(&connection, &file);
        }
        self.hide_toast();
    }

    /// Shows a brief status toast and announces it to assistive technology.
    fn show_status_toast(&self, title: &str, body: &str) {
        self.show_toast(title, body);
        let message = if body.trim().is_empty() {
            title.to_string()
        } else {
            format!("{title}. {body}")
        };
        self.toast
            .widget()
            .announce(&message, gtk::AccessibleAnnouncementPriority::Medium);
    }

    fn show_toast(&self, title: &str, body: &str) {
        let weak_revealer = self.revealers.toast.downgrade();
        let weak_toast = self.toast.widget().downgrade();
        let weak_dismiss = self.self_weak.borrow().clone();
        self.toast.show(title, body, move || {
            if let Some(view) = weak_dismiss.upgrade() {
                view.hide_toast();
                return;
            }
            if let Some(revealer) = weak_revealer.upgrade() {
                revealer.set_can_target(false);
                revealer.set_reveal_child(false);
            }
            if let Some(toast) = weak_toast.upgrade() {
                toast.set_can_target(false);
            }
        });
        self.set_toast_targetable(true);
        self.revealers.toast.set_reveal_child(true);
        self.sync_native_windows();
    }

    fn hide_toast(&self) {
        self.toast.cancel();
        self.set_toast_targetable(false);
        self.revealers.toast.set_reveal_child(false);
        self.sync_native_windows();
    }

    /// Enables or disables pointer targeting for the toast revealer and its
    /// content together, so action buttons stay clickable only while shown.
    fn set_toast_targetable(&self, targetable: bool) {
        self.revealers.toast.set_can_target(targetable);
        self.toast.widget().set_can_target(targetable);
    }

    /// Super (when focused) behaves like the Super trigger.
    pub fn super_key(&self) {
        self.apply(ShellEvent::Super);
    }

    /// Fits Start Sheet & Workspace Overview sizes to the hosting surface.
    pub fn fit_overview(&self, width: i32, height: i32) {
        let (sheet_width, sheet_height) = sheet_dimensions(width, height);
        self.drawer.set_overview_size(sheet_width, sheet_height);
        self.ws_overview
            .set_max_strip_width((width - crate::drawer::OVERVIEW_MARGIN * 2 - 64).max(320));
    }

    /// Marks Workspace Overview visible/hidden.
    ///
    /// Thumbnail cache survives close/reopen; opening requests fresh frames and
    /// schedules one bounded retry if any visible window still lacks a preview.
    fn set_overview_open(&self, open: bool) {
        let opened = self.ws_overview.set_open(open);
        if !open {
            self.cancel_overview_thumbnail_retry();
            return;
        }
        if !opened {
            return;
        }
        self.cancel_overview_thumbnail_retry();
        if self.bridge.connected() {
            self.bridge.send(delima_ipc::Command::RequestThumbnails);
        }
        self.schedule_overview_thumbnail_retry();
    }

    /// Cancels a pending Overview thumbnail retry and invalidates its generation.
    fn cancel_overview_thumbnail_retry(&self) {
        if let Some(source) = self.overview_thumbnail_retry.borrow_mut().take() {
            source.remove();
        }
        self.overview_open_generation
            .set(self.overview_open_generation.get().wrapping_add(1));
    }

    /// Schedules one delayed check while Overview stays open; a weak self keeps
    /// the timer from keeping the view alive.
    fn schedule_overview_thumbnail_retry(&self) {
        let generation = self.overview_open_generation.get();
        let weak = self.self_weak.borrow().clone();
        let slot = self.overview_thumbnail_retry.clone();
        let source = gtk::glib::timeout_add_local_once(
            std::time::Duration::from_millis(OVERVIEW_THUMBNAIL_RETRY_MS),
            move || {
                *slot.borrow_mut() = None;
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if view.overview_open_generation.get() != generation
                    || !view.mode().workspace_overview_open()
                {
                    return;
                }
                if view.ws_overview.has_missing_thumbnails() && view.bridge.connected() {
                    view.bridge.send(delima_ipc::Command::RequestThumbnails);
                }
            },
        );
        *self.overview_thumbnail_retry.borrow_mut() = Some(source);
    }

    /// Stops timers (window teardown).
    pub fn shutdown(&self) {
        let commands = self.osk.borrow_mut().close();
        self.dispatch_osk_commands(commands);
        self.cancel_overview_thumbnail_retry();
        if let Some(source) = self.launch_tick.borrow_mut().take() {
            source.remove();
        }
        for entry in self.launches.borrow().entries() {
            if let Some(path) = &entry.icon_file {
                let _ = std::fs::remove_file(path);
            }
        }
        if let Some(source) = self.recording_tick.borrow_mut().take() {
            source.remove();
        }
        self.recorder_listener.borrow_mut().take();
        self.clock.stop();
    }
}

/// Palette inputs whose change repaints every mounted shell surface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PaletteKey {
    dark: bool,
    mode: tupai::SurfaceMode,
    accent: tupai::AccentColor,
    tinted: bool,
    glass_opacity: u8,
}

/// Applies the light-glass scope class to one shell surface and repaints it.
///
/// Every shell surface carries its own copy of the class: the preview root, the
/// tray popover and the Side Panel are separate widgets, and natively each is a
/// separate window with its own CSS scope.
fn set_light_glass(widget: &gtk::Widget, dark: bool) {
    if dark {
        widget.remove_css_class("tupai-light-glass");
    } else {
        widget.add_css_class("tupai-light-glass");
    }
    widget.queue_resize();
    widget.queue_draw();
}

/// Overview revealer: a crossfade, because the fullscreen overview fills the
/// output rather than sliding in as a sheet.
fn drawer_revealer() -> Revealer {
    let revealer = revealer(RevealerTransitionType::Crossfade, Align::Fill);
    revealer.set_transition_duration(OVERLAY_ANIM_MS);
    revealer
}

fn revealer(transition: RevealerTransitionType, valign: Align) -> Revealer {
    let revealer = Revealer::new();
    revealer.set_transition_type(transition);
    revealer.set_transition_duration(TRANSITION_MS);
    revealer.set_valign(valign);
    revealer.set_halign(Align::Fill);
    revealer.set_reveal_child(false);
    revealer
}

/// Preview mount: a regular `TupaiWindow` hosting the shell.
pub fn mount_preview(application: &gtk::Application, view: &Rc<ShellView>) -> tupai::TupaiWindow {
    view.start_tray_apps();
    let window = tupai::TupaiWindow::new(application, "Desktop");
    // A native layer surface is sized by the compositor from its anchors, so
    // preview-only minimums would inflate it (a 560px request on a 38px panel
    // produced an 86px buffer).
    if !view.is_native() {
        window.window().set_default_size(1280, 800);
        window.window().set_size_request(880, 560);
    }
    window.header().set_subtitle(Some("Preview mode · Phase 2"));
    window.content().set_spacing(0);
    window.content().append(view.widget());
    // Ready cue: once per process, whichever mount won.
    view.play_login_cue();

    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let weak = Rc::downgrade(view);
        key.connect_key_pressed(move |_, keyval, _, state| {
            let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let super_down = state
                .intersects(gtk::gdk::ModifierType::SUPER_MASK | gtk::gdk::ModifierType::META_MASK);
            if let Some(view) = weak.upgrade()
                && view.screenshot_open()
            {
                return view.handle_screenshot_key(keyval);
            }
            match keyval {
                // Physical Super only arrives when the compositor forwards it;
                // Ctrl+Space is the reliable fallback on GNOME.
                gtk::gdk::Key::space if ctrl => {
                    if let Some(view) = weak.upgrade() {
                        view.super_key();
                    }
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::Super_L
                | gtk::gdk::Key::Super_R
                | gtk::gdk::Key::Meta_L
                | gtk::gdk::Key::Meta_R => {
                    if let Some(view) = weak.upgrade() {
                        view.super_key();
                    }
                    gtk::glib::Propagation::Stop
                }
                _ if super_down && keyval == gtk::gdk::Key::space => {
                    if let Some(view) = weak.upgrade() {
                        view.super_key();
                    }
                    gtk::glib::Propagation::Stop
                }
                gtk::gdk::Key::Escape => {
                    if let Some(view) = weak.upgrade() {
                        view.apply(ShellEvent::Escape);
                    }
                    gtk::glib::Propagation::Proceed
                }
                gtk::gdk::Key::F11 => {
                    if let Some(view) = weak.upgrade() {
                        view.apply(ShellEvent::ToggleFullscreen);
                    }
                    gtk::glib::Propagation::Stop
                }
                _ => gtk::glib::Propagation::Proceed,
            }
        });
    }
    window.window().add_controller(key);

    // Fit the sheet to the window and refit on resize (the toplevel's
    // `default-width` mirrors its allocation).
    {
        let view = view.clone();
        let window_handle = window.window().clone();
        let refit = move || {
            let width = window_handle.default_width();
            let height = window_handle.default_height();
            if width > 0 && height > 0 {
                view.fit_overview(width, height);
            }
        };
        refit();
        let refit = std::rc::Rc::new(std::cell::RefCell::new(refit));
        {
            let refit = refit.clone();
            window.window().connect_default_width_notify(move |_| {
                (refit.borrow())();
            });
        }
        {
            let refit = refit.clone();
            window.window().connect_default_height_notify(move |_| {
                (refit.borrow())();
            });
        }
    }

    // The clock must stop when the toplevel goes away.
    {
        let view = view.clone();
        window.window().connect_close_request(move |_| {
            view.shutdown();
            gtk::glib::Propagation::Proceed
        });
    }

    window
}

/// Reads the shared `reduced_motion` flag the compositor also honors.
pub(crate) fn appearance_reduced_motion() -> bool {
    let Ok(text) = std::fs::read_to_string(tupai::appearance_path()) else {
        return false;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if matches!(
            key.trim(),
            "reduced_motion" | "reduced-motion" | "reduce_motion" | "reduce-motion"
        ) {
            return matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            );
        }
    }
    false
}

/// Renders a desktop app icon to a 72x72 straight-RGBA runtime file for the
/// compositor's placeholder card. Returns `None` when GTK cannot rasterize it.
fn write_launch_icon_file(icon: &str, token: u64) -> Option<std::path::PathBuf> {
    if gtk::gdk::Display::default().is_none() {
        return None;
    }
    const SIZE: i32 = 72;
    let paintable = crate::panel::app_paintable_at(icon, SIZE);
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(SIZE), f64::from(SIZE));
    let node = snapshot.to_node()?;
    let renderer = gtk::gsk::CairoRenderer::new();
    renderer.realize(None).ok()?;
    let texture = renderer.render_texture(
        &node,
        Some(&gtk::graphene::Rect::new(
            0.0,
            0.0,
            SIZE as f32,
            SIZE as f32,
        )),
    );
    renderer.unrealize();
    let stride = SIZE as usize * 4;
    let mut data = vec![0u8; stride * SIZE as usize];
    texture.download(&mut data, stride);
    let format = texture.format();
    let bgra = format == gtk::gdk::MemoryFormat::B8g8r8a8
        || format == gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied;
    let premultiplied = format == gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied
        || format == gtk::gdk::MemoryFormat::R8g8b8a8Premultiplied;
    for pixel in data.as_chunks_mut::<4>().0 {
        if bgra {
            pixel.swap(0, 2);
        }
        if premultiplied && pixel[3] > 0 && pixel[3] < 255 {
            let alpha = u32::from(pixel[3]);
            for channel in &mut pixel[..3] {
                *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!(
        "delima-launch-icon-{}-{token}.rgba",
        std::process::id()
    ));
    std::fs::write(&path, &data).ok()?;
    Some(path)
}

/// Resolves the `Exec` line for `app_id`.
///
/// The compositor answers `LaunchOrFocus` with the *window*'s app id, which is
/// not always a desktop-entry id: it can be the Wayland app id of a binary the
/// panel pinned, or a bare program name. Three lookups, cheapest first:
///
/// 1. a pinned entry (the panel's own launchers),
/// 2. any installed desktop entry, matched with the compositor's own id rule so
///    `org.gnome.Nautilus` and `nautilus` agree,
/// 3. the id itself as a program on `PATH`, which is how `delima-settings`
///    starts.
fn resolve_launch_command(
    pinned: &[DesktopApp],
    apps: &[DesktopApp],
    app_id: &str,
) -> Option<String> {
    let matches = |app: &&DesktopApp| {
        delima_ipc::app_ids_match(&app.id, app_id) || app.id.eq_ignore_ascii_case(app_id)
    };
    if let Some(app) = pinned.iter().find(matches) {
        return Some(app.exec.clone());
    }
    if let Some(app) = apps.iter().find(matches) {
        return Some(app.exec.clone());
    }
    // No desktop entry: the id may itself be the program to run.
    crate::desktop_apps::resolve_program(app_id).map(|_| app_id.to_string())
}

fn pinned(apps: &[DesktopApp]) -> Vec<DesktopApp> {
    let preferred = [
        "firefox",
        "org.gnome.Nautilus",
        "org.gnome.Terminal",
        "code",
        "org.gnome.TextEditor",
    ];
    let mut out: Vec<DesktopApp> = Vec::new();
    for id in preferred {
        if let Some(app) = apps.iter().find(|app| app.id.eq_ignore_ascii_case(id)) {
            out.push(app.clone());
        }
    }
    for app in apps {
        if out.len() >= 5 {
            break;
        }
        if !out.iter().any(|existing| existing.id == app.id) {
            out.push(app.clone());
        }
    }
    out
}

fn sample_window() -> GtkBox {
    let card = glass_box(Orientation::Vertical, 6, "tupai-window-mock");
    card.set_size_request(420, 190);
    card.set_halign(Align::Center);
    card.set_valign(Align::Center);

    // Center the mock content both ways.
    let center = GtkBox::new(Orientation::Vertical, 6);
    center.set_halign(Align::Center);
    center.set_valign(Align::Center);
    let title = label("DELIMA Desktop", Some("tupai-h2"));
    title.set_halign(Align::Center);
    let body = label(
        "Preview shell · Ctrl+Space opens the drawer",
        Some("tupai-dim"),
    );
    body.set_halign(Align::Center);
    center.append(&title);
    center.append(&body);
    card.append(&center);
    card.set_valign(Align::Center);
    card
}

/// The cue a clipboard report plays, if any.
///
/// A blank copy never reaches the history, so it must not reach the speaker
/// either: `Rejected` is the compositor echoing an empty selection.
fn clipboard_cue(recorded: crate::clipboard::Recorded) -> Option<SoundEvent> {
    match recorded {
        crate::clipboard::Recorded::Rejected => None,
        crate::clipboard::Recorded::Inserted | crate::clipboard::Recorded::Promoted => {
            Some(SoundEvent::DelimaClipboardCopy)
        }
    }
}

/// Steps the active workspace index across the modular ring and returns the
/// `1`-based target workspace for `Command::SwitchWorkspace`.
fn step_workspace_ring(pins: &PinState, step: isize) -> Option<usize> {
    let count = pins.workspace_count();
    if count <= 1 {
        return None;
    }
    let current = pins.workspace() as isize;
    let next = (current + step).rem_euclid(count as isize) as usize;
    if next != pins.workspace() {
        pins.set_workspace(next);
    }
    Some(next + 1)
}

/// Hardware function-key action forwarded by the compositor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HardwareAction {
    VolumeUp,
    VolumeDown,
    VolumeMute,
    MicMute,
    BrightnessUp,
    BrightnessDown,
    MediaPlayPause,
    MediaNext,
    MediaPrev,
    Screenshot,
    RecordToggle,
}

fn parse_hardware_action(action: &str) -> Option<HardwareAction> {
    match action {
        "volume-up" => Some(HardwareAction::VolumeUp),
        "volume-down" => Some(HardwareAction::VolumeDown),
        "volume-mute" => Some(HardwareAction::VolumeMute),
        "mic-mute" => Some(HardwareAction::MicMute),
        "brightness-up" => Some(HardwareAction::BrightnessUp),
        "brightness-down" => Some(HardwareAction::BrightnessDown),
        "media-play-pause" => Some(HardwareAction::MediaPlayPause),
        "media-next" => Some(HardwareAction::MediaNext),
        "media-prev" => Some(HardwareAction::MediaPrev),
        "screenshot" => Some(HardwareAction::Screenshot),
        "record-toggle" => Some(HardwareAction::RecordToggle),
        _ => None,
    }
}

impl Drop for ShellView {
    fn drop(&mut self) {
        self.stop_rotation();
    }
}

fn wallpaper_stack() -> gtk::Stack {
    let stack = gtk::Stack::builder()
        .transition_duration(400)
        .vexpand(true)
        .hexpand(true)
        .build();
    stack.connect_transition_running_notify(prune_wallpapers);
    stack
}

fn prune_wallpapers(stack: &gtk::Stack) {
    if stack.is_transition_running() {
        return;
    }
    let mut child = stack.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if Some(&widget) != stack.visible_child().as_ref() {
            stack.remove(&widget);
        }
    }
}

/// Picks the wallpaper to paint at startup.
///
/// An explicit CLI path wins; otherwise the saved appearance wallpaper is
/// adopted so every login/relog renders the configured backdrop immediately.
/// Missing files are ignored so the built-in gradient stays as a fallback.
fn resolve_initial_wallpaper(
    cli_arg: Option<PathBuf>,
    theme_wallpaper: Option<PathBuf>,
) -> Option<PathBuf> {
    cli_arg.or(theme_wallpaper).filter(|path| path.is_file())
}

/// Clear gap between the transient toast and the chrome below it.
const TOAST_GAP: i32 = 8;
/// Bottom margin of the toast while the fullscreen quick island is visible:
/// the island window's 10px bottom margin + its visible pill (34px min-height
/// + 1px borders + 6px top/bottom CSS margin) + the 8px clearance gap.
const TOAST_ISLAND_MARGIN_BOTTOM: i32 = 60;
/// Bottom margin of the toast when no bottom chrome is visible.
const TOAST_EDGE_MARGIN_BOTTOM: i32 = 10;

/// Bottom margin that keeps the notification/screenshot toast clear of the
/// bottom bar in every shell mode.
///
/// The `delima-toast` layer surface uses `exclusive_zone = -1`, so this margin
/// is measured from the screen's bottom edge rather than the compositor's
/// exclusive zone (which would otherwise add the panel height a second time).
#[must_use]
pub fn toast_margin_bottom(mode: ShellMode, panel_height: i32) -> i32 {
    match mode {
        ShellMode::Normal | ShellMode::Drawer | ShellMode::WorkspaceOverview => {
            panel_height.max(0) + TOAST_GAP
        }
        ShellMode::FullscreenPeek | ShellMode::FullscreenDrawer => TOAST_ISLAND_MARGIN_BOTTOM,
        ShellMode::Fullscreen => TOAST_EDGE_MARGIN_BOTTOM,
    }
}

/// Which vertical edge hosts the transient toast.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToastAnchor {
    #[allow(dead_code)]
    Top,
    Bottom,
}

/// Resolved anchor, margins and reveal animation for the transient toast.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToastPlacement {
    pub anchor: ToastAnchor,
    pub margin_top: i32,
    pub margin_bottom: i32,
    pub margin_right: i32,
    pub transition: RevealerTransitionType,
    /// Vertical alignment of the toast revealer in preview mode.
    pub valign: Align,
}

/// Gap between the toast and the top/right output edges.
const TOAST_EDGE_MARGIN: i32 = 10;

/// Picks where the transient toast lives for the current shell mode.
///
/// The toast always stays at Bottom | Right and slides up in every mode; only
/// the bottom margin changes to clear whatever chrome is visible there.
#[must_use]
pub fn toast_placement(mode: ShellMode, panel_height: i32) -> ToastPlacement {
    ToastPlacement {
        anchor: ToastAnchor::Bottom,
        margin_top: 0,
        margin_bottom: toast_margin_bottom(mode, panel_height).max(0),
        margin_right: TOAST_EDGE_MARGIN,
        transition: RevealerTransitionType::SlideUp,
        valign: Align::End,
    }
}

/// Picks the live window an SNI chip or its exported `Show`/`Open` row reveals.
///
/// The tray item id (`serein`) and the toplevel app id
/// (`cz.viceverse.serein`) frequently differ, so both sides use the shared
/// `app_ids_match` rule. A focused visible window wins, then the first visible
/// one, then a minimized window so restore still has a target.
fn tray_window_id(windows: &[RunningWindow], tray_id: &str) -> Option<u32> {
    if tray_id.trim().is_empty() {
        return None;
    }
    let mut first_visible = None;
    let mut first = None;
    for window in windows {
        if !delima_ipc::app_ids_match(&window.app_id, tray_id) {
            continue;
        }
        if window.focused && !window.minimized {
            return Some(window.id);
        }
        if !window.minimized && first_visible.is_none() {
            first_visible = Some(window.id);
        }
        first.get_or_insert(window.id);
    }
    first_visible.or(first)
}

/// Focuses the window behind a tray chip after the application's own action.
///
/// `Activate` and an exported `Show` row can leave a client-minimized window
/// hidden; the compositor `FocusWindow` command restores it and switches to its
/// workspace. A tray-only daemon with no toplevel simply has nothing to focus.
fn restore_tray_window(windows: &WindowFeed, bridge: &Bridge, tray_id: &str) {
    if let Some(id) = tray_window_id(&windows.get(), tray_id) {
        bridge.send(delima_ipc::Command::FocusWindow(id));
    }
}

/// Maps one SNI item onto the Side Panel chip model.
fn tray_app_item(item: crate::backends::sni::Item) -> TrayAppItem {
    let crate::backends::sni::Item {
        key,
        id,
        title,
        icon_name,
        icon_path,
        tooltip,
        ..
    } = item;
    let name = if !title.trim().is_empty() {
        title
    } else if let Some(tooltip) = tooltip.filter(|text| !text.trim().is_empty()) {
        tooltip
    } else if !id.trim().is_empty() {
        id.clone()
    } else {
        "Tray App".to_string()
    };
    let icon_name = if !icon_name.trim().is_empty() {
        icon_name
    } else if !id.trim().is_empty() {
        id.to_ascii_lowercase().replace(' ', "-")
    } else {
        "application-x-executable".to_string()
    };
    TrayAppItem {
        id: key,
        restore_id: if !id.trim().is_empty() { id } else { name.clone() },
        name,
        icon_name,
        icon_path,
    }
}

/// Computes the compositor overlay/tray/sidepanel gates from shell state.
///
/// The overlay gate is true only while a full-screen sheet (Drawer or
/// Workspace Overview) or the screenshot picker owns the screen.
#[cfg(any(feature = "layer-shell", test))]
fn layer_gate_state(
    mode: ShellMode,
    screenshot: bool,
    active_tray: Option<TrayPage>,
    side_panel: bool,
) -> (bool, bool, bool) {
    (
        mode.drawer_open() || mode.workspace_overview_open() || screenshot,
        active_tray.is_some(),
        side_panel,
    )
}

/// Computes the fullscreen Overview's content `(width, height)`.
///
/// The overview owns the output minus a comfortable outer margin on every side
/// (see [`crate::drawer::OVERVIEW_MARGIN`]); the revealer, not the sheet, is
/// what fills the screen.
fn sheet_dimensions(output_w: i32, output_h: i32) -> (i32, i32) {
    let margin = crate::drawer::OVERVIEW_MARGIN * 2;
    let width = (output_w - margin).max(480);
    let height = (output_h - margin).max(360);
    (width, height)
}

/// True when `(x, y)` in `root` picks the Workspace Overview strip or one of
/// its cells, so a click on a card is not mistaken for an outside dismiss.
fn workspace_overview_card_hit(root: &gtk::Widget, cards: &[gtk::Widget], x: f64, y: f64) -> bool {
    let Some(picked) = root.pick(x, y, gtk::PickFlags::DEFAULT) else {
        return false;
    };
    cards
        .iter()
        .any(|card| picked == *card || picked.is_ancestor(card))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    fn native_mode_never_attaches_the_panel_to_the_preview_revealer() {
        let _gtk = crate::gtk_test_lock::lock();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-native-panel-{}-{unique}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(path.clone());
        let view = ShellView::new_with_mode(Vec::new(), theme, None, true);
        assert!(view.native);
        assert!(
            view.revealers.panel.child().is_none(),
            "a native panel must be hosted only by the layer window"
        );
        assert!(
            view.panel.widget().parent().is_none(),
            "the panel is mounted by `mount_native`, not the preview tree"
        );

        // Entering Workspace Overview used to hide the preview revealer and
        // unmap this reparented panel through its stale child pointer.
        view.apply(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(view.mode(), ShellMode::WorkspaceOverview);
        assert!(view.revealers.panel.child().is_none());

        view.shutdown();
        let _ = std::fs::remove_file(path);
    }

    #[gtk::test]
    fn center_camera_refresh_updates_the_panel_while_overview_stays_open() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        view.apply(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(view.mode(), ShellMode::WorkspaceOverview);

        // The compositor's `SnapDominant` answer arrives as `CameraPos`; the
        // panel must adopt it without closing the Overview.
        view.set_camera_pos(500, 2, 4);
        assert_eq!(view.mode(), ShellMode::WorkspaceOverview);
        assert_eq!(view.panel.workspace_camera(), (500, 1, 4));
        assert_eq!(
            view.panel.workspace_tooltip().as_deref(),
            Some("Workspace 2 of 4 (scroll or drag to switch)")
        );

        view.set_camera_pos(0, 1, 4);
        assert_eq!(view.mode(), ShellMode::WorkspaceOverview);
        assert_eq!(view.panel.workspace_camera(), (0, 0, 4));

        view.shutdown();
        let _ = std::fs::remove_file(appearance_path);
    }

    #[gtk::test]
    fn tray_only_marker_filters_the_taskbar_but_keeps_the_restore_snapshot() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        let hidden = RunningWindow {
            id: 1,
            app_id: "cz.viceverse.serein".into(),
            title: "Serein".into(),
            workspace: 1,
            focused: false,
            minimized: true,
            visible: false,
            geometry: delima_ipc::WindowGeometry::default(),
            parent_id: None,
            skip_taskbar: false,
        };
        view.set_windows(vec![hidden.clone()]);
        assert!(
            !view.tray_only.borrow().hides(&hidden),
            "an ordinary minimize stays in the taskbar"
        );

        view.mark_tray_only("serein");
        assert!(view.tray_only.borrow().hides(&hidden));
        assert_eq!(
            view.windows.get(),
            vec![hidden.clone()],
            "the restore/overview snapshot still owns the hidden window"
        );

        // Restoring it clears the marker and the taskbar slot returns.
        let mut restored = hidden;
        restored.minimized = false;
        restored.visible = true;
        view.set_windows(vec![restored.clone()]);
        assert!(!view.tray_only.borrow().hides(&restored));

        view.shutdown();
        let _ = std::fs::remove_file(appearance_path);
    }

    #[gtk::test]
    fn alt_tab_hides_the_hud_when_every_window_is_skipped() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        let window = |id: u32, skip_taskbar: bool| RunningWindow {
            id,
            app_id: "cz.viceverse.serein".into(),
            title: format!("Window {id}"),
            workspace: 1,
            focused: false,
            minimized: false,
            visible: true,
            geometry: delima_ipc::WindowGeometry::default(),
            parent_id: None,
            skip_taskbar,
        };
        view.set_windows(vec![window(1, false), window(2, true)]);

        view.alt_tab_open(&[1, 2], 1);
        assert!(view.alt_tab.is_open());
        assert_eq!(view.alt_tab.item_count(), 1);

        view.alt_tab_open(&[2], 0);
        assert!(
            !view.alt_tab.is_open(),
            "an all-skipped list must close the HUD"
        );
        assert!(!view.revealers.alt_tab.reveals_child());

        view.shutdown();
        let _ = std::fs::remove_file(appearance_path);
    }

    #[test]
    fn tray_chip_window_lookup_matches_app_ids_and_prefers_visible_windows() {
        let window = |id, app_id: &str, focused, minimized, visible| RunningWindow {
            id,
            app_id: app_id.into(),
            title: String::new(),
            workspace: 1,
            focused,
            minimized,
            visible,
            geometry: delima_ipc::WindowGeometry {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
            parent_id: None,
            skip_taskbar: false,
        };
        let windows = vec![
            window(1, "cz.viceverse.serein", false, true, false),
            window(2, "cz.viceverse.serein", false, false, true),
            window(3, "org.example.other", true, false, true),
        ];
        assert_eq!(tray_window_id(&windows, "serein"), Some(2));
        assert_eq!(tray_window_id(&windows, "cz.viceverse.serein"), Some(2));
        assert_eq!(tray_window_id(&windows, "other"), Some(3));
        assert_eq!(tray_window_id(&windows, "unknown"), None);
        assert_eq!(tray_window_id(&windows, ""), None);

        let minimized_only = vec![window(4, "cz.viceverse.serein", false, true, false)];
        assert_eq!(
            tray_window_id(&minimized_only, "serein"),
            Some(4),
            "a minimized window is still a restore target"
        );

        let focused = vec![
            window(5, "serein", false, false, true),
            window(6, "serein", true, false, true),
        ];
        assert_eq!(tray_window_id(&focused, "serein"), Some(6));
    }

    #[test]
    fn initial_wallpaper_prefers_the_theme_wallpaper_when_cli_is_absent() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let saved = std::env::temp_dir().join(format!(
            "delima-shell-wallpaper-{}-{unique}.png",
            std::process::id()
        ));
        std::fs::write(&saved, b"wallpaper").expect("create temporary wallpaper");

        assert_eq!(
            resolve_initial_wallpaper(None, Some(saved.clone())),
            Some(saved.clone())
        );
        // A missing file falls back to the built-in gradient.
        let missing = saved.with_extension("missing");
        assert_eq!(resolve_initial_wallpaper(None, Some(missing)), None);
        let _ = std::fs::remove_file(&saved);

        let cli = std::env::temp_dir().join(format!(
            "delima-shell-wallpaper-cli-{}-{unique}.png",
            std::process::id()
        ));
        std::fs::write(&cli, b"cli").expect("create temporary cli wallpaper");
        assert_eq!(
            resolve_initial_wallpaper(Some(cli.clone()), Some(PathBuf::from("/nope"))),
            Some(cli.clone())
        );
        let _ = std::fs::remove_file(&cli);
    }

    #[cfg(feature = "layer-shell")]
    #[test]
    fn workspace_overview_keeps_the_bottom_panel() {
        assert_eq!(
            ShellView::bar_mode_for(ShellMode::WorkspaceOverview, false),
            crate::layer_mount::BarMode::Panel
        );
        assert_eq!(
            ShellView::bar_mode_for(ShellMode::WorkspaceOverview, true),
            crate::layer_mount::BarMode::Hidden
        );
        assert_eq!(
            ShellView::bar_mode_for(ShellMode::Normal, false),
            crate::layer_mount::BarMode::Panel
        );
        assert_eq!(
            ShellView::bar_mode_for(ShellMode::Fullscreen, true),
            crate::layer_mount::BarMode::Hidden
        );
    }

    #[test]
    fn toast_placement_is_always_bottom_right_slide_up() {
        for mode in [
            ShellMode::Normal,
            ShellMode::Drawer,
            ShellMode::Fullscreen,
            ShellMode::WorkspaceOverview,
            ShellMode::FullscreenPeek,
            ShellMode::FullscreenDrawer,
        ] {
            let placement = toast_placement(mode, 38);
            assert_eq!(placement.anchor, ToastAnchor::Bottom, "{mode:?}");
            assert_eq!(placement.margin_top, 0, "{mode:?}");
            assert_eq!(
                placement.margin_bottom,
                toast_margin_bottom(mode, 38).max(0),
                "{mode:?}"
            );
            assert_eq!(placement.margin_right, 10, "{mode:?}");
            assert_eq!(
                placement.transition,
                RevealerTransitionType::SlideUp,
                "{mode:?}"
            );
            assert_eq!(placement.valign, Align::End, "{mode:?}");
        }
        let normal = toast_placement(ShellMode::Normal, 38);
        assert_eq!(normal.margin_bottom, 46);
    }

    #[test]
    fn toast_margin_clears_the_bottom_bar_in_every_mode() {
        assert_eq!(toast_margin_bottom(ShellMode::Normal, 38), 46);
        assert_eq!(toast_margin_bottom(ShellMode::Normal, 46), 54);
        assert_eq!(toast_margin_bottom(ShellMode::Drawer, 34), 42);
        assert_eq!(toast_margin_bottom(ShellMode::FullscreenPeek, 38), 60);
        assert_eq!(toast_margin_bottom(ShellMode::FullscreenDrawer, 38), 60);
        assert_eq!(toast_margin_bottom(ShellMode::Fullscreen, 38), 10);
        assert_eq!(toast_margin_bottom(ShellMode::WorkspaceOverview, 38), 46);
    }

    #[test]
    fn hardware_actions_map_from_compositor_names() {
        assert_eq!(
            parse_hardware_action("volume-up"),
            Some(HardwareAction::VolumeUp)
        );
        assert_eq!(
            parse_hardware_action("volume-down"),
            Some(HardwareAction::VolumeDown)
        );
        assert_eq!(
            parse_hardware_action("volume-mute"),
            Some(HardwareAction::VolumeMute)
        );
        assert_eq!(
            parse_hardware_action("mic-mute"),
            Some(HardwareAction::MicMute)
        );
        assert_eq!(
            parse_hardware_action("brightness-up"),
            Some(HardwareAction::BrightnessUp)
        );
        assert_eq!(
            parse_hardware_action("brightness-down"),
            Some(HardwareAction::BrightnessDown)
        );
        assert_eq!(
            parse_hardware_action("media-play-pause"),
            Some(HardwareAction::MediaPlayPause)
        );
        assert_eq!(
            parse_hardware_action("media-next"),
            Some(HardwareAction::MediaNext)
        );
        assert_eq!(
            parse_hardware_action("media-prev"),
            Some(HardwareAction::MediaPrev)
        );
        assert_eq!(
            parse_hardware_action("screenshot"),
            Some(HardwareAction::Screenshot)
        );
        assert_eq!(
            parse_hardware_action("record-toggle"),
            Some(HardwareAction::RecordToggle)
        );
        assert_eq!(parse_hardware_action("unknown"), None);
    }

    #[test]
    fn a_clipboard_report_plays_a_cue_only_when_it_stored_something() {
        use crate::clipboard::Recorded;
        assert_eq!(
            clipboard_cue(Recorded::Inserted),
            Some(SoundEvent::DelimaClipboardCopy)
        );
        assert_eq!(
            clipboard_cue(Recorded::Promoted),
            Some(SoundEvent::DelimaClipboardCopy),
            "re-copying a known entry is still a copy"
        );
        // An empty selection is the compositor echoing, not a user action.
        assert_eq!(clipboard_cue(Recorded::Rejected), None);
    }

    #[test]
    fn a_notification_plays_the_cue_its_urgency_asks_for() {
        use delima_system::notifications::Urgency;
        assert_eq!(
            sound::notification_event(Urgency::Critical, ""),
            SoundEvent::DialogError
        );
        assert_eq!(
            sound::notification_event(Urgency::Normal, ""),
            SoundEvent::MessageNewInstant
        );
        assert_eq!(
            sound::notification_event(Urgency::Normal, "dialog-warning-symbolic"),
            SoundEvent::DialogWarning
        );
    }

    #[test]
    fn overview_fills_the_output_minus_its_outer_margin() {
        let (w704, h704) = sheet_dimensions(1358, 704);
        assert_eq!((w704, h704), (1358 - 48, 704 - 48));

        let (w1080, h1080) = sheet_dimensions(1920, 1080);
        assert_eq!((w1080, h1080), (1920 - 48, 1080 - 48));

        // Tiny surfaces keep a usable content box instead of collapsing.
        let (wsmall, hsmall) = sheet_dimensions(300, 200);
        assert_eq!((wsmall, hsmall), (480, 360));
    }

    fn app(id: &str, exec: &str) -> DesktopApp {
        DesktopApp {
            name: id.to_string(),
            icon: String::new(),
            exec: exec.to_string(),
            id: id.to_string(),
            wm_class: None,
        }
    }

    #[test]
    fn a_resolved_launch_starts_the_pinned_app() {
        // The compositor answers `LaunchOrFocus` with `Launch`; the shell must
        // run the entry, not send another request (which never terminates).
        let pinned = vec![app("org.gnome.Nautilus", "nautilus --new-window %U")];
        assert_eq!(
            resolve_launch_command(&pinned, &pinned, "org.gnome.Nautilus").as_deref(),
            Some("nautilus --new-window %U")
        );
    }

    #[test]
    fn an_unpinned_installed_app_still_launches() {
        let pinned = vec![app("firefox", "firefox %u")];
        let installed = vec![
            app("firefox", "firefox %u"),
            app("org.gnome.TextEditor", "gnome-text-editor %U"),
        ];
        assert_eq!(
            resolve_launch_command(&pinned, &installed, "org.gnome.TextEditor").as_deref(),
            Some("gnome-text-editor %U")
        );
    }

    #[test]
    fn a_window_app_id_matches_its_desktop_entry() {
        // A Wayland window reports the app id, which need not match the entry
        // id byte for byte; the compositor's own rule decides.
        let pinned = vec![app("org.gnome.Nautilus", "nautilus")];
        assert_eq!(
            resolve_launch_command(&pinned, &pinned, "nautilus").as_deref(),
            Some("nautilus")
        );
        assert_eq!(
            resolve_launch_command(&pinned, &pinned, "org.gnome.Nautilus").as_deref(),
            Some("nautilus")
        );
    }

    #[test]
    fn a_binary_app_id_launches_as_a_program() {
        // `delima-settings` is not installed as a desktop entry in every
        // session; the id is the program name, so it must still start.
        let resolved = resolve_launch_command(&[], &[], "sh");
        assert_eq!(resolved.as_deref(), Some("sh"));
        assert_eq!(
            resolve_launch_command(&[], &[], "no-such-program-xyz"),
            None
        );
    }

    #[test]
    fn an_unknown_app_resolves_to_nothing_rather_than_looping() {
        assert_eq!(resolve_launch_command(&[], &[], "com.example.Absent"), None);
    }

    #[test]
    fn launcher_grid_uses_compact_start_sheet_columns() {
        assert_eq!(crate::drawer::launcher_columns(560), 4);
        assert_eq!(crate::drawer::launcher_columns(500), 4);
        assert_eq!(crate::drawer::launcher_columns(720), 5);
    }

    #[test]
    fn workspace_pill_scroll_steps_across_modular_ring() {
        let pins = PinState::new(Vec::new());
        assert_eq!(pins.workspace(), 0);

        // Scroll up from WS 1 wraps backward to WS 4.
        assert_eq!(step_workspace_ring(&pins, -1), Some(4));
        assert_eq!(pins.workspace(), 3);

        // Scroll down from WS 4 wraps forward to WS 1.
        assert_eq!(step_workspace_ring(&pins, 1), Some(1));
        assert_eq!(pins.workspace(), 0);

        // Normal forward step WS 1 -> WS 2.
        assert_eq!(step_workspace_ring(&pins, 1), Some(2));
        assert_eq!(pins.workspace(), 1);
    }

    #[gtk::test]
    fn rotation_waits_for_both_unlock_and_fullscreen_exit() {
        let _gtk = crate::gtk_test_lock::lock();
        let path =
            std::env::temp_dir().join(format!("delima-rotation-{}.conf", std::process::id()));
        tupai::save_appearance(
            &path,
            tupai::Appearance {
                desktop_icons_enabled: false,
                ..Default::default()
            },
        )
        .unwrap();
        let theme = ThemeManager::install_with_path(path.clone());
        let view = ShellView::new_with_mode(Vec::new(), theme.clone(), None, false);
        theme.set_wallpaper_playlist(vec!["/a.png".into(), "/b.png".into()]);
        assert!(view.rotation.borrow().is_none());
        theme.set_wallpaper_interval_secs(300);
        assert!(view.rotation.borrow().is_some());
        view.set_fullscreen(true);
        assert!(view.rotation.borrow().is_none());
        view.handle_lock_state(true);
        view.set_fullscreen(false);
        theme.set_wallpaper(Some("/b.png".into()));
        assert!(view.rotation.borrow().is_none());
        assert!(view.wallpaper_path.borrow().is_none());
        view.handle_lock_state(false);
        assert!(view.rotation.borrow().is_some());
        assert_eq!(*view.wallpaper_path.borrow(), theme.wallpaper());
        view.handle_lock_state(true);
        assert!(view.rotation.borrow().is_none());
        view.set_fullscreen(true);
        view.handle_lock_state(false);
        assert!(view.rotation.borrow().is_none());
        view.set_fullscreen(false);
        assert!(view.rotation.borrow().is_some());
        theme.set_wallpaper_interval_secs(0);
        assert!(view.rotation.borrow().is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[gtk::test]
    fn set_fullscreen_cleanly_toggles_island_and_panel_repeatedly() {
        let _gtk = crate::gtk_test_lock::lock();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let appearance_path = std::env::temp_dir().join(format!(
            "delima-shell-fullscreen-toggle-{}-{unique}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(appearance_path.clone());
        let view = ShellView::new_with_mode(Vec::new(), theme, None, false);

        for _ in 0..4 {
            assert_eq!(view.mode(), ShellMode::Normal);
            assert!(view.revealers.panel.reveals_child());
            assert!(view.revealers.panel.can_target());
            assert!(!view.revealers.bottom_island.reveals_child());
            assert!(!view.revealers.bottom_island.can_target());

            // Open a tray popover on the normal workspace, then scroll into a
            // fullscreen workspace: panel and popovers hide cleanly.
            view.apply(ShellEvent::ToggleTray(TrayPage::Wifi));
            assert!(view.quick_open());
            view.set_fullscreen(true);
            assert_eq!(view.mode(), ShellMode::Fullscreen);
            assert!(!view.quick_open());
            assert!(!view.revealers.quick.reveals_child());
            assert!(!view.revealers.quick.can_target());
            assert!(!view.revealers.panel.reveals_child());
            assert!(!view.revealers.panel.can_target());
            assert!(!view.revealers.bottom_island.reveals_child());

            // Super raises the FullscreenIsland; open Clipboard + SidePanel.
            view.super_key();
            assert_eq!(view.mode(), ShellMode::FullscreenPeek);
            assert!(view.revealers.bottom_island.reveals_child());
            assert!(view.revealers.bottom_island.can_target());
            view.toggle_clipboard();
            assert!(view.quick_open());

            // Scroll out of the fullscreen workspace: island and popovers hide
            // and the BottomPanel is restored cleanly.
            view.set_fullscreen(false);
            assert_eq!(view.mode(), ShellMode::Normal);
            assert!(!view.quick_open());
            assert!(!view.side_panel_open());
            assert!(!view.revealers.quick.reveals_child());
            assert!(!view.revealers.quick.can_target());
            assert!(!view.revealers.quick_scrim.is_visible());
            assert!(!view.revealers.bottom_island.reveals_child());
            assert!(!view.revealers.bottom_island.can_target());
            assert!(view.revealers.panel.reveals_child());
            assert!(view.revealers.panel.can_target());
        }

        view.shutdown();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn fullscreen_transitions_keep_the_overlay_gate_closed() {
        let _gtk = crate::gtk_test_lock::lock();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let appearance_path = std::env::temp_dir().join(format!(
            "delima-shell-gate-{}-{unique}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(appearance_path.clone());
        let view = ShellView::new_with_mode(Vec::new(), theme, None, false);

        assert_eq!(view.current_layer_gate(), (false, false, false));
        view.set_fullscreen(true);
        assert_eq!(view.mode(), ShellMode::Fullscreen);
        assert_eq!(view.current_layer_gate().0, false);

        view.super_key();
        assert_eq!(view.mode(), ShellMode::FullscreenPeek);
        assert_eq!(view.current_layer_gate().0, false);

        // A tray popover over the peeked island uses only the tray gate.
        view.toggle_clipboard();
        assert_eq!(view.current_layer_gate(), (false, true, false));
        view.apply(ShellEvent::Escape);
        assert_eq!(view.current_layer_gate(), (false, false, false));

        // Peek -> full drawer opens the overlay gate; closing restores false.
        view.super_key();
        assert_eq!(view.mode(), ShellMode::FullscreenDrawer);
        assert_eq!(view.current_layer_gate().0, true);
        view.apply(ShellEvent::CloseDrawer);
        assert_eq!(view.mode(), ShellMode::Fullscreen);
        assert_eq!(view.current_layer_gate().0, false);

        // Fullscreen <-> Workspace Overview never leaves the gate stuck on.
        view.apply(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(view.mode(), ShellMode::WorkspaceOverview);
        assert_eq!(view.current_layer_gate().0, true);
        view.apply(ShellEvent::CloseWorkspaceOverview);
        assert_eq!(view.mode(), ShellMode::Fullscreen);
        assert_eq!(view.current_layer_gate().0, false);

        // Desktop Drawer and Oversight close back to a closed gate.
        view.set_fullscreen(false);
        assert_eq!(view.mode(), ShellMode::Normal);
        view.open_drawer();
        assert_eq!(view.mode(), ShellMode::Drawer);
        assert_eq!(view.current_layer_gate().0, true);
        view.apply(ShellEvent::Escape);
        assert_eq!(view.mode(), ShellMode::Normal);
        assert_eq!(view.current_layer_gate().0, false);

        // The screenshot picker also owns the overlay gate on its own.
        assert_eq!(
            layer_gate_state(ShellMode::Fullscreen, true, None, false),
            (true, false, false)
        );
        assert_eq!(
            layer_gate_state(ShellMode::FullscreenPeek, false, None, false),
            (false, false, false)
        );

        view.shutdown();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn toast_can_target_toggles_with_show_and_hide() {
        let _gtk = crate::gtk_test_lock::lock();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let appearance_path = std::env::temp_dir().join(format!(
            "delima-shell-toast-target-{}-{unique}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(appearance_path.clone());
        let view = ShellView::new_with_mode(Vec::new(), theme, None, false);

        // Hidden initially: neither the revealer nor the toast content may
        // swallow pointer input.
        assert!(!view.revealers.toast.can_target());
        assert!(!view.toast.widget().can_target());

        view.show_toast("Title", "Body");
        assert!(view.revealers.toast.can_target());
        assert!(view.toast.widget().can_target());
        assert_eq!(
            view.revealers.toast.transition_type(),
            RevealerTransitionType::SlideUp
        );
        assert_eq!(view.revealers.toast.margin_bottom(), 46);

        // Moving into the Launcher keeps the toast at Bottom | Right while
        // updating its bottom margin, and a state update while already inside
        // keeps it visible.
        view.open_drawer();
        assert_eq!(view.mode(), ShellMode::Drawer);
        assert_eq!(
            view.revealers.toast.transition_type(),
            RevealerTransitionType::SlideUp
        );
        assert_eq!(view.revealers.toast.margin_top(), 0);
        assert_eq!(
            view.revealers.toast.margin_bottom(),
            toast_margin_bottom(ShellMode::Drawer, view.config.panel_size().height())
        );
        assert_eq!(view.revealers.toast.valign(), Align::End);
        view.show_toast("Still", "Visible");
        assert!(view.revealers.toast.reveals_child());
        assert_eq!(
            view.revealers.toast.transition_type(),
            RevealerTransitionType::SlideUp
        );

        view.hide_toast();
        assert!(!view.revealers.toast.can_target());
        assert!(!view.toast.widget().can_target());

        // Back to Normal: the revealer stays at Bottom | Right with no stale
        // top margin or transition.
        view.apply(ShellEvent::Escape);
        assert_eq!(view.mode(), ShellMode::Normal);
        assert_eq!(
            view.revealers.toast.transition_type(),
            RevealerTransitionType::SlideUp
        );
        assert_eq!(view.revealers.toast.margin_top(), 0);
        assert_eq!(view.revealers.toast.margin_bottom(), 46);
        assert_eq!(view.revealers.toast.valign(), Align::End);

        view.shutdown();
        let _ = std::fs::remove_file(&appearance_path);
    }

    fn gtk_view() -> (Rc<ShellView>, PathBuf) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let appearance_path = std::env::temp_dir().join(format!(
            "delima-shell-overview-input-{}-{unique}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(appearance_path.clone());
        (
            ShellView::new_with_mode(Vec::new(), theme, None, false),
            appearance_path,
        )
    }

    fn named_click(widget: &gtk::Widget, name: &str) -> gtk::GestureClick {
        let controllers = widget.observe_controllers();
        for index in 0..controllers.n_items() {
            let controller = controllers.item(index);
            if let Some(click) =
                controller.and_then(|controller| controller.downcast::<gtk::GestureClick>().ok())
                && click.name().as_deref() == Some(name)
            {
                return click;
            }
        }
        panic!("missing GestureClick `{name}` on {widget:?}");
    }

    fn emit_press(click: &gtk::GestureClick, x: f64, y: f64) {
        click.emit_by_name::<()>("pressed", &[&1i32, &x, &y]);
    }

    fn find_notification_badge(widget: &gtk::Widget) -> Option<gtk::Label> {
        if let Ok(label) = widget.clone().downcast::<gtk::Label>()
            && label.has_css_class("tupai-badge-overlay")
        {
            return Some(label);
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(found) = find_notification_badge(&current) {
                return Some(found);
            }
            child = current.next_sibling();
        }
        None
    }

    #[gtk::test]
    fn notification_store_updates_both_badges_without_layout_shift() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        let panel_badge =
            find_notification_badge(view.panel.widget().upcast_ref()).expect("panel badge");
        let island_badge =
            find_notification_badge(view.island.widget().upcast_ref()).expect("island badge");
        let baseline = (
            view.panel
                .widget()
                .measure(gtk::Orientation::Horizontal, -1),
            view.island
                .widget()
                .measure(gtk::Orientation::Horizontal, -1),
        );
        for (target, expected) in [
            (1usize, "1"),
            (9, "9"),
            (10, "10"),
            (99, "99"),
            (100, "99+"),
        ] {
            while view.notifications.len() < target {
                view.notifications.push("Title", "Body", "test");
            }
            for badge in [&panel_badge, &island_badge] {
                assert!(badge.is_visible(), "target={target}");
                assert_eq!(badge.label().as_str(), expected, "target={target}");
                assert!(!badge.can_target(), "target={target}");
            }
            assert_eq!(
                (
                    view.panel
                        .widget()
                        .measure(gtk::Orientation::Horizontal, -1),
                    view.island
                        .widget()
                        .measure(gtk::Orientation::Horizontal, -1),
                ),
                baseline,
                "badge count {target} changed horizontal measurement"
            );
        }
        view.notifications.clear();
        assert_eq!(view.notifications.len(), 0);
        for badge in [&panel_badge, &island_badge] {
            assert!(!badge.is_visible(), "cleared notifications hide the badge");
        }
        assert_eq!(
            (
                view.panel
                    .widget()
                    .measure(gtk::Orientation::Horizontal, -1),
                view.island
                    .widget()
                    .measure(gtk::Orientation::Horizontal, -1),
            ),
            baseline
        );
        view.shutdown();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn fullscreen_edge_lock_updates_island_and_toasts_only_when_changed_in_fullscreen() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();

        view.set_fullscreen(true);
        view.apply(ShellEvent::Super);
        assert_eq!(view.state.borrow().mode(), ShellMode::FullscreenPeek);
        view.apply(ShellEvent::ToggleTray(TrayPage::Clipboard));
        view.apply(ShellEvent::FullscreenEdgeLock(true));
        assert_eq!(view.active_tray(), None);
        view.apply(ShellEvent::IslandEdgeHover(true));
        assert_eq!(view.state.borrow().mode(), ShellMode::Fullscreen);
        assert!(view.island.edge_locked());
        assert!(view.state.borrow().edge_locked());
        assert!(view.revealers.toast.reveals_child());

        view.hide_toast();
        view.fullscreen_edge_lock_changed(true);
        assert!(
            !view.revealers.toast.reveals_child(),
            "an unchanged lock state must not repeat the toast"
        );

        view.fullscreen_edge_lock_changed(false);
        assert!(!view.island.edge_locked());
        assert!(view.revealers.toast.reveals_child());

        view.hide_toast();
        view.set_fullscreen(false);
        view.fullscreen_edge_lock_changed(true);
        assert!(view.island.edge_locked());
        assert!(
            !view.revealers.toast.reveals_child(),
            "locking outside fullscreen stays silent"
        );

        view.shutdown();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn workspace_overview_panel_click_dismisses_once_without_activating_beneath() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        view.apply(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(view.mode(), ShellMode::WorkspaceOverview);

        let click = named_click(
            view.panel.widget().upcast_ref(),
            "tupai-panel-overlay-dismiss",
        );
        assert_eq!(
            click.propagation_phase(),
            gtk::PropagationPhase::Capture,
            "the panel handler must run before panel controls activate"
        );

        // First click on bare panel space: dismisses the overview exactly once.
        emit_press(&click, 200.0, 10.0);
        assert_eq!(view.mode(), ShellMode::Normal);
        assert!(!view.side_panel_open());
        click.emit_by_name::<()>("released", &[&1i32, &200.0f64, &10.0f64]);
        assert_eq!(
            view.mode(),
            ShellMode::Normal,
            "release must not replay the dismissal"
        );

        // The next click is no longer consumed by overview routing.
        emit_press(&click, 200.0, 10.0);
        assert_eq!(view.mode(), ShellMode::Normal);
        assert!(!view.quick_open());
        assert!(!view.side_panel_open());

        view.shutdown();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn overview_panel_routing_preserves_drawer_and_fullscreen_peek() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        let click = named_click(
            view.panel.widget().upcast_ref(),
            "tupai-panel-overlay-dismiss",
        );

        // Drawer keeps its existing panel-click behavior.
        view.apply(ShellEvent::Super);
        assert_eq!(view.mode(), ShellMode::Drawer);
        emit_press(&click, 200.0, 10.0);
        assert_eq!(view.mode(), ShellMode::Drawer);

        // FullscreenPeek stays peeked; an open popover is still dismissed.
        view.apply(ShellEvent::Escape);
        view.set_fullscreen(true);
        view.apply(ShellEvent::Super);
        assert_eq!(view.mode(), ShellMode::FullscreenPeek);
        emit_press(&click, 200.0, 10.0);
        assert_eq!(view.mode(), ShellMode::FullscreenPeek);
        view.toggle_clipboard();
        assert!(view.quick_open());
        emit_press(&click, 200.0, 10.0);
        assert!(!view.quick_open());
        assert_eq!(view.mode(), ShellMode::FullscreenPeek);

        view.shutdown();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn overview_preview_root_click_dismisses_outside_cards_only() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        let click = named_click(view.widget().upcast_ref(), "tupai-root-overlay-dismiss");
        view.apply(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(view.mode(), ShellMode::WorkspaceOverview);
        emit_press(&click, 0.0, 0.0);
        assert_eq!(view.mode(), ShellMode::Normal);

        view.shutdown();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn workspace_overview_card_hit_accepts_card_descendants_and_rejects_scrim() {
        let _gtk = crate::gtk_test_lock::lock();
        let window = gtk::Window::new();
        window.set_default_size(240, 160);
        let root = Overlay::new();
        let backdrop = GtkBox::new(Orientation::Vertical, 0);
        backdrop.set_hexpand(true);
        backdrop.set_vexpand(true);
        root.set_child(Some(&backdrop));
        let card = glass_box(Orientation::Horizontal, 0, "tupai-workspace-strip");
        card.set_halign(Align::Center);
        card.set_valign(Align::Center);
        card.set_size_request(120, 60);
        root.add_overlay(&card);
        window.set_child(Some(&root));
        window.present();
        let context = gtk::glib::MainContext::default();
        for _ in 0..8 {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let root_widget: gtk::Widget = root.clone().upcast();
        let card_bounds = card.compute_bounds(&root).expect("card bounds");
        let cx = f64::from(card_bounds.x()) + f64::from(card_bounds.width()) / 2.0;
        let cy = f64::from(card_bounds.y()) + f64::from(card_bounds.height()) / 2.0;
        let cards = vec![card.clone().upcast::<gtk::Widget>()];
        assert!(workspace_overview_card_hit(&root_widget, &cards, cx, cy));
        assert!(!workspace_overview_card_hit(&root_widget, &cards, 0.0, 0.0));
        window.destroy();
    }

    #[gtk::test]
    fn gamepad_prompt_pushes_one_notification_and_mode_pushes_none() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        let before = view.notifications.len();
        view.handle_gamepad_prompt();
        assert_eq!(view.notifications.len(), before + 1);
        let items = view.notifications.snapshot();
        assert_eq!(items[0].title, tupai::i18n::tr("osk.gamepad.prompt.title"));
        assert_eq!(items[0].body, tupai::i18n::tr("osk.gamepad.prompt.body"));

        for mode in [
            crate::ipc::ControlModeWire::Normal,
            crate::ipc::ControlModeWire::Armed,
            crate::ipc::ControlModeWire::Control,
        ] {
            view.handle_gamepad_mode(mode);
            assert_eq!(
                view.notifications.len(),
                before + 1,
                "GamepadMode must not push a notification"
            );
            assert!(
                view.panel
                    .osk_indicator_text()
                    .contains(&crate::osk::gamepad_mode_label(mode))
            );
        }

        // Exiting Control back to Normal notifies the user once.
        view.handle_gamepad_mode(crate::ipc::ControlModeWire::Normal);
        assert_eq!(view.notifications.len(), before + 2);
        let items = view.notifications.snapshot();
        assert_eq!(items[0].title, tupai::i18n::tr("osk.gamepad.exited.title"));
        assert_eq!(items[0].body, tupai::i18n::tr("osk.gamepad.exited.body"));

        view.shutdown();
        let _ = std::fs::remove_file(appearance_path);
    }

    #[gtk::test]
    fn panel_indicator_toggles_the_keyboard_with_all_triggers_disabled() {
        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();
        assert!(!view.quick_state.osk_controller());
        assert!(!view.quick_state.osk_mouse());
        assert!(!view.quick_state.osk_tablet());
        assert!(!view.osk.borrow().is_visible());

        view.panel.activate_osk_indicator_for_test();
        assert!(view.osk.borrow().is_visible());
        assert!(
            view.panel
                .osk_indicator_text()
                .contains(&tupai::i18n::tr("osk.state.on"))
        );
        view.panel.activate_osk_indicator_for_test();
        assert!(!view.osk.borrow().is_visible());
        assert!(
            view.panel
                .osk_indicator_text()
                .contains(&tupai::i18n::tr("osk.state.off"))
        );

        view.shutdown();
        let _ = std::fs::remove_file(appearance_path);
    }

    #[gtk::test]
    fn triggers_toggle_through_the_shell_view() {
        use crate::quick_state::{OskGamepadButton, OskTabletButton};

        let _gtk = crate::gtk_test_lock::lock();
        let (view, appearance_path) = gtk_view();

        // Mouse trigger: disabled by default; enabling the middle button works.
        view.panel
            .pointer_osk_indicator_for_test(gtk::gdk::BUTTON_MIDDLE);
        assert!(!view.osk.borrow().is_visible());
        view.quick_state.set_osk_mouse(true);
        view.panel
            .pointer_osk_indicator_for_test(gtk::gdk::BUTTON_MIDDLE);
        assert!(view.osk.borrow().is_visible());
        // Primary button is owned by the always-available click path.
        let before = view.osk.borrow().is_visible();
        view.panel
            .pointer_osk_indicator_for_test(gtk::gdk::BUTTON_PRIMARY);
        assert_eq!(view.osk.borrow().is_visible(), before);

        // Tablet trigger path.
        view.quick_state.set_osk_tablet(true);
        let was_visible = view.osk.borrow().is_visible();
        view.handle_osk_tablet_button(OskTabletButton::Barrel1, true);
        assert_ne!(view.osk.borrow().is_visible(), was_visible);

        // Controller trigger: Select held for one second.
        view.quick_state.set_osk_controller(true);
        let was_visible = view.osk.borrow().is_visible();
        view.handle_gamepad_button_at(OskGamepadButton::Select, true, std::time::Duration::ZERO);
        view.tick_osk_triggers_at(std::time::Duration::from_millis(999));
        assert_eq!(view.osk.borrow().is_visible(), was_visible);
        view.tick_osk_triggers_at(std::time::Duration::from_secs(1));
        assert_ne!(view.osk.borrow().is_visible(), was_visible);

        view.shutdown();
        let _ = std::fs::remove_file(appearance_path);
    }
}
