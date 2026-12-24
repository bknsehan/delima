//! Reads `_NET_WM_STATE_SKIP_TASKBAR` from XWayland windows.
//!
//! Smithay 0.7's XWM has no `_NET_WM_STATE_SKIP_TASKBAR` atom or `X11Surface`
//! accessor, and it does not surface `_NET_WM_STATE` changes through
//! `WmWindowProperty`. A private X11 connection watches the property directly:
//! it is read when a window maps and whenever `_NET_WM_STATE` changes, never
//! per frame.

use std::os::fd::{AsFd, OwnedFd};

use smithay::reexports::x11rb::connection::Connection;
use smithay::reexports::x11rb::protocol::Event;
use smithay::reexports::x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt, EventMask, Window,
};
use smithay::reexports::x11rb::rust_connection::{DefaultStream, RustConnection};
use tracing::debug;

/// Dedicated connection to DELIMA's XWayland server for taskbar state.
pub struct X11TaskbarWatcher {
    conn: RustConnection<DefaultStream>,
    net_wm_state: Atom,
    skip_taskbar: Atom,
}

impl X11TaskbarWatcher {
    /// Connects to XWayland display `:display` and interns the state atoms.
    #[must_use]
    pub fn connect(display_number: u32) -> Option<Self> {
        let stream = match std::os::unix::net::UnixStream::connect(format!(
            "/tmp/.X11-unix/X{display_number}"
        )) {
            Ok(stream) => stream,
            Err(error) => {
                debug!(%error, display = display_number, "skip-taskbar: cannot connect to XWayland");
                return None;
            }
        };
        let stream = match DefaultStream::from_unix_stream(stream) {
            Ok((stream, _)) => stream,
            Err(error) => {
                debug!(%error, display = display_number, "skip-taskbar: X11 stream setup failed");
                return None;
            }
        };
        let conn = match RustConnection::connect_to_stream(stream, 0) {
            Ok(conn) => conn,
            Err(error) => {
                debug!(%error, display = display_number, "skip-taskbar: X11 connection failed");
                return None;
            }
        };
        let net_wm_state = intern_atom(&conn, b"_NET_WM_STATE")?;
        let skip_taskbar = intern_atom(&conn, b"_NET_WM_STATE_SKIP_TASKBAR")?;
        Some(Self {
            conn,
            net_wm_state,
            skip_taskbar,
        })
    }

    /// Duplicated event fd for the calloop readiness source.
    #[must_use]
    pub fn event_fd(&self) -> Option<OwnedFd> {
        self.conn.stream().as_fd().try_clone_to_owned().ok()
    }

    /// Selects `PropertyChangeMask` on a mapped window so state changes wake
    /// the compositor without polling.
    pub fn watch(&self, window: Window) {
        let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        if let Err(error) = self.conn.change_window_attributes(window, &aux) {
            debug!(%error, window, "skip-taskbar: cannot watch X11 window");
            return;
        }
        if let Err(error) = self.conn.flush() {
            debug!(%error, "skip-taskbar: flush failed");
        }
    }

    /// Reads `_NET_WM_STATE` and reports whether it contains SKIP_TASKBAR.
    #[must_use]
    pub fn skip_taskbar(&self, window: Window) -> bool {
        let reply =
            match self
                .conn
                .get_property(false, window, self.net_wm_state, AtomEnum::ATOM, 0, 1024)
            {
                Ok(cookie) => match cookie.reply() {
                    Ok(reply) => reply,
                    Err(error) => {
                        debug!(%error, window, "skip-taskbar: cannot read _NET_WM_STATE");
                        return false;
                    }
                },
                Err(error) => {
                    debug!(%error, window, "skip-taskbar: cannot request _NET_WM_STATE");
                    return false;
                }
            };
        reply
            .value32()
            .is_some_and(|mut atoms| atoms.any(|atom| atom == self.skip_taskbar))
    }

    /// Drains queued X11 events and returns changed `(window, skip_taskbar)`
    /// pairs. Never blocks.
    #[must_use]
    pub fn drain_changes(&self) -> Vec<(Window, bool)> {
        let mut changes = Vec::new();
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(Event::PropertyNotify(event))) => {
                    if event.atom == self.net_wm_state {
                        changes.push((event.window, self.skip_taskbar(event.window)));
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                    debug!(%error, "skip-taskbar: X11 event poll failed");
                    break;
                }
            }
        }
        changes
    }
}

fn intern_atom(conn: &RustConnection<DefaultStream>, name: &[u8]) -> Option<Atom> {
    match conn.intern_atom(false, name) {
        Ok(cookie) => match cookie.reply() {
            Ok(reply) => Some(reply.atom),
            Err(error) => {
                debug!(%error, "skip-taskbar: atom reply failed");
                None
            }
        },
        Err(error) => {
            debug!(%error, "skip-taskbar: atom request failed");
            None
        }
    }
}
