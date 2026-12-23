//! Shell state machine, independent of GTK.
//!
//! Keeping the transitions pure makes the two-stage `Super` flow and the
//! fullscreen behaviour unit-testable without a display server.

/// What the shell is showing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellMode {
    /// Bottom panel visible, drawer closed, desktop content visible.
    Normal,
    /// Bottom panel pushed up into the compact top time island, drawer open.
    Drawer,
    /// No panel; fullscreen content is alone on screen.
    Fullscreen,
    /// Fullscreen plus the compact bottom island peek (first `Super` press).
    FullscreenPeek,
    /// Fullscreen plus the full drawer (second `Super` press).
    FullscreenDrawer,
    /// Fullscreen Workspace Overview (`[ WS 1 | WS 2 | ... ]`), opened via WS indicator or `Super+Tab`.
    WorkspaceOverview,
}

impl ShellMode {
    /// Whether the Start Sheet / launcher drawer is on screen.
    pub fn drawer_open(self) -> bool {
        matches!(self, Self::Drawer | Self::FullscreenDrawer)
    }

    /// Whether the dedicated Workspace Overview is on screen.
    pub fn workspace_overview_open(self) -> bool {
        matches!(self, Self::WorkspaceOverview)
    }

    /// Whether any keyboard-grabbing overlay sheet (`StartSheet` or `WorkspaceOverview`) is open.
    #[allow(dead_code)]
    pub fn overlay_open(self) -> bool {
        self.drawer_open() || self.workspace_overview_open()
    }

    /// Whether the bottom panel/island is on screen in some form.
    #[allow(dead_code)] // part of the public state API used by backends
    pub fn panel_visible(self) -> bool {
        !matches!(self, Self::Fullscreen | Self::WorkspaceOverview)
    }

    /// Whether the mode belongs to the fullscreen simulator.
    pub fn fullscreen(self) -> bool {
        matches!(
            self,
            Self::Fullscreen | Self::FullscreenPeek | Self::FullscreenDrawer
        )
    }
}

/// Which bottom-panel item owns the reusable tray popover.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayPage {
    /// Clock button -> compact Calendar.
    Calendar,
    /// Wi-Fi indicator -> Wi-Fi networks & toggle.
    Wifi,
    /// Bluetooth indicator -> adapter power and paired devices.
    Bluetooth,
    /// Speaker indicator -> Audio volume, mute, and devices.
    Audio,
    /// Power indicator -> Power mode selector (and battery readout if present).
    Power,
    /// Clipboard History picker (`Super+V` / `Alt+V`).
    ///
    /// Not attached to a panel indicator: it is opened by the shortcut or the
    /// fullscreen island, and reuses the same popover surface so it can never
    /// overlap the island it was opened from.
    Clipboard,
}

/// Transition result. `Changed` lets the UI decide whether to animate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Transition {
    pub from: ShellMode,
    pub to: ShellMode,
    pub tray_from: Option<TrayPage>,
    pub tray_to: Option<TrayPage>,
    pub side_panel_from: bool,
    pub side_panel_to: bool,
}

impl Transition {
    pub fn changed(self) -> bool {
        self.from != self.to
            || self.tray_from != self.tray_to
            || self.side_panel_from != self.side_panel_to
    }
}

/// Events the shell understands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellEvent {
    /// `Super`, `Ctrl+Space`, or the preview trigger.
    Super,
    /// `Esc` or clicking the scrim.
    Escape,
    /// Bottom-panel tray/clock item click: open, switch page, or close.
    ToggleTray(TrayPage),
    /// Dismiss the tray popover (click outside).
    CloseQuick,
    /// Panel or fullscreen-island trigger click: toggle the right-edge Side Panel.
    ToggleSidePanel,
    /// Dismiss the Side Panel (click outside).
    CloseSidePanel,
    /// Preview HUD toggles the fullscreen simulator.
    ToggleFullscreen,
    /// An application went fullscreen (from the compositor).
    EnterFullscreen,
    /// Leave fullscreen (e.g. window unmaximized).
    ExitFullscreen,
    /// Workspace indicator or `Super+Tab` toggles Workspace Overview.
    ToggleWorkspaceOverview,
    /// Close Workspace Overview (returning to fullscreen/desktop).
    CloseWorkspaceOverview,
    /// Compositor cursor hot-edge state in fullscreen mode.
    IslandEdgeHover(bool),
    /// Compositor bottom-edge lock state in fullscreen mode.
    FullscreenEdgeLock(bool),
    /// Compositor-directed dismissal of open overlays / peek (never exits live fullscreen).
    CloseDrawer,
}

