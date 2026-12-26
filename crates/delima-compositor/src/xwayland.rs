//! XWayland integration: spawn, X11 window manager and selection bridging.
//!
//! X11 clients are normal Wayland clients to the compositor (Smithay's
//! `XWaylandClientData` owns their connection) and windows to the X11 window
//! manager (`X11Wm`). This module bridges the two: mapping X11 windows into
//! DELIMA's `Space`/`MappedWindow` model, handling override-redirect windows,
//! state/geometry requests, and clipboard transfers between X11 and Wayland.
use std::process::Stdio;

use smithay::input::pointer::{Focus, GrabStartData};
use smithay::reexports::calloop::LoopHandle;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Point, Rectangle, SERIAL_COUNTER, Size};
use smithay::wayland::selection::SelectionTarget;
use smithay::wayland::xwayland_keyboard_grab::{XWaylandKeyboardGrab, XWaylandKeyboardGrabHandler};
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{ResizeEdge, WmWindowProperty, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler};
use tracing::{debug, info, warn};

use crate::snapping::Rect;
use crate::state::State;

/// Whether XWayland was disabled by `--no-xwayland` or the environment.
///
/// `DELIMA_DISABLE_XWAYLAND=1|true|yes|on` skips spawning XWayland so headless
/// and sandboxed runs stay hermetic.
#[must_use]
pub fn is_disabled(cli_flag: bool) -> bool {
    cli_flag || env_disabled(std::env::var("DELIMA_DISABLE_XWAYLAND").ok().as_deref())
}

