//! `pam_delima_keyring.so` — PAM session unlock bridge.
//!
//! `pam_sm_authenticate` captures `PAM_AUTHTOK` into module data with a zeroizing cleanup
//! callback. `pam_sm_open_session` resolves the login user, connects to (or spawns) a
//! `delima-keyringd` control socket as that user, and hands the passphrase over the socket
//! — never through `argv`, the environment, or `/proc/*/cmdline`.
//!
//! All `unsafe` code in the workspace lives in this crate; `delima-keyring` itself has
//! `#![forbid(unsafe_code)]`.

#![forbid(unsafe_op_in_unsafe_fn)]

mod ffi;
mod session;
#[cfg(feature = "test-support")]
pub mod test_support;

use std::ffi::c_int;
use std::ffi::c_void;
use std::ptr;

use zeroize::Zeroizing;

use crate::ffi::{
    LOG_ERR, LOG_WARNING, PAM_AUTH_ERR, PAM_AUTHTOK, PAM_AUTHTOK_ERR, PAM_AUTHTOK_RECOVERY_ERR,
    PAM_IGNORE, PAM_OLDAUTHTOK, PAM_SESSION_ERR, PAM_SUCCESS, PAM_SYSTEM_ERR, PAM_UPDATE_AUTHTOK,
    PamHandle, pam_get_authtok, pam_get_data, pam_set_data,
};

/// Name under which the captured passphrase lives in `pam_set_data`.
const MODULE_DATA: &std::ffi::CStr = c"delima_keyring_authtok";

/// Boxed passphrase handed to PAM; the cleanup callback zeroizes and frees it.
struct SecretBuf(Zeroizing<Vec<u8>>);

/// `pam_set_data` cleanup: zeroize the buffer, then free it.
///
/// # Safety
/// `data` must be a pointer produced by `Box::into_raw(Box<SecretBuf>)`, passed exactly
/// once to `pam_set_data`.
unsafe extern "C" fn secret_cleanup(_pamh: *mut PamHandle, data: *mut c_void, _status: c_int) {
    if data.is_null() {
        return;
    }
    // SAFETY: `pam_set_data` owns this allocation until cleanup runs exactly once.
    drop(unsafe { Box::from_raw(data.cast::<SecretBuf>()) });
}

/// Store (or replace) the module's copy of the passphrase.
///
/// # Safety
/// `pamh` must be the live handle of the current PAM transaction.
unsafe fn store_authtok(pamh: *mut PamHandle, passphrase: &[u8]) -> c_int {
    let boxed = Box::new(SecretBuf(Zeroizing::new(passphrase.to_vec())));
    let raw = Box::into_raw(boxed);
    // SAFETY: `raw` is a fresh `Box<SecretBuf>` and the cleanup matches it.
    let rc = unsafe {
        pam_set_data(
            pamh,
            MODULE_DATA.as_ptr(),
            raw.cast::<c_void>(),
            Some(secret_cleanup),
        )
    };
    if rc != PAM_SUCCESS {
        // SAFETY: PAM did not take ownership, so we still own `raw`.
        drop(unsafe { Box::from_raw(raw) });
    }
    rc
}

/// Borrow the stored passphrase for the duration of a callback.
///
/// # Safety
/// `pamh` must be live and the returned slice must not outlive the enclosing call.
unsafe fn load_authtok<'a>(pamh: *const PamHandle) -> Option<&'a [u8]> {
    let mut data: *const c_void = ptr::null();
    // SAFETY: `pamh` is live; `data` is a valid out-pointer.
    let rc = unsafe { pam_get_data(pamh, MODULE_DATA.as_ptr(), &mut data) };
    if rc != PAM_SUCCESS || data.is_null() {
        return None;
    }
    // SAFETY: the pointer is a live `SecretBuf` owned by PAM until `pam_end`.
    let secret = unsafe { &*data.cast::<SecretBuf>() };
    Some(&secret.0)
}

/// Read `PAM_OLDAUTHTOK` (prompting through the conversation when it is not cached).
///
/// # Safety
/// `pamh` must be live.
unsafe fn old_authtok<'a>(pamh: *mut PamHandle) -> Option<&'a [u8]> {
    let mut authtok: *const std::ffi::c_char = ptr::null();
    // SAFETY: `pamh` is live; `authtok` is a valid out-pointer.
    let rc = unsafe { pam_get_authtok(pamh, PAM_OLDAUTHTOK, &mut authtok, ptr::null()) };
    if rc != PAM_SUCCESS {
        return None;
    }
    // SAFETY: PAM returns a NUL-terminated string it owns for the call's duration.
    unsafe { ffi::item_bytes(authtok) }
}