/// The shell state machine.
#[derive(Clone, Copy, Debug)]
pub struct ShellState {
    mode: ShellMode,
    in_fullscreen: bool,
    edge_locked: bool,
    active_tray: Option<TrayPage>,
    side_panel_open: bool,
}

impl Default for ShellState {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellState {
    pub fn new() -> Self {
        Self {
            mode: ShellMode::Normal,
            in_fullscreen: false,
            edge_locked: false,
            active_tray: None,
            side_panel_open: false,
        }
    }

    pub fn mode(&self) -> ShellMode {
        self.mode
    }

    /// Whether fullscreen context was active (even while temporarily in `WorkspaceOverview`).
    pub fn in_fullscreen(&self) -> bool {
        self.in_fullscreen
    }

    /// Which tray popover page is currently open, if any.
    pub fn active_tray(&self) -> Option<TrayPage> {
        self.active_tray
    }

    /// Whether the compact tray popover is open.
    pub fn quick_open(&self) -> bool {
        self.active_tray.is_some()
    }

    /// Whether the right-edge Side Panel is open.
    pub fn side_panel_open(&self) -> bool {
        self.side_panel_open
    }

    /// Whether the fullscreen bottom edge is locked (no automatic reveal).
    pub fn edge_locked(&self) -> bool {
        self.edge_locked
    }

    /// Applies an event and returns the transition that happened.
    pub fn handle(&mut self, event: ShellEvent) -> Transition {
        let from = self.mode;
        let tray_from = self.active_tray;
        let side_panel_from = self.side_panel_open;
        let (mode, active_tray, side_panel_open) = self.next(event);
        self.mode = mode;
        self.active_tray = active_tray;
        self.side_panel_open = side_panel_open;
        match event {
            ShellEvent::EnterFullscreen => self.in_fullscreen = true,
            ShellEvent::ExitFullscreen => self.in_fullscreen = false,
            ShellEvent::ToggleFullscreen => self.in_fullscreen = !self.in_fullscreen,
            ShellEvent::FullscreenEdgeLock(locked) => self.edge_locked = locked,
            ShellEvent::Escape
                if from == ShellMode::Fullscreen && tray_from.is_none() && !side_panel_from =>
            {
                self.in_fullscreen = false;
            }
            _ => {}
        }
        Transition {
            from,
            to: self.mode,
            tray_from,
            tray_to: self.active_tray,
            side_panel_from,
            side_panel_to: self.side_panel_open,
        }
    }