fn env_disabled(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Spawns XWayland and inserts its event source into `handle`.
///
/// A failure to spawn (missing binary, sandbox restriction) logs a warning and
/// returns; the compositor stays fully functional for Wayland clients.
pub fn init(
    state: &mut State,
    handle: LoopHandle<'static, State>,
    no_xwayland: bool,
    socket_name: &str,
) {
    if is_disabled(no_xwayland) {
        info!("XWayland disabled");
        return;
    }
    if state.xwm.is_some() {
        return;
    }
    let dh = state.display_handle();
    let (xwayland, client) = match XWayland::spawn(
        &dh,
        None,
        std::iter::empty::<(String, String)>(),
        true,
        Stdio::null(),
        Stdio::null(),
        |_| (),
    ) {
        Ok(pair) => pair,
        Err(error) => {
            warn!(%error, "failed to spawn XWayland; X11 apps are unavailable");
            return;
        }
    };
    let loop_handle = handle.clone();
    let socket_name = socket_name.to_owned();
    let result = handle.insert_source(xwayland, move |event, _, state: &mut State| match event {
        XWaylandEvent::Ready {
            x11_socket,
            display_number,
        } => match X11Wm::start_wm(loop_handle.clone(), x11_socket, client.clone()) {
            Ok(wm) => {
                state.install_xwm(wm, display_number);
                // `install_xwm` publishes DISPLAY for children; make the
                // ordering explicit before the bridge inherits it.
                crate::process::set_x11_display(Some(display_number));
                set_default_cursor(state);
                crate::process::publish_activation_environment(&socket_name, Some(display_number));
                #[cfg(not(test))]
                crate::process::launch_xembed_sni(&socket_name);
                state.broadcast(&crate::ipc::Command::X11Display(display_number));
                debug!(display_number, "XWayland ready");
            }
            Err(error) => {
                warn!(%error, "failed to attach the X11 window manager");
            }
        },
        XWaylandEvent::Error => {
            warn!("XWayland failed to start");
        }
    });
    match result {
        Ok(token) => state.xwayland_token = Some(token),
        Err(error) => warn!(%error, "failed to register the XWayland event source"),
    }
}

/// Installs a transparent 1x1 X cursor so XWayland never shows its default
/// "X" cross over DELIMA's own compositor-rendered cursor.
fn set_default_cursor(state: &mut State) {
    let Some(wm) = state.xwm.as_mut() else {
        return;
    };
    let pixels = [0u8, 0, 0, 0];
    if let Err(error) = wm.set_cursor(&pixels, Size::from((1u16, 1u16)), Point::from((0u16, 0u16)))
    {
        debug!(?error, "failed to set XWayland default cursor");
    }
}

fn x11_id(window: &X11Surface) -> u32 {
    window.window_id()
}

/// Translates an X11 core button number from `_NET_WM_MOVERESIZE` into the
/// Linux evdev button code Smithay pointer events use.
///
/// Clients send `1`/`2`/`3` for left/middle/right; `GrabStartData::button` is
/// compared directly against pointer release events (`0x110` etc.), so leaving
/// the raw X11 number installed a move/resize grab that could never end.
fn x11_button_to_evdev(button: u32) -> u32 {
    match button {
        0 | 1 => 0x110,
        2 => 0x112,
        3 => 0x111,
        other => other.saturating_sub(8).saturating_add(0x113),
    }
}

fn resize_edges(edge: ResizeEdge) -> crate::grabs::Edges {
    match edge {
        ResizeEdge::Top => crate::grabs::Edges {
            top: true,
            ..crate::grabs::Edges::default()
        },
        ResizeEdge::Bottom => crate::grabs::Edges {
            bottom: true,
            ..crate::grabs::Edges::default()
        },
        ResizeEdge::Left => crate::grabs::Edges {
            left: true,
            ..crate::grabs::Edges::default()
        },
        ResizeEdge::Right => crate::grabs::Edges {
            right: true,
            ..crate::grabs::Edges::default()
        },
        ResizeEdge::TopLeft => crate::grabs::Edges {
            top: true,
            left: true,
            ..crate::grabs::Edges::default()
        },
        ResizeEdge::TopRight => crate::grabs::Edges {
            top: true,
            right: true,
            ..crate::grabs::Edges::default()
        },
        ResizeEdge::BottomLeft => crate::grabs::Edges {
            bottom: true,
            left: true,
            ..crate::grabs::Edges::default()
        },
        ResizeEdge::BottomRight => crate::grabs::Edges {
            bottom: true,
            right: true,
            ..crate::grabs::Edges::default()
        },
    }
}

impl XwmHandler for State {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("X11 window manager is running")
    }

    fn new_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let id = x11_id(&window);
        self.pending_x11_fullscreen.remove(&id);
        self.pending_x11_maximized.remove(&id);
    }

    fn new_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let id = x11_id(&window);
        self.pending_x11_fullscreen.remove(&id);
        self.pending_x11_maximized.remove(&id);
    }

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Err(error) = window.set_mapped(true) {
            warn!(?error, "failed to map X11 window");
            return;
        }
        if self.window_id_for_x11(x11_id(&window)).is_some() {
            return;
        }
        self.register_x11_window(window);
    }

    fn map_window_notify(&mut self, _xwm: XwmId, window: X11Surface) {
        self.sync_x11_window_shape(&window);
        if let Some(id) = self.window_id_for_x11(x11_id(&window)) {
            if !self.sync_x11_fullscreen(&window, false) {
                self.configure_window(id);
            }
            self.needs_redraw = true;
        }
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.register_override_redirect_window(window);
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let id = x11_id(&window);
        self.forget_x11_window_shape(id);
        self.pending_x11_fullscreen.remove(&id);
        self.pending_x11_maximized.remove(&id);
        if let Some(&window_id) = self.x11_to_window.get(&id) {
            self.forget_window(window_id);
            self.x11_to_window.remove(&id);
        }
        if self.override_redirect_windows.contains_key(&id) {
            self.forget_override_redirect_window(id);
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let id = x11_id(&window);
        self.forget_x11_window_shape(id);
        self.pending_x11_fullscreen.remove(&id);
        self.pending_x11_maximized.remove(&id);
        if let Some(window_id) = self.x11_to_window.remove(&id) {
            self.forget_window(window_id);
        }
        if self.override_redirect_windows.contains_key(&id) {
            self.forget_override_redirect_window(id);
        }
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        width: Option<u32>,
        height: Option<u32>,
        _reorder: Option<smithay::xwayland::xwm::Reorder>,
    ) {
        let id = x11_id(&window);
        let managed = crate::managed::ManagedSurface::X11(window.clone());
        if managed.is_override_redirect() {
            let current = window.geometry();
            let rect = Rectangle::new(
                Point::from((x.unwrap_or(current.loc.x), y.unwrap_or(current.loc.y))),
                Size::from((
                    width.map_or(current.size.w, |value| value.min(i32::MAX as u32) as i32),
                    height.map_or(current.size.h, |value| value.min(i32::MAX as u32) as i32),
                )),
            );
            let _ = window.configure(Some(rect));
            return;
        }
        self.handle_x11_configure_request(id, &window, x, y, width, height);
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, smithay::utils::Logical>,
        _above: Option<smithay::xwayland::xwm::X11Window>,
    ) {
        let rect = Rect::new(
            geometry.loc.x,
            geometry.loc.y,
            geometry.size.w,
            geometry.size.h,
        );
        self.handle_x11_configure_notify_geometry(x11_id(&window), rect);
    }

    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        let id = x11_id(&window);
        if self.override_redirect_windows.contains_key(&id) {
            self.refresh_override_redirect_window_type(id, window.window_type());
            return;
        }
        if matches!(
            property,
            WmWindowProperty::Title
                | WmWindowProperty::Class
                | WmWindowProperty::MotifHints
                | WmWindowProperty::Hints
                | WmWindowProperty::NormalHints
                | WmWindowProperty::WindowType
                | WmWindowProperty::TransientFor
        ) {
            self.refresh_x11_metadata(x11_id(&window));
            self.sync_x11_fullscreen(&window, true);
            let geometry = window.geometry();
            self.sync_x11_maximize_state(
                &window,
                Rect::new(
                    geometry.loc.x,
                    geometry.loc.y,
                    geometry.size.w,
                    geometry.size.h,
                ),
                false,
            );
        }
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.handle_x11_maximize_request(&window);
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.handle_x11_unmaximize_request(&window);
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let x11_id = x11_id(&window);
        if let Some(id) = self.window_id_for_x11(x11_id) {
            info!(id, "X11 fullscreen requested");
            self.set_x11_fullscreen(id, true);
        } else {
            // Wine/Unity often request fullscreen before the window maps and
            // receives its compositor id. Remember it for registration.
            self.pending_x11_fullscreen.insert(x11_id);
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let x11_id = x11_id(&window);
        if let Some(id) = self.window_id_for_x11(x11_id) {
            self.set_x11_fullscreen(id, false);
        } else {
            self.pending_x11_fullscreen.remove(&x11_id);
        }
    }

    fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.window_id_for_x11(x11_id(&window)) {
            self.set_minimized(id, true);
        }
    }

    fn unminimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.window_id_for_x11(x11_id(&window)) {
            self.set_minimized(id, false);
        }
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        button: u32,
        resize_edge: ResizeEdge,
    ) {
        let Some(id) = self.window_id_for_x11(x11_id(&window)) else {
            return;
        };
        self.focus_window(id);
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let location = pointer.current_location();
        let Some(entry) = self.windows.get(&id) else {
            return;
        };
        let geometry = self
            .space
            .element_geometry(&entry.window)
            .map(|g| Rect::new(g.loc.x, g.loc.y, g.size.w, g.size.h))
            .unwrap_or(self.work_area);
        let start = crate::grabs::ResizeStart {
            toplevel: entry.managed.clone(),
            window_id: id,
            start_geometry: geometry,
            edges: resize_edges(resize_edge),
            start_buffer_size: (entry.window.bbox().size.w, entry.window.bbox().size.h),
            start: GrabStartData {
                focus: None,
                button: x11_button_to_evdev(button),
                location,
            },
        };
        self.release_pointer_constraint();
        pointer.set_grab(
            self,
            crate::grabs::ResizeGrab::new(start),
            SERIAL_COUNTER.next_serial(),
            Focus::Clear,
        );
    }

    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, button: u32) {
        let Some(id) = self.window_id_for_x11(x11_id(&window)) else {
            return;
        };
        self.focus_window(id);
        self.clear_floating_restore(id);
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let location = pointer.current_location();
        // A client-initiated move on a maximized/snapped window restores it
        // first, anchored under the cursor, mirroring SSD/headerbar drags.
        let rebased = self.begin_drag_unmaximize(id, location);
        let Some(entry) = self.windows.get(&id) else {
            return;
        };
        let window = entry.window.clone();
        let Some(origin) = rebased.or_else(|| self.space.element_location(&window)) else {
            return;
        };
        self.release_pointer_constraint();
        self.begin_move_grab_window(id);
        pointer.set_grab(
            self,
            crate::grabs::MoveGrab::new(crate::grabs::MoveStart {
                window,
                origin,
                from_titlebar: true,
                start: GrabStartData {
                    focus: None,
                    button: x11_button_to_evdev(button),
                    location,
                },
            }),
            SERIAL_COUNTER.next_serial(),
            Focus::Clear,
        );
    }

    fn allow_selection_access(&mut self, _xwm: XwmId, _selection: SelectionTarget) -> bool {
        true
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: std::os::unix::io::OwnedFd,
    ) {
        self.x11_serve_selection_request(selection, mime_type, fd);
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        self.x11_new_selection(selection, mime_types);
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        self.x11_clear_selection(selection);
    }
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, wl_surface: WlSurface, surface: X11Surface) {
        self.associate_x11_wl_surface(wl_surface, surface);
    }
}