/// Read `PAM_AUTHTOK` without prompting (returns `None` when unset).
///
/// # Safety
/// `pamh` must be live.
unsafe fn current_authtok<'a>(pamh: *mut PamHandle) -> Option<&'a [u8]> {
    let mut authtok: *const std::ffi::c_char = ptr::null();
    // SAFETY: `pamh` is live; `authtok` is a valid out-pointer.
    let rc = unsafe { pam_get_authtok(pamh, PAM_AUTHTOK, &mut authtok, ptr::null()) };
    if rc != PAM_SUCCESS {
        return None;
    }
    // SAFETY: PAM returns a NUL-terminated string it owns for the call's duration.
    unsafe { ffi::item_bytes(authtok) }
}

fn warn(pamh: *mut PamHandle, message: &std::ffi::CStr) {
    // SAFETY: the message is a static C string; `pamh` is live during a module call.
    unsafe { ffi::log(pamh, LOG_WARNING, message) };
}

/// `pam_sm_authenticate`: capture the login passphrase for the session stage.
///
/// This module never verifies a password itself; it returns `PAM_IGNORE` when no token is
/// available so the rest of the stack decides the authentication result.
///
/// # Safety
/// Called by PAM with a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_authenticate(
    pamh: *mut PamHandle,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const std::ffi::c_char,
) -> c_int {
    if pamh.is_null() {
        return PAM_SYSTEM_ERR;
    }
    // SAFETY: `pamh` is non-null and live; this call may prompt through the conversation.
    let authtok = unsafe { current_authtok(pamh) };
    let Some(authtok) = authtok else {
        warn(
            pamh,
            c"delima-keyring: no PAM_AUTHTOK available; session unlock skipped",
        );
        return PAM_IGNORE;
    };
    if authtok.is_empty() {
        warn(
            pamh,
            c"delima-keyring: empty PAM_AUTHTOK; session unlock skipped",
        );
        return PAM_IGNORE;
    }
    // SAFETY: `pamh` is live.
    let rc = unsafe { store_authtok(pamh, authtok) };
    if rc != PAM_SUCCESS {
        // SAFETY: `pamh` is live.
        unsafe {
            ffi::log(
                pamh,
                LOG_ERR,
                c"delima-keyring: cannot store the session secret",
            )
        };
        return rc;
    }
    PAM_SUCCESS
}

/// `pam_sm_open_session`: unlock the user's vault silently.
///
/// # Safety
/// Called by PAM with a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_open_session(
    pamh: *mut PamHandle,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const std::ffi::c_char,
) -> c_int {
    if pamh.is_null() {
        return PAM_SYSTEM_ERR;
    }
    // SAFETY: `pamh` is live for this call.
    let passphrase = unsafe { load_authtok(pamh) }
        .map(<[u8]>::to_vec)
        // SAFETY: `pamh` is live for this call.
        .or_else(|| unsafe { current_authtok(pamh) }.map(<[u8]>::to_vec));
    let passphrase = Zeroizing::new(passphrase.unwrap_or_default());
    if passphrase.is_empty() {
        warn(
            pamh,
            c"delima-keyring: no stored passphrase; vault stays locked",
        );
        return PAM_IGNORE;
    }

    // SAFETY: `pamh` is live for this call.
    let user = match unsafe { ffi::get_item_string(pamh, ffi::PAM_USER) } {
        Some(user) if !user.is_empty() => user,
        _ => {
            // SAFETY: `pamh` is live for this call.
            let mut user_ptr: *const std::ffi::c_char = ptr::null();
            // SAFETY: `pamh` is live; `user_ptr` is a valid out-pointer.
            let rc = unsafe { ffi::pam_get_user(pamh, &mut user_ptr, ptr::null()) };
            if rc != PAM_SUCCESS {
                warn(pamh, c"delima-keyring: cannot resolve PAM_USER");
                return PAM_SESSION_ERR;
            }
            // SAFETY: PAM owns a NUL-terminated user name for this call.
            unsafe { ffi::item_bytes(user_ptr) }
                .map(<[u8]>::to_vec)
                .unwrap_or_default()
        }
    };
    let Ok(user) = String::from_utf8(user) else {
        warn(pamh, c"delima-keyring: PAM_USER is not valid UTF-8");
        return PAM_SESSION_ERR;
    };

    let outcome = session::unlock_for_user(&user, &passphrase);
    match outcome {
        session::SessionOutcome::Unlocked { spawned } => {
            if spawned {
                // SAFETY: `pamh` is live.
                unsafe { ffi::log(pamh, ffi::LOG_DEBUG, c"delima-keyring: started the daemon") };
            }
            PAM_SUCCESS
        }
        session::SessionOutcome::NoUser => {
            warn(
                pamh,
                c"delima-keyring: unknown login user; vault stays locked",
            );
            PAM_IGNORE
        }
        session::SessionOutcome::SocketUnavailable => {
            warn(
                pamh,
                c"delima-keyring: control socket unavailable; vault stays locked",
            );
            PAM_IGNORE
        }
        session::SessionOutcome::Rejected => {
            warn(
                pamh,
                c"delima-keyring: the vault rejected the login passphrase; stays locked",
            );
            PAM_IGNORE
        }
    }
}