    fn next(&self, event: ShellEvent) -> (ShellMode, Option<TrayPage>, bool) {
        use ShellEvent::*;
        use ShellMode::*;

        let base_return = if self.in_fullscreen {
            Fullscreen
        } else {
            Normal
        };

        // Tray popover and Side Panel sit cleanly above desktop/panel and are
        // mutually exclusive; neither opens the full-screen drawer.
        match event {
            ToggleTray(page) => {
                if self.active_tray == Some(page) {
                    return (self.mode, None, false);
                }
                let base_mode = match self.mode {
                    Drawer => Normal,
                    FullscreenDrawer => Fullscreen,
                    WorkspaceOverview => base_return,
                    other => other,
                };
                return (base_mode, Some(page), false);
            }
            ToggleSidePanel => {
                if self.side_panel_open {
                    return (self.mode, None, false);
                }
                let base_mode = match self.mode {
                    Drawer => Normal,
                    FullscreenDrawer => FullscreenPeek,
                    WorkspaceOverview => base_return,
                    other => other,
                };
                return (base_mode, None, true);
            }
            CloseQuick => return (self.mode, None, self.side_panel_open),
            CloseSidePanel => return (self.mode, self.active_tray, false),
            ToggleWorkspaceOverview => {
                return if self.mode == WorkspaceOverview {
                    (base_return, None, false)
                } else {
                    (WorkspaceOverview, None, false)
                };
            }
            CloseWorkspaceOverview => {
                return if self.mode == WorkspaceOverview {
                    (base_return, None, false)
                } else {
                    (self.mode, self.active_tray, self.side_panel_open)
                };
            }
            FullscreenEdgeLock(_) => return (self.mode, self.active_tray, self.side_panel_open),
            IslandEdgeHover(true) => {
                if self.mode == Fullscreen && !self.edge_locked {
                    return (FullscreenPeek, None, false);
                }
                return (self.mode, self.active_tray, self.side_panel_open);
            }
            IslandEdgeHover(false) => {
                if self.mode == FullscreenPeek
                    && self.active_tray.is_none()
                    && !self.side_panel_open
                {
                    return (Fullscreen, None, false);
                }
                return (self.mode, self.active_tray, self.side_panel_open);
            }
            CloseDrawer => {
                let target = match self.mode {
                    Drawer => Normal,
                    FullscreenPeek | FullscreenDrawer => Fullscreen,
                    WorkspaceOverview => base_return,
                    other => other,
                };
                return (target, None, false);
            }
            Escape if self.side_panel_open => return (self.mode, self.active_tray, false),
            Escape if self.active_tray.is_some() => return (self.mode, None, false),
            _ => {}
        }

        let next_mode = match (self.mode, event) {
            // --- desktop -------------------------------------------------
            (Normal, Super) => Drawer,
            (Drawer, Super | Escape) => Normal,
            (Drawer, ToggleFullscreen) => FullscreenDrawer,
            (Normal, ToggleFullscreen) => Fullscreen,

            // --- fullscreen simulator ------------------------------------
            (Fullscreen, Super) => FullscreenPeek,
            (Fullscreen, ToggleFullscreen | Escape) => Normal,
            // First-stage island is showing; a second press morphs it upward
            // and opens the drawer.
            (FullscreenPeek, Super) => FullscreenDrawer,
            // Pressing again while peeked closes the island again.
            (FullscreenPeek, Escape) => Fullscreen,
            (FullscreenPeek, ToggleFullscreen) => Normal,
            (FullscreenDrawer, Super | Escape) => Fullscreen,
            // In fullscreen, leaving the simulator returns to the desktop with
            // the drawer still available.
            (FullscreenDrawer, ToggleFullscreen) => Normal,

            // --- dedicated Workspace Overview ----------------------------
            (WorkspaceOverview, Super) => {
                if self.in_fullscreen {
                    FullscreenDrawer
                } else {
                    Drawer
                }
            }
            (WorkspaceOverview, Escape) => base_return,
            (WorkspaceOverview, ToggleFullscreen) => {
                if self.in_fullscreen {
                    Normal
                } else {
                    Fullscreen
                }
            }

            // Fullscreen is reported by the compositor, not toggled: a
            // fullscreen app lands in the bare fullscreen mode from any
            // starting mode, and unfullscreen returns to the desktop.
            (_, EnterFullscreen) => Fullscreen,
            (_, ExitFullscreen) => Normal,

            // --- no-ops --------------------------------------------------
            (mode, _) => mode,
        };
        // Opening the full drawer or toggling fullscreen closes transient panels.
        (next_mode, None, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(events: &[ShellEvent]) -> ShellMode {
        let mut state = ShellState::new();
        for event in events {
            state.handle(*event);
        }
        state.mode()
    }

    #[test]
    fn starts_in_normal_mode() {
        assert_eq!(ShellState::new().mode(), ShellMode::Normal);
    }

    #[test]
    fn super_toggles_desktop_drawer() {
        assert_eq!(run(&[ShellEvent::Super]), ShellMode::Drawer);
        assert_eq!(
            run(&[ShellEvent::Super, ShellEvent::Super]),
            ShellMode::Normal
        );
        assert_eq!(
            run(&[ShellEvent::Super, ShellEvent::Escape]),
            ShellMode::Normal
        );
    }

    #[test]
    fn fullscreen_has_two_stage_super() {
        let mut state = ShellState::new();
        state.handle(ShellEvent::ToggleFullscreen);
        assert_eq!(state.mode(), ShellMode::Fullscreen);

        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);

        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenDrawer);

        // Next press returns to plain fullscreen, not the desktop.
        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
    }

    #[test]
    fn escape_unwinds_one_level_at_a_time() {
        let mut state = ShellState::new();
        state.handle(ShellEvent::ToggleFullscreen);
        state.handle(ShellEvent::Super);
        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenDrawer);