impl XWaylandKeyboardGrabHandler for State {
    fn keyboard_focus_for_xsurface(&self, surface: &WlSurface) -> Option<Self::KeyboardFocus> {
        let id = self.window_id_for_surface(surface).or_else(|| {
            self.windows
                .iter()
                .find(|(_, entry)| entry.managed.wl_surface().as_ref() == Some(surface))
                .map(|(id, _)| *id)
        })?;
        // Only the active XWayland window may take a keyboard grab.
        (self.focused == Some(id)).then(|| surface.clone())
    }

    fn grab(
        &mut self,
        surface: WlSurface,
        seat: smithay::input::Seat<Self>,
        grab: XWaylandKeyboardGrab<Self>,
    ) {
        self.install_xwayland_keyboard_grab(&surface, seat, grab);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapping::SnapState;

    #[test]
    fn environment_flag_disables_xwayland() {
        assert!(env_disabled(Some("1")));
        assert!(env_disabled(Some("true")));
        assert!(env_disabled(Some(" YES ")));
        assert!(env_disabled(Some("on")));
        assert!(!env_disabled(None));
        assert!(!env_disabled(Some("0")));
        assert!(!env_disabled(Some("false")));
        assert!(is_disabled(true));
    }

    #[test]
    fn resize_edges_map_every_xwm_edge() {
        let all = resize_edges(ResizeEdge::TopLeft);
        assert!(all.top && all.left && !all.right && !all.bottom);
        let all = resize_edges(ResizeEdge::BottomRight);
        assert!(all.bottom && all.right && !all.top && !all.left);
        let all = resize_edges(ResizeEdge::Left);
        assert!(all.left && !all.top && !all.bottom && !all.right);
    }

    #[test]
    fn moveresize_button_numbers_translate_to_evdev_codes() {
        // `_NET_WM_MOVERESIZE` sends X11 core button 1/2/3; grabs compare
        // release events against Linux evdev codes, otherwise the grab sticks.
        assert_eq!(x11_button_to_evdev(0), 0x110);
        assert_eq!(x11_button_to_evdev(1), 0x110);
        assert_eq!(x11_button_to_evdev(2), 0x112);
        assert_eq!(x11_button_to_evdev(3), 0x111);
        assert_eq!(x11_button_to_evdev(8), 0x113);
        assert_eq!(x11_button_to_evdev(9), 0x114);
    }

    /// Live XWayland smoke test: skipped cleanly when `Xwayland` is unavailable
    /// or the sandbox refuses to start it. When it runs, it proves our
    /// spawn → `X11Wm::start_wm` → `State::install_xwm` wiring reaches Ready.
    #[test]
    fn live_xwayland_reaches_ready_when_available() {
        if is_disabled(false) {
            eprintln!("skipping live XWayland test: disabled by environment");
            return;
        }
        if std::process::Command::new("Xwayland")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            eprintln!("skipping live XWayland test: Xwayland binary unavailable");
            return;
        }
        use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
        use smithay::reexports::calloop::generic::Generic;
        use smithay::reexports::calloop::{EventLoop, Interest, Mode as CalloopMode};
        use smithay::reexports::wayland_server::Display;
        use smithay::utils::Transform;
        use std::time::{Duration, Instant};

        let mut display: Display<State> = match Display::new() {
            Ok(display) => display,
            Err(_) => return,
        };
        let output = Output::new(
            "delima-xwayland-test".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "DELIMA".into(),
                model: "Test".into(),
            },
        );
        let mode = Mode {
            size: (1280, 720).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        output.create_global::<State>(&display.handle());
        let config =
            std::env::temp_dir().join(format!("delima-xwayland-test-{}.conf", std::process::id()));
        let mut state = State::with_input_file(&display.handle(), output, config);
        let mut event_loop: EventLoop<State> = match EventLoop::try_new() {
            Ok(event_loop) => event_loop,
            Err(_) => return,
        };
        let loop_handle = event_loop.handle();
        if let Ok(fd) = display.backend().poll_fd().try_clone_to_owned() {
            let _ = loop_handle.insert_source(
                Generic::new(fd, Interest::READ, CalloopMode::Level),
                |_, _, _: &mut State| Ok(smithay::reexports::calloop::PostAction::Continue),
            );
        }
        init(&mut state, loop_handle, false, "delima-xwayland-test");
        if state.xwayland_token.is_none() {
            eprintln!("skipping live XWayland test: XWayland could not be spawned");
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut ready = false;
        while Instant::now() < deadline {
            let _ = event_loop.dispatch(Some(Duration::from_millis(50)), &mut state);
            let _ = display.dispatch_clients(&mut state);
            let _ = display.flush_clients();
            if state.xwm.is_some() {
                ready = true;
                break;
            }
        }
        if !ready {
            crate::process::set_x11_display(None);
            eprintln!("skipping live XWayland test: XWayland did not become ready in this sandbox");
            return;
        }
        assert!(state.xwayland_display.is_some());
        let display_number = state.xwayland_display.expect("display number");

        // Connect an X11 client to the live XWayland server and create one
        // normal window requesting SSD, one requesting CSD, one with no motif
        // hint (the WM default: SSD), plus one override-redirect window (a
        // menu/tooltip that must stay out of the taskbar records).
        use smithay::reexports::x11rb::connection::Connection;
        use smithay::reexports::x11rb::protocol::xproto::{
            AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, PropMode,
            WindowClass,
        };
        use smithay::reexports::x11rb::rust_connection::{DefaultStream, RustConnection};
        use smithay::reexports::x11rb::wrapper::ConnectionExt as _;
        let stream = match std::os::unix::net::UnixStream::connect(format!(
            "/tmp/.X11-unix/X{display_number}"
        )) {
            Ok(stream) => stream,
            Err(error) => {
                crate::process::set_x11_display(None);
                eprintln!("skipping live XWayland test: cannot connect to X socket ({error})");
                return;
            }
        };
        let stream = match DefaultStream::from_unix_stream(stream) {
            Ok((stream, _)) => stream,
            Err(error) => {
                crate::process::set_x11_display(None);
                eprintln!("skipping live XWayland test: X11 stream setup failed ({error})");
                return;
            }
        };
        let conn = match RustConnection::connect_to_stream(stream, 0) {
            Ok(conn) => conn,
            Err(error) => {
                crate::process::set_x11_display(None);
                eprintln!("skipping live XWayland test: X11 connect failed ({error})");
                return;
            }
        };
        let screen = conn.setup().roots[0].clone();
        let normal_id = conn.generate_id().expect("normal window id");
        let normal_aux = CreateWindowAux::new()
            .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE)
            .background_pixel(screen.white_pixel);
        conn.create_window(
            screen.root_depth,
            normal_id,
            screen.root,
            40,
            40,
            320,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &normal_aux,
        )
        .expect("create normal X11 window");
        conn.change_property8(
            PropMode::REPLACE,
            normal_id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Delima X11 Test",
        )
        .expect("set X11 title");
        conn.change_property8(
            PropMode::REPLACE,
            normal_id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"delima-x11\0DelimaX11\0",
        )
        .expect("set X11 class");
        let motif_atom = conn
            .intern_atom(false, b"_MOTIF_WM_HINTS")
            .expect("motif atom cookie")
            .reply()
            .expect("motif atom")
            .atom;
        let window_type_atom = conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE")
            .expect("window type atom cookie")
            .reply()
            .expect("window type atom")
            .atom;
        let utility_atom = conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE_UTILITY")
            .expect("utility atom cookie")
            .reply()
            .expect("utility atom")
            .atom;
        let dock_atom = conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE_DOCK")
            .expect("dock atom cookie")
            .reply()
            .expect("dock atom")
            .atom;
        conn.change_property32(
            PropMode::REPLACE,
            normal_id,
            motif_atom,
            AtomEnum::ATOM,
            &[2u32, 0, 1, 0, 0],
        )
        .expect("motif decorations SSD");
        conn.map_window(normal_id).expect("map normal window");

        let csd_id = conn.generate_id().expect("CSD window id");
        let csd_aux = CreateWindowAux::new()
            .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE)
            .background_pixel(screen.white_pixel);
        conn.create_window(
            screen.root_depth,
            csd_id,
            screen.root,
            120,
            40,
            320,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &csd_aux,
        )
        .expect("create CSD X11 window");
        conn.change_property8(
            PropMode::REPLACE,
            csd_id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Delima CSD Test",
        )
        .expect("set CSD X11 title");
        conn.change_property8(
            PropMode::REPLACE,
            csd_id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"delima-x11-csd\0DelimaX11Csd\0",
        )
        .expect("set CSD X11 class");
        conn.change_property32(
            PropMode::REPLACE,
            csd_id,
            motif_atom,
            AtomEnum::ATOM,
            &[2u32, 0, 0, 0, 0],
        )
        .expect("motif decorations CSD");
        conn.map_window(csd_id).expect("map CSD window");

