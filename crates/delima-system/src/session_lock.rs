//! Session-lock policy shared by the shell and tests.
//!
//! This module is deliberately pure: it decides whether a production locker
//! exists, which logind lock signals may initiate a lock, and whether suspend
//! must wait for a locked transition. It never unlocks anything: an
//! `Unlock` signal or overlay animation is not an authentication result.

use std::ffi::OsStr;
use std::path::Path;

use crate::Command;

/// Name of the external `ext-session-lock-v1` locker executable.
///
/// The compositor owns lock isolation; this binary is the authentication and
/// presentation client. A production locker is not shipped with this
/// foundation, so the Lock action stays unavailable unless such a binary is
/// installed on `PATH`.
pub const LOCKER_BINARY: &str = "delima-lock";

/// Whether `name` resolves to an executable file in one of the `PATH` entries.
#[must_use]
pub fn executable_on_path(name: &str, path: Option<&OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    std::env::split_paths(path).any(|dir| is_executable(&dir.join(name)))
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Whether an external locker is installed on this host.
#[must_use]
pub fn locker_available() -> bool {
    executable_on_path(LOCKER_BINARY, std::env::var_os("PATH").as_deref())
}

/// Whether a locker is available when `path` is searched instead of the
/// process environment. Tests use this to avoid depending on the host `PATH`.
#[must_use]
pub fn locker_available_in(path: Option<&OsStr>) -> bool {
    executable_on_path(LOCKER_BINARY, path)
}

/// Command that starts the production locker, when one is installed.
#[must_use]
pub fn locker_command() -> Option<Command> {
    locker_available().then(|| Command::new(LOCKER_BINARY, Vec::<&str>::new()))
}

/// A session lock/unlock signal received from logind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogindLockSignal {
    /// `org.freedesktop.login1.Session.Lock`: request a lock.
    Lock,
    /// `org.freedesktop.login1.Session.Unlock`: advisory only; never unlocks.
    Unlock,
}

/// What the shell should do with a logind lock signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogindLockAction {
    /// Start a lock through the compositor/locker.
    RequestLock,
    /// Never unlock and never start a competing lock request.
    Ignore,
}

/// Evaluates a logind session lock/unlock signal.
///
/// `Unlock` is intentionally a no-op: only an authorized locker that received
/// its `locked` event may unlock the compositor.
#[must_use]
pub fn evaluate_logind_lock_signal(signal: LogindLockSignal) -> LogindLockAction {
    match signal {
        LogindLockSignal::Lock => LogindLockAction::RequestLock,
        LogindLockSignal::Unlock => LogindLockAction::Ignore,
    }
}

/// What to do when logind reports a suspend/resume transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SuspendDecision {
    /// Resume or other non-sleep transition: do nothing.
    Ignore,
    /// The session is already locked; suspend may proceed.
    AllowSuspend,
    /// Request a lock and wait for its protected frame before suspending.
    LockBeforeSuspend,
    /// No locker is installed, so lock-before-suspend cannot be guaranteed.
    RefuseWithoutLocker,
}

/// Evaluates logind's `PrepareForSleep(going_to_sleep)` signal.
///
/// A real login1 integration must hold a sleep inhibitor or otherwise block
/// suspend until the lock reaches `LockState { locked: true }`; this function
/// only defines that ordering policy.
#[must_use]
pub fn evaluate_prepare_for_sleep(
    going_to_sleep: bool,
    locked: bool,
    locker_available: bool,
) -> SuspendDecision {
    if !going_to_sleep {
        return SuspendDecision::Ignore;
    }
    if locked {
        return SuspendDecision::AllowSuspend;
    }
    if locker_available {
        SuspendDecision::LockBeforeSuspend
    } else {
        SuspendDecision::RefuseWithoutLocker
    }
}

/// Plan for the shell's own Suspend action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SuspendPlan {
    /// Run `systemctl suspend` immediately.
    SuspendNow,
    /// Request a lock first and suspend only after `LockState { locked: true }`.
    LockThenSuspend,
}

/// Chooses whether the shell's Suspend action can lock before suspending.
///
/// Without an installed locker the action keeps its existing behaviour rather
/// than bricking resume behind an unrecoverable fallback.
#[must_use]
pub fn plan_suspend(locked: bool, locker_available: bool) -> SuspendPlan {
    if !locked && locker_available {
        SuspendPlan::LockThenSuspend
    } else {
        SuspendPlan::SuspendNow
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn locker_requires_an_executable_on_path() {
        let dir = std::env::temp_dir().join(format!(
            "delima-system-lock-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = OsString::from(dir.as_os_str());
        assert!(
            !locker_available_in(Some(&path)),
            "an empty directory has no locker"
        );

        let locker = dir.join(LOCKER_BINARY);
        std::fs::write(&locker, b"#!/bin/sh\nexit 0\n").expect("write locker");
        let mut permissions = std::fs::metadata(&locker).expect("metadata").permissions();
        permissions.set_mode(0o644);
        std::fs::set_permissions(&locker, permissions.clone()).expect("chmod");
        assert!(
            !locker_available_in(Some(&path)),
            "a non-executable file is not a locker"
        );

        permissions.set_mode(0o755);
        std::fs::set_permissions(&locker, permissions).expect("chmod +x");
        assert!(locker_available_in(Some(&path)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logind_unlock_signal_never_unlocks() {
        assert_eq!(
            evaluate_logind_lock_signal(LogindLockSignal::Lock),
            LogindLockAction::RequestLock
        );
        assert_eq!(
            evaluate_logind_lock_signal(LogindLockSignal::Unlock),
            LogindLockAction::Ignore
        );
    }

    #[test]
    fn lock_before_suspend_ordering_is_explicit() {
        assert_eq!(
            evaluate_prepare_for_sleep(false, false, true),
            SuspendDecision::Ignore
        );
        assert_eq!(
            evaluate_prepare_for_sleep(true, true, false),
            SuspendDecision::AllowSuspend
        );
        assert_eq!(
            evaluate_prepare_for_sleep(true, false, true),
            SuspendDecision::LockBeforeSuspend
        );
        assert_eq!(
            evaluate_prepare_for_sleep(true, false, false),
            SuspendDecision::RefuseWithoutLocker
        );
        assert_eq!(
            plan_suspend(false, true),
            SuspendPlan::LockThenSuspend
        );
        assert_eq!(plan_suspend(true, true), SuspendPlan::SuspendNow);
        assert_eq!(plan_suspend(false, false), SuspendPlan::SuspendNow);
    }
}