        state.handle(ShellEvent::Escape);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        state.handle(ShellEvent::Super);
        state.handle(ShellEvent::Escape);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        state.handle(ShellEvent::Escape);
        assert_eq!(state.mode(), ShellMode::Normal);
    }

    #[test]
    fn reported_fullscreen_enters_and_leaves_cleanly() {
        // A fullscreen app arrives from any mode; unfullscreen returns to the
        // desktop, never leaving the shell half-open.
        for start in [ShellEvent::Super, ShellEvent::Escape, ShellEvent::Super] {
            let mut state = ShellState::new();
            state.handle(start);
            state.handle(ShellEvent::EnterFullscreen);
            assert_eq!(state.mode(), ShellMode::Fullscreen, "after {start:?}");
            state.handle(ShellEvent::ExitFullscreen);
            assert_eq!(state.mode(), ShellMode::Normal);
        }

        // From the peeked island, unfullscreen still lands on the desktop.
        let mut state = ShellState::new();
        state.handle(ShellEvent::EnterFullscreen);
        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
        state.handle(ShellEvent::ExitFullscreen);
        assert_eq!(state.mode(), ShellMode::Normal);
    }

    #[test]
    fn leaving_fullscreen_returns_to_desktop() {
        let mut state = ShellState::new();
        state.handle(ShellEvent::ToggleFullscreen);
        state.handle(ShellEvent::Super);
        state.handle(ShellEvent::ToggleFullscreen);
        assert_eq!(state.mode(), ShellMode::Normal);
    }

    #[test]
    fn drawer_and_fullscreen_flags_are_consistent() {
        for (mode, panel, drawer, fullscreen) in [
            (ShellMode::Normal, true, false, false),
            (ShellMode::Drawer, true, true, false),
            (ShellMode::Fullscreen, false, false, true),
            (ShellMode::FullscreenPeek, true, false, true),
            (ShellMode::FullscreenDrawer, true, true, true),
        ] {
            assert_eq!(mode.panel_visible(), panel, "{mode:?} panel");
            assert_eq!(mode.drawer_open(), drawer, "{mode:?} drawer");
            assert_eq!(mode.fullscreen(), fullscreen, "{mode:?} fullscreen");
        }
    }