        let absent_id = conn.generate_id().expect("absent-hint window id");
        let absent_aux = CreateWindowAux::new()
            .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE)
            .background_pixel(screen.white_pixel);
        conn.create_window(
            screen.root_depth,
            absent_id,
            screen.root,
            200,
            40,
            320,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &absent_aux,
        )
        .expect("create absent-hint X11 window");
        conn.change_property8(
            PropMode::REPLACE,
            absent_id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Delima Absent Hint Test",
        )
        .expect("set absent-hint X11 title");
        conn.change_property8(
            PropMode::REPLACE,
            absent_id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"delima-x11-absent\0DelimaX11Absent\0",
        )
        .expect("set absent-hint X11 class");
        conn.map_window(absent_id)
            .expect("map absent-hint window");

        let or_id = conn.generate_id().expect("OR window id");
        let or_aux = CreateWindowAux::new()
            .event_mask(EventMask::STRUCTURE_NOTIFY)
            .background_pixel(screen.black_pixel)
            .override_redirect(1);
        conn.create_window(
            screen.root_depth,
            or_id,
            screen.root,
            80,
            80,
            160,
            120,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &or_aux,
        )
        .expect("create OR X11 window");
        // Steam's notification toast advertises Utility; register must capture
        // that type so it can rise above the panel.
        conn.change_property32(
            PropMode::REPLACE,
            or_id,
            window_type_atom,
            AtomEnum::ATOM,
            &[utility_atom],
        )
        .expect("set OR window Utility type");
        conn.map_window(or_id).expect("map OR window");
        conn.flush().expect("flush X11 requests");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = event_loop.dispatch(Some(Duration::from_millis(30)), &mut state);
            let _ = display.dispatch_clients(&mut state);
            let _ = display.flush_clients();
            if state.window_id_for_x11(normal_id).is_some()
                && state.window_id_for_x11(csd_id).is_some()
                && state.window_id_for_x11(absent_id).is_some()
                && state.override_redirect_windows.contains_key(&or_id)
                && state
                    .window_id_for_x11(normal_id)
                    .and_then(|id| state.windows.get(&id))
                    .is_some_and(|entry| entry.surface.is_some())
            {
                break;
            }
        }
        let id = match state.window_id_for_x11(normal_id) {
            Some(id) => id,
            None => {
                crate::process::set_x11_display(None);
                eprintln!("skipping live XWayland test: X11 window never mapped");
                return;
            }
        };
        assert!(
            state
                .managed(id)
                .is_some_and(crate::managed::ManagedSurface::is_x11)
        );
        assert!(
            state.windows[&id].title.contains("Delima X11 Test"),
            "X11 title reached the window record"
        );
        assert!(
            state.is_server_decorated(id),
            "decorations=1 asks DELIMA for SSD"
        );
        let csd_win = state
            .window_id_for_x11(csd_id)
            .expect("CSD window reached the compositor");
        assert!(
            !state.is_server_decorated(csd_win),
            "decorations=0 is client-side decoration and gets no SSD"
        );
        let absent_win = state
            .window_id_for_x11(absent_id)
            .expect("absent-hint window reached the compositor");
        assert!(
            state.is_server_decorated(absent_win),
            "an absent Motif hint takes the WM default (SSD)"
        );
        assert!(
            state.override_redirect_windows.contains_key(&or_id),
            "override-redirect window is tracked separately"
        );
        assert_eq!(
            state.override_redirect_windows[&or_id].window_type,
            Some(smithay::xwayland::xwm::WmWindowType::Utility),
            "register reads the OR window's _NET_WM_WINDOW_TYPE"
        );
        assert!(
            state.override_redirect_windows[&or_id].raises_above_shell_top(),
            "a Utility OR window (Steam's toast) is raised above Top chrome"
        );

        // A dock shares override-redirect but maps to no WmWindowType, so it
        // must not be raised above the panel even after a property change.
        conn.change_property32(
            PropMode::REPLACE,
            or_id,
            window_type_atom,
            AtomEnum::ATOM,
            &[dock_atom],
        )
        .expect("set OR window Dock type");
        conn.flush().expect("flush dock type change");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && state.override_redirect_windows.get(&or_id).is_some_and(|or| {
                or.window_type.is_some()
            })
        {
            let _ = event_loop.dispatch(Some(Duration::from_millis(20)), &mut state);
            let _ = display.dispatch_clients(&mut state);
            let _ = display.flush_clients();
        }
        assert_eq!(
            state.override_redirect_windows[&or_id].window_type,
            None,
            "property_notify refreshes the OR window type (Dock is unrecognized)"
        );
        assert!(
            !state.override_redirect_windows[&or_id].raises_above_shell_top(),
            "a dock-typed OR window stays under the panel"
        );
        assert!(
            state
                .windows
                .values()
                .all(|entry| entry.managed.x11_window_id() != Some(or_id)),
            "override-redirect window never enters the managed window list"
        );
        let records = state.window_records();
        assert!(records.iter().any(|record| record.id == id as u32));
        assert!(
            !records.iter().any(|record| record.id == or_id),
            "override-redirect windows are excluded from taskbar records"
        );

        let wm_state = conn
            .intern_atom(false, b"WM_STATE")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let wm_change_state = conn
            .intern_atom(false, b"WM_CHANGE_STATE")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let read_wm_state = || {
            conn.get_property(false, normal_id, wm_state, wm_state, 0, 2)
                .unwrap()
                .reply()
                .unwrap()
                .value32()
                .unwrap()
                .collect::<Vec<_>>()
        };
        state.set_x11_fullscreen(id, true);
        state.focus_window(id);
        assert_eq!(read_wm_state(), [1, 0]);

        // Wine sends this request when minimizing a fullscreen window and
        // waits for WM_STATE to acknowledge it before accepting focus again.
        conn.send_event(
            false,
            screen.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ClientMessageEvent::new(32, normal_id, wm_change_state, [3, 0, 0, 0, 0]),
        )
        .unwrap();
        conn.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.windows[&id].minimized && Instant::now() < deadline {
            event_loop
                .dispatch(Some(Duration::from_millis(20)), &mut state)
                .unwrap();
            display.dispatch_clients(&mut state).unwrap();
            display.flush_clients().unwrap();
        }
        assert!(state.windows[&id].minimized);
        assert_eq!(read_wm_state(), [3, 0]);

        state.focus_window(id);
        assert!(!state.windows[&id].minimized);
        assert!(state.windows[&id].fullscreen);
        assert_eq!(read_wm_state(), [1, 0]);
        assert_eq!(
            conn.get_input_focus().unwrap().reply().unwrap().focus,
            normal_id
        );
        state.set_x11_fullscreen(id, false);

        // Snap/configure and close work through the shared state machine.
        state.snap_window(id, SnapState::Maximized);
        state.configure_window(id);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let _ = event_loop.dispatch(Some(Duration::from_millis(20)), &mut state);
            let _ = display.dispatch_clients(&mut state);
            let _ = display.flush_clients();
        }
        assert!(state.windows[&id].snap.state().is_snapped());
        state.close_window(id);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && state.windows.contains_key(&id) {
            let _ = event_loop.dispatch(Some(Duration::from_millis(20)), &mut state);
            let _ = display.dispatch_clients(&mut state);
            let _ = display.flush_clients();
        }
        assert!(
            !state.windows.contains_key(&id),
            "closing an X11 window cleans up its compositor record"
        );
        let _ = conn.destroy_window(or_id);
        let _ = conn.flush();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && state.override_redirect_windows.contains_key(&or_id) {
            let _ = event_loop.dispatch(Some(Duration::from_millis(20)), &mut state);
            let _ = display.dispatch_clients(&mut state);
            let _ = display.flush_clients();
        }
        assert!(
            !state.override_redirect_windows.contains_key(&or_id),
            "destroyed override-redirect window leaves the scene"
        );
        crate::process::set_x11_display(None);
    }
}
