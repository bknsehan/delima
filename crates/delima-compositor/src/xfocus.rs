//! X11 input focus ownership for XWayland windows.
//!
//! Under Wine/Proton (and CEF launchers like Rockstar Games Sign In), an X11
//! client receives keys only while it holds the X11 input focus or receives
//! `WM_TAKE_FOCUS` when `WM_HINTS.input == false`.
//!
//! DELIMA focuses X11 windows through their `wl_surface`, so Smithay's
//! `X11Surface::enter`/`leave` — the only place it calls `XSetInputFocus` —
//! never runs. This module owns that missing half: one extra X11 connection,
//! beside Smithay's, that mirrors DELIMA's keyboard focus into XWayland.

use std::collections::HashMap;
use std::io::IoSlice;
use std::os::fd::AsFd;
use std::os::unix::io::OwnedFd;

use smithay::reexports::x11rb::{
    self,
    connection::{Connection, RequestConnection},
    protocol::{
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
            EventMask, InputFocus, PropMode, Window,
        },
    },
    errors::ParseError,
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
    x11_utils::TryParse,
};
use tracing::{debug, warn};

const FOCUS_OUT_EVENT: u8 = 10;
const PROPERTY_NOTIFY_EVENT: u8 = 28;
const SHAPE_COMBINE_REQUEST: u8 = 3;
const SHAPE_MASK_REQUEST: u8 = 2;
const SHAPE_QUERY_EXTENTS_REQUEST: u8 = 5;
const SHAPE_SELECT_INPUT_REQUEST: u8 = 6;
const SHAPE_GET_RECTANGLES_REQUEST: u8 = 8;
const SHAPE_OP_SET: u8 = 0;
const SHAPE_KIND_BOUNDING: u8 = 0;

struct ShapeFirstRectReply {
    first_x: Option<i16>,
    first_y: Option<i16>,
}

impl TryParse for ShapeFirstRectReply {
    fn try_parse(initial_value: &[u8]) -> Result<(Self, &[u8]), ParseError> {
        let count_bytes = initial_value.get(8..12).ok_or(ParseError::InsufficientData)?;
        let count = u32::from_ne_bytes([count_bytes[0], count_bytes[1], count_bytes[2], count_bytes[3]]);
        let len_bytes = initial_value.get(4..8).ok_or(ParseError::InsufficientData)?;
        let length = u32::from_ne_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]);
        let total = 32usize
            .checked_add((length as usize).checked_mul(4).ok_or(ParseError::InsufficientData)?)
            .ok_or(ParseError::InsufficientData)?;
        let rest = initial_value
            .get(total..)
            .ok_or(ParseError::InsufficientData)?;
        let (first_x, first_y) = if count > 0 && initial_value.len() >= 36 {
            let x = i16::from_ne_bytes([initial_value[32], initial_value[33]]);
            let y = i16::from_ne_bytes([initial_value[34], initial_value[35]]);
            (Some(x), Some(y))
        } else {
            (None, None)
        };
        Ok((Self { first_x, first_y }, rest))
    }
}

struct ShapeExtentsReply {
    bounding_shaped: bool,
}

impl TryParse for ShapeExtentsReply {
    fn try_parse(initial_value: &[u8]) -> Result<(Self, &[u8]), ParseError> {
        let &bounding_shaped = initial_value.get(8).ok_or(ParseError::InsufficientData)?;
        let rest = initial_value
            .get(32..)
            .ok_or(ParseError::InsufficientData)?;
        Ok((
            Self {
                bounding_shaped: bounding_shaped != 0,
            },
            rest,
        ))
    }
}

/// How the window manager should hand keyboard focus to one X11 window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XFocusPolicy {
    /// Install the X input focus on the window (X11's default).
    Passive,
    /// Install the X input focus and send `WM_TAKE_FOCUS` (ICCCM LocallyActive).
    LocallyActive,
    /// The client manages its own focus; only send `WM_TAKE_FOCUS`.
    TakeFocusOnly,
}