    #[test]
    fn fullscreen_and_peek_keep_the_overlay_gate_closed() {
        let mut state = ShellState::new();
        state.handle(ShellEvent::EnterFullscreen);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        assert!(!state.mode().overlay_open());

        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
        assert!(!state.mode().overlay_open());

        // Peek -> Workspace Overview opens the overlay, and closing returns to
        // bare Fullscreen with the overlay closed again.
        state.handle(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(state.mode(), ShellMode::WorkspaceOverview);
        assert!(state.mode().overlay_open());
        state.handle(ShellEvent::CloseWorkspaceOverview);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        assert!(!state.mode().overlay_open());

        // Peek -> FullscreenDrawer opens the overlay, CloseDrawer closes it.
        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
        assert!(!state.mode().overlay_open());
        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenDrawer);
        assert!(state.mode().overlay_open());
        state.handle(ShellEvent::CloseDrawer);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        assert!(!state.mode().overlay_open());

        // Desktop Drawer closes back to Normal with no gate left behind.
        state.handle(ShellEvent::ExitFullscreen);
        assert_eq!(state.mode(), ShellMode::Normal);
        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::Drawer);
        assert!(state.mode().overlay_open());
        state.handle(ShellEvent::Escape);
        assert_eq!(state.mode(), ShellMode::Normal);
        assert!(!state.mode().overlay_open());
    }

    #[test]
    fn transitions_report_change() {
        let mut state = ShellState::new();

        // Escape in Normal mode is already settled: a no-op transition.
        let noop = state.handle(ShellEvent::Escape);
        assert_eq!(noop.from, ShellMode::Normal);
        assert_eq!(noop.to, ShellMode::Normal);
        assert!(!noop.changed());

        assert!(state.handle(ShellEvent::Super).changed());
        assert_eq!(state.mode(), ShellMode::Drawer);
    }

    #[test]
    fn quick_popover_toggles_without_opening_drawer() {
        let mut state = ShellState::new();
        assert!(!state.quick_open());
        assert_eq!(state.active_tray(), None);

        assert!(
            state
                .handle(ShellEvent::ToggleTray(TrayPage::Wifi))
                .changed()
        );
        assert!(state.quick_open());
        assert_eq!(state.active_tray(), Some(TrayPage::Wifi));
        assert_eq!(state.mode(), ShellMode::Normal);

        // Clicking a different tray item switches directly without closing.
        let switch = state.handle(ShellEvent::ToggleTray(TrayPage::Audio));
        assert!(switch.changed());
        assert_eq!(switch.tray_from, Some(TrayPage::Wifi));
        assert_eq!(switch.tray_to, Some(TrayPage::Audio));
        assert!(state.quick_open());

        // Escape dismisses only the popover.
        assert!(state.handle(ShellEvent::Escape).changed());
        assert!(!state.quick_open());
        assert_eq!(state.active_tray(), None);
        assert_eq!(state.mode(), ShellMode::Normal);

        // Same item opens and closes.
        state.handle(ShellEvent::ToggleTray(TrayPage::Calendar));
        assert_eq!(state.active_tray(), Some(TrayPage::Calendar));
        state.handle(ShellEvent::ToggleTray(TrayPage::Calendar));
        assert_eq!(state.active_tray(), None);

        // Super while tray popover is open transitions to full Drawer.
        state.handle(ShellEvent::ToggleTray(TrayPage::Power));
        assert!(state.quick_open());
        state.handle(ShellEvent::Super);
        assert!(!state.quick_open());
        assert_eq!(state.active_tray(), None);
        assert_eq!(state.mode(), ShellMode::Drawer);
    }

    #[test]
    fn bluetooth_tray_page_switches_and_toggles_like_other_right_tray_pages() {
        let mut state = ShellState::new();

        assert!(
            state
                .handle(ShellEvent::ToggleTray(TrayPage::Bluetooth))
                .changed()
        );
        assert_eq!(state.active_tray(), Some(TrayPage::Bluetooth));
        assert_eq!(state.mode(), ShellMode::Normal);

        // Switching between Wi-Fi and Bluetooth is a direct page change.
        let switch = state.handle(ShellEvent::ToggleTray(TrayPage::Wifi));
        assert_eq!(switch.tray_from, Some(TrayPage::Bluetooth));
        assert_eq!(switch.tray_to, Some(TrayPage::Wifi));
        state.handle(ShellEvent::ToggleTray(TrayPage::Bluetooth));
        assert_eq!(state.active_tray(), Some(TrayPage::Bluetooth));

        // Same page closes cleanly.
        state.handle(ShellEvent::ToggleTray(TrayPage::Bluetooth));
        assert_eq!(state.active_tray(), None);

        // In fullscreen the Bluetooth page overlays without leaving fullscreen.
        state.handle(ShellEvent::EnterFullscreen);
        state.handle(ShellEvent::ToggleTray(TrayPage::Bluetooth));
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        assert_eq!(state.active_tray(), Some(TrayPage::Bluetooth));
        state.handle(ShellEvent::Escape);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        assert!(!state.quick_open());
    }

    #[test]
    fn clipboard_picker_toggles_in_every_mode() {
        let mut state = ShellState::new();
        // Desktop: opens without touching the drawer.
        assert!(
            state
                .handle(ShellEvent::ToggleTray(TrayPage::Clipboard))
                .changed()
        );
        assert_eq!(state.active_tray(), Some(TrayPage::Clipboard));
        assert_eq!(state.mode(), ShellMode::Normal);
        // The same press closes it.
        state.handle(ShellEvent::ToggleTray(TrayPage::Clipboard));
        assert!(!state.quick_open());

        // Fullscreen: the picker opens over the fullscreen content and the
        // mode stays fullscreen (no drawer, no panel).
        state.handle(ShellEvent::EnterFullscreen);
        state.handle(ShellEvent::ToggleTray(TrayPage::Clipboard));
        assert_eq!(state.active_tray(), Some(TrayPage::Clipboard));
        assert_eq!(state.mode(), ShellMode::Fullscreen);

        // Fullscreen peek: still fullscreen, island untouched.
        state.handle(ShellEvent::Escape);
        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
        state.handle(ShellEvent::ToggleTray(TrayPage::Clipboard));
        assert_eq!(state.active_tray(), Some(TrayPage::Clipboard));
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
        // A second press closes it and leaves the island in place.
        state.handle(ShellEvent::ToggleTray(TrayPage::Clipboard));
        assert!(!state.quick_open());
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);

        // Escape closes the picker without leaving fullscreen.
        state.handle(ShellEvent::ToggleTray(TrayPage::Clipboard));
        state.handle(ShellEvent::Escape);
        assert!(!state.quick_open());
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
    }

    #[test]
    fn side_panel_and_tray_popover_are_mutually_exclusive() {
        let mut state = ShellState::new();
        assert!(!state.side_panel_open());

        // Open tray first, then Side Panel -> closes tray cleanly.
        state.handle(ShellEvent::ToggleTray(TrayPage::Wifi));
        assert!(state.quick_open());
        assert!(state.handle(ShellEvent::ToggleSidePanel).changed());
        assert!(state.side_panel_open());
        assert!(!state.quick_open());

        // Clicking tray icon while Side Panel open -> closes Side Panel, opens tray.
        state.handle(ShellEvent::ToggleTray(TrayPage::Calendar));
        assert!(!state.side_panel_open());
        assert_eq!(state.active_tray(), Some(TrayPage::Calendar));

        // Escape dismisses Side Panel without changing mode.
        state.handle(ShellEvent::ToggleSidePanel);
        assert!(state.side_panel_open());
        state.handle(ShellEvent::Escape);
        assert!(!state.side_panel_open());
        assert_eq!(state.mode(), ShellMode::Normal);

        // FullscreenPeek stays peeked when Side Panel opens so Island stays clickable.
        state.handle(ShellEvent::ToggleFullscreen);
        state.handle(ShellEvent::Super);
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
        state.handle(ShellEvent::ToggleSidePanel);
        assert!(state.side_panel_open());
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);

        // Super closes Side Panel and advances FullscreenPeek -> FullscreenDrawer.
        state.handle(ShellEvent::Super);
        assert!(!state.side_panel_open());
        assert_eq!(state.mode(), ShellMode::FullscreenDrawer);
    }

    #[test]
    fn fullscreen_edge_lock_is_independent_of_shell_mode() {
        let mut state = ShellState::new();
        assert!(!state.edge_locked());
        state.handle(ShellEvent::EnterFullscreen);
        state.handle(ShellEvent::FullscreenEdgeLock(true));
        assert!(state.edge_locked());
        state.handle(ShellEvent::IslandEdgeHover(true));
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        state.handle(ShellEvent::ToggleWorkspaceOverview);
        assert!(state.edge_locked());
        state.handle(ShellEvent::FullscreenEdgeLock(false));
        assert!(!state.edge_locked());
        state.handle(ShellEvent::ExitFullscreen);
        assert_eq!(state.mode(), ShellMode::Normal);
        assert!(!state.edge_locked());
    }

    #[test]
    fn workspace_overview_and_island_edge_hover_work_in_both_contexts() {
        let mut state = ShellState::new();
        // Desktop -> WorkspaceOverview -> closes cleanly to Normal.
        state.handle(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(state.mode(), ShellMode::WorkspaceOverview);
        assert!(state.mode().workspace_overview_open());
        assert!(!state.mode().drawer_open());
        state.handle(ShellEvent::Escape);
        assert_eq!(state.mode(), ShellMode::Normal);

        // Fullscreen -> hot-edge peek -> leave edge auto-hides unless tray/sidepanel open.
        state.handle(ShellEvent::EnterFullscreen);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
        state.handle(ShellEvent::IslandEdgeHover(true));
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
        state.handle(ShellEvent::IslandEdgeHover(false));
        assert_eq!(state.mode(), ShellMode::Fullscreen);

        // Outside click (`CloseDrawer`) dismisses FullscreenPeek without exiting Fullscreen.
        state.handle(ShellEvent::IslandEdgeHover(true));
        assert_eq!(state.mode(), ShellMode::FullscreenPeek);
        state.handle(ShellEvent::CloseDrawer);
        assert_eq!(state.mode(), ShellMode::Fullscreen);

        // Super+Tab from Fullscreen opens WorkspaceOverview and closes back to Fullscreen.
        state.handle(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(state.mode(), ShellMode::WorkspaceOverview);
        assert!(state.in_fullscreen());
        state.handle(ShellEvent::ToggleWorkspaceOverview);
        assert_eq!(state.mode(), ShellMode::Fullscreen);
    }
}