/// `pam_sm_close_session`: lock the vault again and forget the passphrase.
///
/// # Safety
/// Called by PAM with a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_close_session(
    pamh: *mut PamHandle,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const std::ffi::c_char,
) -> c_int {
    if pamh.is_null() {
        return PAM_SYSTEM_ERR;
    }
    // SAFETY: `pamh` is live for this call.
    let user = unsafe { ffi::get_item_string(pamh, ffi::PAM_USER) }
        .and_then(|user| String::from_utf8(user).ok());
    if let Some(user) = user {
        if session::lock_for_user(&user).is_err() {
            warn(
                pamh,
                c"delima-keyring: could not reach the control socket to lock the vault",
            );
        }
    }
    // Replacing the module data drops the old buffer through `secret_cleanup`.
    // SAFETY: `pamh` is live.
    unsafe { store_authtok(pamh, b"") };
    PAM_SUCCESS
}

/// `pam_sm_setcred`: nothing to establish or delete for a keyring vault.
///
/// # Safety
/// Called by PAM with a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_setcred(
    _pamh: *mut PamHandle,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const std::ffi::c_char,
) -> c_int {
    PAM_SUCCESS
}

/// `pam_sm_chauthtok`: mirror a password change into the vault.
///
/// Only the update phase acts; the preliminary phase is a no-op so other modules can run
/// their checks first.
///
/// # Safety
/// Called by PAM with a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_chauthtok(
    pamh: *mut PamHandle,
    flags: c_int,
    _argc: c_int,
    _argv: *const *const std::ffi::c_char,
) -> c_int {
    if pamh.is_null() {
        return PAM_SYSTEM_ERR;
    }
    if flags & PAM_UPDATE_AUTHTOK == 0 {
        return PAM_IGNORE;
    }
    // SAFETY: `pamh` is live for this call.
    let user = unsafe { ffi::get_item_string(pamh, ffi::PAM_USER) }
        .and_then(|user| String::from_utf8(user).ok());
    let Some(user) = user else {
        warn(
            pamh,
            c"delima-keyring: cannot resolve PAM_USER for the password change",
        );
        return PAM_IGNORE;
    };
    // SAFETY: `pamh` is live for this call.
    let new = unsafe { current_authtok(pamh) }.map(<[u8]>::to_vec);
    let new = Zeroizing::new(new.unwrap_or_default());
    if new.is_empty() {
        return PAM_IGNORE;
    }
    // `pam_get_authtok` returns the stored token or prompts for it, which is the
    // documented way to obtain PAM_OLDAUTHTOK during a password change.
    // SAFETY: `pamh` is live for this call.
    let old = unsafe { old_authtok(pamh) };
    let old = Zeroizing::new(old.map(<[u8]>::to_vec).unwrap_or_default());
    if old.is_empty() {
        warn(
            pamh,
            c"delima-keyring: PAM_OLDAUTHTOK missing; vault password unchanged",
        );
        return PAM_IGNORE;
    }
    match session::change_password_for_user(&user, &old, &new) {
        Ok(()) => {
            // SAFETY: `pamh` is live.
            unsafe { store_authtok(pamh, &new) };
            PAM_SUCCESS
        }
        Err(_) => {
            // SAFETY: `pamh` is live.
            unsafe {
                ffi::log(
                    pamh,
                    LOG_ERR,
                    c"delima-keyring: vault password change failed",
                )
            };
            PAM_AUTHTOK_ERR
        }
    }
}

/// Kept for the module's own diagnostics and tests.
pub const fn authtok_recovery_error() -> c_int {
    PAM_AUTHTOK_RECOVERY_ERR
}

/// Authentication failure code, re-exported for tests.
pub const fn auth_error() -> c_int {
    PAM_AUTH_ERR
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_match_the_pam_headers() {
        assert_eq!(PAM_SUCCESS, 0);
        assert_eq!(PAM_SYSTEM_ERR, 4);
        assert_eq!(PAM_AUTH_ERR, 7);
        assert_eq!(PAM_IGNORE, 25);
        assert_eq!(PAM_UPDATE_AUTHTOK, 0x20);
        assert_eq!(authtok_recovery_error(), 21);
        assert_eq!(auth_error(), 7);
    }
}