impl XFocusPolicy {
    /// Classifies a window from its `WM_HINTS.input` flag.
    #[must_use]
    pub fn from_input_hint(input: Option<bool>) -> Self {
        match input {
            Some(false) => Self::TakeFocusOnly,
            _ => Self::Passive,
        }
    }

    /// Resolves the effective policy once `WM_PROTOCOLS` is known.
    #[must_use]
    pub fn with_take_focus_protocol(self, has_take_focus: bool) -> Self {
        match (self, has_take_focus) {
            (Self::TakeFocusOnly, true) => Self::TakeFocusOnly,
            (Self::TakeFocusOnly, false) => Self::Passive,
            (Self::Passive, true) => Self::LocallyActive,
            (Self::Passive, false) => Self::Passive,
            (Self::LocallyActive, _) => Self::LocallyActive,
        }
    }
}

/// The compositor's own X11 connection, used only to drive input focus and
/// keep `_NET_ACTIVE_WINDOW` accurate.
///
/// Smithay 0.7's XWM writes `n.event` (the root window) to
/// `_NET_ACTIVE_WINDOW` on both `FocusIn` and `FocusOut`, leaving it stuck at
/// the root window id. Proton 10 / Wine interprets that mismatch on fullscreen
/// launch as "not foreground" and immediately minimizes the game to `160x24`
/// (`WM_STATE = IconicState`).
pub struct XFocus {
    conn: RustConnection,
    root: Window,
    current: Option<Window>,
    protocols: u32,
    take_focus: u32,
    net_active_window: u32,
    wm_state: u32,
    net_wm_pid: Option<u32>,
    last_active_written: Option<Window>,
    focus_dirty: bool,
    shape_opcode: Option<u8>,
    shape_event_base: Option<u8>,
    shaped_frames: HashMap<Window, Window>,
    shape_corner_radii: HashMap<Window, f32>,
}

impl XFocus {
    /// Connects to the XWayland display `display`, or `None` when unreachable.
    #[must_use]
    pub fn connect(display_num: u32) -> Option<Self> {
        let name = format!(":{display_num}");
        let (conn, screen_num) = match RustConnection::connect(Some(&name)) {
            Ok(connected) => connected,
            Err(error) => {
                warn!(%error, display_num, "failed to connect xfocus to XWayland");
                return None;
            }
        };
        let root = conn.setup().roots.get(screen_num)?.root;
        let protocols = intern(&conn, b"WM_PROTOCOLS")?;
        let take_focus = intern(&conn, b"WM_TAKE_FOCUS")?;
        let net_active_window = intern(&conn, b"_NET_ACTIVE_WINDOW")?;
        let wm_state = intern(&conn, b"WM_STATE")?;
        let net_wm_pid = intern(&conn, b"_NET_WM_PID");
        let (shape_opcode, shape_event_base) = conn
            .query_extension(b"SHAPE")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .filter(|reply| reply.present)
            .map(|reply| (Some(reply.major_opcode), Some(reply.first_event)))
            .unwrap_or((None, None));
        // Per-client mask: does not disturb Smithay XWM's own root mask.
        let root_attrs = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        if let Ok(cookie) = conn.change_window_attributes(root, &root_attrs) {
            cookie.ignore_error();
        }
        let _ = conn.flush();
        debug!(
            display_num,
            root,
            protocols,
            take_focus,
            net_active_window,
            ?shape_opcode,
            ?shape_event_base,
            "xfocus connected to XWayland"
        );
        Some(Self {
            conn,
            root,
            current: None,
            protocols,
            take_focus,
            net_active_window,
            wm_state,
            net_wm_pid,
            last_active_written: None,
            focus_dirty: true,
            shape_opcode,
            shape_event_base,
            shaped_frames: HashMap::new(),
            shape_corner_radii: HashMap::new(),
        })
    }

