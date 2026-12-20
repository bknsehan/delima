//! Raw PAM ABI declarations.
//!
//! This is the only module in the workspace that declares `extern "C"` PAM symbols.
//! `delima-keyring` (vault, crypto, D-Bus, control socket) stays `unsafe`-free; the FFI
//! boundary, the opaque handle and the module-data ownership rules live here.
//!
//! Safety contract for every function below: `pamh` must be the handle PAM passed into the
//! `pam_sm_*` entry point, and all pointers returned by PAM are borrowed until the next
//! PAM call that replaces the item, or until `pam_end`. We never store borrowed pointers
//! past the call that produced them.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

/// Opaque `pam_handle_t`.
#[repr(C)]
pub struct PamHandle {
    _private: [u8; 0],
}

pub const PAM_SUCCESS: c_int = 0;
pub const PAM_SYSTEM_ERR: c_int = 4;
pub const PAM_AUTH_ERR: c_int = 7;
pub const PAM_AUTHTOK_RECOVERY_ERR: c_int = 21;
pub const PAM_AUTHTOK_ERR: c_int = 20;
pub const PAM_IGNORE: c_int = 25;
pub const PAM_SESSION_ERR: c_int = 14;

pub const PAM_USER: c_int = 2;
pub const PAM_AUTHTOK: c_int = 6;
pub const PAM_OLDAUTHTOK: c_int = 7;
pub const PAM_UPDATE_AUTHTOK: c_int = 0x0020;

pub const LOG_DEBUG: c_int = 7;
pub const LOG_ERR: c_int = 3;
pub const LOG_WARNING: c_int = 4;

pub type CleanupFn = unsafe extern "C" fn(*mut PamHandle, *mut c_void, c_int);

unsafe extern "C" {
    pub fn pam_get_item(
        pamh: *const PamHandle,
        item_type: c_int,
        item: *mut *const c_void,
    ) -> c_int;
    pub fn pam_set_data(
        pamh: *mut PamHandle,
        module_data_name: *const c_char,
        data: *mut c_void,
        cleanup: Option<CleanupFn>,
    ) -> c_int;
    pub fn pam_get_data(
        pamh: *const PamHandle,
        module_data_name: *const c_char,
        data: *mut *const c_void,
    ) -> c_int;
    pub fn pam_get_user(
        pamh: *mut PamHandle,
        user: *mut *const c_char,
        prompt: *const c_char,
    ) -> c_int;
    pub fn pam_get_authtok(
        pamh: *mut PamHandle,
        item: c_int,
        authtok: *mut *const c_char,
        prompt: *const c_char,
    ) -> c_int;
    pub fn pam_syslog(pamh: *const PamHandle, priority: c_int, format: *const c_char, ...);
}

/// Borrow a PAM item pointer as a byte slice. PAM stores NUL-terminated strings; the
/// returned slice excludes the NUL.
///
/// # Safety
/// `item` must be a valid, NUL-terminated C string owned by PAM for the duration of the
/// call.
pub unsafe fn item_bytes<'a>(item: *const c_char) -> Option<&'a [u8]> {
    if item.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a valid NUL-terminated string.
    let cstr = unsafe { CStr::from_ptr(item) };
    Some(cstr.to_bytes())
}

/// Read a PAM item that is defined to be a string.
///
/// # Safety
/// `pamh` must be a live PAM handle.
pub unsafe fn get_item_string(pamh: *const PamHandle, item_type: c_int) -> Option<Vec<u8>> {
    let mut item: *const c_void = ptr::null();
    // SAFETY: `pamh` is live and `item` is a valid out-pointer.
    let rc = unsafe { pam_get_item(pamh, item_type, &mut item) };
    if rc != PAM_SUCCESS {
        return None;
    }
    // SAFETY: PAM guarantees a NUL-terminated string for PAM_USER / PAM_AUTHTOK.
    unsafe { item_bytes(item.cast()) }.map(<[u8]>::to_vec)
}

/// Log without ever touching secret material. `message` is a static, secret-free string.
///
/// # Safety
/// `pamh` must be a live PAM handle.
pub unsafe fn log(pamh: *const PamHandle, priority: c_int, message: &CStr) {
    // SAFETY: format is a fixed "%s" with a valid C string argument.
    unsafe {
        pam_syslog(pamh, priority, c"%s".as_ptr(), message.as_ptr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_item_is_none() {
        // SAFETY: a null pointer is explicitly handled before any dereference.
        assert!(unsafe { item_bytes(ptr::null()) }.is_none());
    }
}
