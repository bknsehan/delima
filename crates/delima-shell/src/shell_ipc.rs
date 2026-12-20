//! Shared handle to the compositor connection.
//!
//! The connection is created once in `main` and cloned into the view, so a
//! taskbar click can ask the compositor for a focus change while the polling
//! timer in `main` keeps draining the other direction.

use std::cell::RefCell;
use std::rc::Rc;

use delima_ipc::{Command, Connection};

/// Non-blocking bridge to `delima-compositor`.
///
/// Every clone shares one connection. When the compositor is not running the
/// bridge stays disconnected and every send is a no-op, so the shell keeps
/// working standalone (preview mode).
#[derive(Clone, Default)]
pub struct Bridge {
    inner: Rc<RefCell<Option<Connection>>>,
}

impl Bridge {
    /// Connects to the compositor socket, if it is reachable.
    #[must_use]
    pub fn connect() -> Self {
        let connection = Connection::connect(&delima_ipc::default_socket_path()).ok();
        Self {
            inner: Rc::new(RefCell::new(connection)),
        }
    }

    /// True when the compositor is connected.
    #[must_use]
    pub fn connected(&self) -> bool {
        self.inner.borrow().is_some()
    }

    /// Sends one command, ignoring a missing compositor.
    pub fn send(&self, command: Command) {
        if let Ok(mut slot) = self.inner.try_borrow_mut()
            && let Some(connection) = slot.as_mut()
        {
            connection.send(&command);
        }
    }

    /// Duplicates the underlying IPC socket fd when connected for event-driven wakeups.
    #[must_use]
    pub fn try_clone_fd(&self) -> Option<std::os::fd::OwnedFd> {
        self.inner
            .borrow()
            .as_ref()
            .and_then(|conn| conn.try_clone_fd().ok())
    }

    /// Drains the commands the compositor queued for us.
    pub fn poll(&self) -> Vec<Command> {
        match self.inner.try_borrow_mut() {
            Ok(mut slot) => slot.as_mut().map(Connection::poll).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    /// True once the underlying IPC connection has disconnected.
    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.inner
            .borrow()
            .as_ref()
            .is_some_and(Connection::is_disconnected)
    }
}