    /// Duplicated event fd for waking on root `_NET_ACTIVE_WINDOW` and window
    /// `SHAPE` changes.
    #[must_use]
    pub fn event_fd(&self) -> Option<OwnedFd> {
        self.conn.stream().as_fd().try_clone_to_owned().ok()
    }

    /// Drains queued X11 events, restoring `_NET_ACTIVE_WINDOW` when Smithay
    /// overwrites it back to root and forwarding `SHAPE` updates from client
    /// windows onto Smithay's opaque 24-bit reparent frame windows.
    pub fn service_events(&mut self) {
        let mut saw_active_change = false;
        let mut shape_updates: Vec<(Window, bool)> = Vec::new();
        while let Ok(Some(buf)) = self.conn.poll_for_raw_event() {
            let Some(&raw_code) = buf.first() else {
                continue;
            };
            let code = raw_code & 0x7f;
            if code == FOCUS_OUT_EVENT && buf.len() >= 8 {
                let win = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
                if self.current == Some(win) {
                    self.focus_dirty = true;
                }
            } else if code == PROPERTY_NOTIFY_EVENT && buf.len() >= 12 {
                let win = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let atom = u32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]);
                if win == self.root && atom == self.net_active_window {
                    saw_active_change = true;
                    self.focus_dirty = true;
                }
            } else if self.shape_event_base == Some(code) && buf.len() >= 21 {
                let shape_kind = buf[1];
                let affected = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let shaped = buf[20] != 0;
                if shape_kind == SHAPE_KIND_BOUNDING {
                    shape_updates.push((affected, shaped));
                }
            }
        }
        if saw_active_change {
            let desired = self.current.unwrap_or(0);
            if self.read_net_active_window() != Some(desired) {
                self.write_net_active_window(desired);
            }
        }
        for (child, shaped) in shape_updates {
            if let Some(&frame) = self.shaped_frames.get(&child) {
                self.apply_frame_shape(child, frame, shaped);
                self.update_shape_corner_radius(child, shaped);
            }
        }
        let _ = self.conn.flush();
    }

    /// Propagates `child`'s X11 `SHAPE` bounding region onto Smithay's
    /// reparent `frame` window and subscribes to future shape updates.
    ///
    /// Smithay 0.7 creates `frame` with `COPY_DEPTH_FROM_PARENT` (24-bit opaque
    /// white), so transparent rounded corners of 32-bit shaped windows (e.g.
    /// Wine/Qt launchers) show white corner triangles unless `frame` inherits
    /// the client's bounding shape.
    pub fn sync_window_shape(&mut self, child: Window, frame: Window) {
        let Some(opcode) = self.shape_opcode else {
            return;
        };
        if child == frame {
            return;
        }
        self.shaped_frames.insert(child, frame);
        let mut select_req = [0u8; 12];
        select_req[0] = opcode;
        select_req[1] = SHAPE_SELECT_INPUT_REQUEST;
        select_req[2..4].copy_from_slice(&3u16.to_ne_bytes());
        select_req[4..8].copy_from_slice(&child.to_ne_bytes());
        select_req[8] = 1;
        if let Ok(cookie) = self
            .conn
            .send_request_without_reply(&[IoSlice::new(&select_req)], Vec::new())
        {
            cookie.ignore_error();
        }
        if let Some(shaped) = self.query_bounding_shaped(opcode, child)
            && shaped
        {
            self.apply_frame_shape(child, frame, true);
            self.update_shape_corner_radius(child, true);
        }
        let _ = self.conn.flush();
    }

    /// Stops tracking `SHAPE` updates for an unmapped or destroyed window.
    pub fn forget_window_shape(&mut self, child: Window) {
        self.shaped_frames.remove(&child);
        self.shape_corner_radii.remove(&child);
    }

    /// Inferred rounded corner radius in logical pixels for a shaped X11 window.
    ///
    /// XWayland fills masked-out corners of Smithay's opaque 24-bit reparent
    /// frame with solid black; exposing this radius lets the compositor clip
    /// them smoothly to true transparency in the scene shader.
    #[must_use]
    pub fn shape_corner_radius(&self, child: Window) -> Option<f32> {
        self.shape_corner_radii.get(&child).copied()
    }

    fn update_shape_corner_radius(&mut self, child: Window, shaped: bool) {
        if !shaped {
            self.shape_corner_radii.remove(&child);
            return;
        }
        let Some(opcode) = self.shape_opcode else {
            return;
        };
        let mut req = [0u8; 12];
        req[0] = opcode;
        req[1] = SHAPE_GET_RECTANGLES_REQUEST;
        req[2..4].copy_from_slice(&3u16.to_ne_bytes());
        req[4..8].copy_from_slice(&child.to_ne_bytes());
        req[8] = SHAPE_KIND_BOUNDING;
        let radius = self
            .conn
            .send_request_with_reply::<ShapeFirstRectReply>(&[IoSlice::new(&req)], Vec::new())
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| {
                let (x, y) = (reply.first_x?, reply.first_y?);
                (y == 0 && (4..=32).contains(&x)).then_some(f32::from(x))
            });
        match radius {
            Some(value) => {
                self.shape_corner_radii.insert(child, value);
            }
            None => {
                self.shape_corner_radii.remove(&child);
            }
        }
    }

    fn query_bounding_shaped(&self, opcode: u8, child: Window) -> Option<bool> {
        let mut req = [0u8; 8];
        req[0] = opcode;
        req[1] = SHAPE_QUERY_EXTENTS_REQUEST;
        req[2..4].copy_from_slice(&2u16.to_ne_bytes());
        req[4..8].copy_from_slice(&child.to_ne_bytes());
        let cookie = self
            .conn
            .send_request_with_reply::<ShapeExtentsReply>(&[IoSlice::new(&req)], Vec::new())
            .ok()?;
        let reply = cookie.reply().ok()?;
        Some(reply.bounding_shaped)
    }

    fn apply_frame_shape(&self, child: Window, frame: Window, shaped: bool) {
        let Some(opcode) = self.shape_opcode else {
            return;
        };
        let mut req = [0u8; 20];
        req[0] = opcode;
        req[2..4].copy_from_slice(&5u16.to_ne_bytes());
        req[4] = SHAPE_OP_SET;
        req[5] = SHAPE_KIND_BOUNDING;
        req[8..12].copy_from_slice(&frame.to_ne_bytes());
        if shaped {
            req[1] = SHAPE_COMBINE_REQUEST;
            req[6] = SHAPE_KIND_BOUNDING;
            req[16..20].copy_from_slice(&child.to_ne_bytes());
        } else {
            req[1] = SHAPE_MASK_REQUEST;
        }
        if let Ok(cookie) = self
            .conn
            .send_request_without_reply(&[IoSlice::new(&req)], Vec::new())
        {
            cookie.ignore_error();
        }
    }

    fn read_net_active_window(&self) -> Option<Window> {
        self.conn
            .get_property(
                false,
                self.root,
                self.net_active_window,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    fn write_net_active_window(&mut self, active: Window) {
        if let Ok(cookie) = self.conn.change_property(
            PropMode::REPLACE,
            self.root,
            self.net_active_window,
            AtomEnum::WINDOW,
            32,
            1,
            &active.to_ne_bytes(),
        ) {
            cookie.ignore_error();
        }
        self.last_active_written = Some(active);
        let _ = self.conn.flush();
    }

    fn ensure_net_active_window(&mut self, active: Window) {
        if self.last_active_written != Some(active) {
            self.write_net_active_window(active);
        }
    }

    /// Acknowledge the ICCCM minimize/restore transition while keeping the
    /// XWayland window mapped for DELIMA's compositor-side visibility policy.
    pub fn set_minimized(&self, window: Window, minimized: bool) {
        let state = if minimized { 3 } else { 1 }; // IconicState or NormalState
        if let Ok(cookie) = self.conn.change_property32(
            PropMode::REPLACE,
            window,
            self.wm_state,
            self.wm_state,
            &[state, x11rb::NONE],
        ) {
            cookie.ignore_error();
        }
        let _ = self.conn.flush();
    }

    fn watch(&mut self, window: Option<Window>) {
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        if self.current == window {
            return;
        }
        for (target, mask) in [
            (self.current, EventMask::NO_EVENT),
            (window, EventMask::FOCUS_CHANGE),
        ] {
            if let Some(id) = target {
                let attrs = ChangeWindowAttributesAux::new().event_mask(mask);
                if let Ok(cookie) = self.conn.change_window_attributes(id, &attrs) {
                    cookie.ignore_error();
                }
            }
        }
        self.current = window;
        self.focus_dirty = true;
        let _ = self.conn.flush();
    }

    /// Points X11 input focus at `window`, or clears it when `None`.
    pub fn apply(
        &mut self,
        window: Option<Window>,
        policy: XFocusPolicy,
        owned_popups: &[Window],
        owned_pids: &[u32],
    ) {
        if self.current == window {
            self.revalidate(window, policy, owned_popups, owned_pids);
            return;
        }
        if let Some(actual) = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.focus)
            && window != Some(actual)
            && self.focus_matches(window, actual, owned_popups, owned_pids)
        {
            self.watch(window);
            self.ensure_net_active_window(window.unwrap_or(0));
            self.focus_dirty = false;
            return;
        }
        let switching_from_other = self.current.is_some() && self.current != window;
        self.watch(window);
        self.commit(window, policy, switching_from_other);
        self.focus_dirty = false;
    }

    /// Re-checks the X server's actual focus and re-applies it if another X11
    /// client stole focus behind the compositor's back.
    pub fn revalidate(
        &mut self,
        window: Option<Window>,
        policy: XFocusPolicy,
        owned_popups: &[Window],
        owned_pids: &[u32],
    ) {
        // Fast path: while the compositor still owns focus on this window and
        // XWayland has sent no FocusOut / _NET_ACTIVE_WINDOW change, skip all
        // synchronous X11 round-trips so game clicks never stall the render loop.
        if !self.focus_dirty && self.current == window {
            self.ensure_net_active_window(window.unwrap_or(0));
            return;
        }
        let actual = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.focus);
        let Some(actual) = actual else {
            let switching_from_other = self.current.is_some() && self.current != window;
            self.watch(window);
            self.commit(window, policy, switching_from_other);
            self.focus_dirty = false;
            return;
        };
        if self.focus_matches(window, actual, owned_popups, owned_pids) {
            self.watch(window);
            self.ensure_net_active_window(window.unwrap_or(0));
            self.focus_dirty = false;
            return;
        }
        let switching_from_other = self.current.is_some() && self.current != window;
        self.watch(window);
        self.commit(window, policy, switching_from_other);
        self.focus_dirty = false;
    }

    fn focus_matches(
        &self,
        window: Option<Window>,
        actual: Window,
        owned_popups: &[Window],
        owned_pids: &[u32],
    ) -> bool {
        match window {
            None => actual == x11rb::NONE || actual == u32::from(InputFocus::POINTER_ROOT),
            Some(window) => {
                actual == window
                    || self.is_descendant(window, actual, owned_popups)
                    || owned_popups.contains(&actual)
                    || self
                        .window_pid(actual)
                        .is_some_and(|pid| owned_pids.contains(&pid))
            }
        }
    }

    fn window_pid(&self, window: Window) -> Option<u32> {
        let atom = self.net_wm_pid?;
        self.conn
            .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    fn is_descendant(&self, ancestor: Window, mut window: Window, owned_popups: &[Window]) -> bool {
        if window == x11rb::NONE || window == u32::from(InputFocus::POINTER_ROOT) {
            return false;
        }
        for _ in 0..8 {
            let Some(reply) = self
                .conn
                .query_tree(window)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
            else {
                return false;
            };
            if reply.parent == ancestor || owned_popups.contains(&reply.parent) {
                return true;
            }
            if reply.parent == reply.root || reply.parent == 0 {
                return false;
            }
            window = reply.parent;
        }
        false
    }

    fn commit(&mut self, window: Option<Window>, policy: XFocusPolicy, switching_from_other: bool) {
        let Some(window) = window else {
            if let Err(error) = self.conn.set_input_focus(
                InputFocus::POINTER_ROOT,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            ) {
                warn!(%error, "failed to clear X11 input focus");
            }
            self.write_net_active_window(0);
            return;
        };
        let effective = policy.with_take_focus_protocol(self.has_take_focus_protocol(window));
        match effective {
            XFocusPolicy::TakeFocusOnly => {
                // Ensure the previous X11 client (e.g. a fullscreen game that
                // hides/grabs the cursor on FocusIn) always receives FocusOut
                // even if the new TakeFocusOnly client (e.g. Steam/CEF) delays
                // or ignores WM_TAKE_FOCUS.
                if switching_from_other
                    && let Err(error) = self.conn.set_input_focus(
                        InputFocus::POINTER_ROOT,
                        x11rb::NONE,
                        x11rb::CURRENT_TIME,
                    )
                {
                    warn!(%error, "failed to clear previous X11 input focus");
                }
                self.offer_focus(window);
            }
            XFocusPolicy::LocallyActive => {
                if let Err(error) =
                    self.conn
                        .set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)
                {
                    warn!(%error, window, "failed to set X11 input focus");
                }
                self.offer_focus(window);
            }
            XFocusPolicy::Passive => {
                if let Err(error) =
                    self.conn
                        .set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)
                {
                    warn!(%error, window, "failed to set X11 input focus");
                }
            }
        }
        self.write_net_active_window(window);
    }

    fn has_take_focus_protocol(&self, window: Window) -> bool {
        let Some(reply) = self
            .conn
            .get_property(false, window, self.protocols, AtomEnum::ATOM, 0, 64)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            return false;
        };
        let Some(mut atoms) = reply.value32() else {
            return false;
        };
        atoms.any(|atom| atom == self.take_focus)
    }

    fn offer_focus(&self, window: Window) {
        let event = ClientMessageEvent::new(
            32,
            window,
            self.protocols,
            [self.take_focus, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        if let Err(error) = self
            .conn
            .send_event(false, window, EventMask::NO_EVENT, event)
        {
            debug!(%error, window, "failed to send WM_TAKE_FOCUS");
        }
        let _ = self.conn.flush();
    }
}

fn intern(conn: &RustConnection, name: &[u8]) -> Option<u32> {
    let reply = conn.intern_atom(false, name).ok()?.reply().ok()?;
    Some(reply.atom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_focus_protocol_selects_locally_active_and_globally_active_modes() {
        assert_eq!(
            XFocusPolicy::from_input_hint(Some(false)).with_take_focus_protocol(true),
            XFocusPolicy::TakeFocusOnly
        );
        assert_eq!(
            XFocusPolicy::from_input_hint(Some(false)).with_take_focus_protocol(false),
            XFocusPolicy::Passive
        );
        assert_eq!(
            XFocusPolicy::from_input_hint(Some(true)).with_take_focus_protocol(true),
            XFocusPolicy::LocallyActive
        );
        assert_eq!(
            XFocusPolicy::from_input_hint(None).with_take_focus_protocol(false),
            XFocusPolicy::Passive
        );
    }

    #[test]
    fn missing_input_hint_means_the_wm_focuses_the_window() {
        assert_eq!(XFocusPolicy::from_input_hint(None), XFocusPolicy::Passive);
        assert_eq!(
            XFocusPolicy::from_input_hint(Some(true)),
            XFocusPolicy::Passive
        );
        assert_eq!(
            XFocusPolicy::from_input_hint(Some(false)),
            XFocusPolicy::TakeFocusOnly
        );
    }
}
