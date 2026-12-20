//! Per-session single-instance guard.
//!
//! A Unix-domain socket bound in `XDG_RUNTIME_DIR` owns the session for the
//! lifetime of the agent. A second launch sees `AddrInUse`, probes the socket
//! with `connect()`: a successful probe means a live agent owns the session, a
//! failed probe means the previous agent died without unlinking its socket, so
//! the stale socket is removed and the bind retried.

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// Held open for the lifetime of the agent; dropping it removes the socket.
pub struct InstanceLock {
    path: PathBuf,
    _listener: UnixListener,
}

impl InstanceLock {
    /// Acquires the lock for `session_id` in `runtime_dir`.
    ///
    /// Returns `Ok(None)` when another live agent already owns the session.
    pub fn acquire(runtime_dir: &Path, session_id: &str) -> io::Result<Option<Self>> {
        let path = lock_path(runtime_dir, session_id);
        match UnixListener::bind(&path) {
            Ok(listener) => Ok(Some(Self {
                path,
                _listener: listener,
            })),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                if UnixStream::connect(&path).is_ok() {
                    return Ok(None);
                }
                // Stale socket from a previous crash; reclaim it.
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(remove_error) if remove_error.kind() == io::ErrorKind::NotFound => {}
                    Err(remove_error) => return Err(remove_error),
                }
                let listener = UnixListener::bind(&path)?;
                Ok(Some(Self {
                    path,
                    _listener: listener,
                }))
            }
            Err(error) => Err(error),
        }
    }

    /// Path of the lock socket.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_path(runtime_dir: &Path, session_id: &str) -> PathBuf {
    let sanitized: String = session_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let sanitized = if sanitized.is_empty() {
        "default".to_string()
    } else {
        sanitized
    };
    runtime_dir.join(format!("delima-polkit-agent-{sanitized}.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "delima-polkit-lock-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn second_live_agent_is_rejected_until_the_first_drops() {
        let dir = temp_dir("live");
        let first = InstanceLock::acquire(&dir, "c1")
            .expect("acquire")
            .expect("first lock");
        assert!(first.path().exists());
        assert!(
            InstanceLock::acquire(&dir, "c1").expect("probe").is_none(),
            "a live owner must block a second agent"
        );
        // A different session has its own lock.
        let other = InstanceLock::acquire(&dir, "c2")
            .expect("other session")
            .expect("other lock");
        drop(other);
        let path = first.path().to_path_buf();
        drop(first);
        assert!(!path.exists(), "drop unlinks the lock socket");
        let again = InstanceLock::acquire(&dir, "c1")
            .expect("reacquire")
            .expect("lock after drop");
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_socket_is_reclaimed() {
        let dir = temp_dir("stale");
        let path = lock_path(&dir, "c3");
        {
            let _listener = UnixListener::bind(&path).expect("bind stale socket");
        }
        assert!(path.exists(), "dropping a listener leaves the path behind");
        let lock = InstanceLock::acquire(&dir, "c3")
            .expect("reclaim")
            .expect("stale lock reclaimed");
        assert_eq!(lock.path(), path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_ids_are_sanitized() {
        assert_eq!(
            lock_path(Path::new("/run/user/1000"), "c1"),
            PathBuf::from("/run/user/1000/delima-polkit-agent-c1.sock")
        );
        assert_eq!(
            lock_path(Path::new("/run/user/1000"), "../x y"),
            PathBuf::from("/run/user/1000/delima-polkit-agent-.._x_y.sock")
        );
        assert_eq!(
            lock_path(Path::new("/tmp"), ""),
            PathBuf::from("/tmp/delima-polkit-agent-default.sock")
        );
    }
}
