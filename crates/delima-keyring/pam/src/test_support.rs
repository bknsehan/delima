//! Safe test-only wrappers for the `unsafe` FFI/process plumbing used by the
//! `delima-keyring` integration tests. Compiled only with the `test-support` feature.

#![allow(dead_code)]

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};

use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_NOW};

type PamEntry = unsafe extern "C" fn(*mut c_void, c_int, c_int, *const *const c_char) -> c_int;

/// Loaded PAM shim + `pam_delima_keyring.so` with safe accessors for the sandbox test.
pub struct Harness {
    _shim: Library,
    _module: Library,
    reset: unsafe extern "C" fn(),
    set_user: unsafe extern "C" fn(*const c_char),
    set_authtok: unsafe extern "C" fn(*const c_char),
    set_old_authtok: unsafe extern "C" fn(*const c_char),
    log_count: unsafe extern "C" fn() -> c_int,
    cleanup_count: unsafe extern "C" fn() -> c_int,
    last_log: unsafe extern "C" fn() -> *const c_char,
    authenticate: PamEntry,
    chauthtok: PamEntry,
    open_session: PamEntry,
    close_session: PamEntry,
}

impl Harness {
    pub fn load(shim_path: &Path, module_path: &Path) -> Result<Self, String> {
        if !module_path.exists() {
            return Err(format!(
                "the cdylib must be built first: {}",
                module_path.display()
            ));
        }
        // SAFETY: both libraries remain loaded for the lifetime of `Harness`, and every
        // symbol lookup happens before the `Symbol` borrows end.
        unsafe {
            let shim = Library::open(Some(shim_path), RTLD_NOW | RTLD_GLOBAL)
                .map_err(|error| format!("load the PAM shim: {error}"))?;
            let module = Library::open(Some(module_path), RTLD_NOW)
                .map_err(|error| format!("load libpam_delima_keyring.so: {error}"))?;
            macro_rules! shim_fn {
                ($name:literal) => {
                    *shim
                        .get::<_>(concat!($name, "\0").as_bytes())
                        .map_err(|error| format!("missing shim symbol {}: {error}", $name))?
                };
            }
            macro_rules! module_fn {
                ($name:literal) => {
                    *module
                        .get::<PamEntry>(concat!($name, "\0").as_bytes())
                        .map_err(|error| format!("missing PAM entry point {}: {error}", $name))?
                };
            }
            Ok(Self {
                reset: shim_fn!("delima_harness_reset"),
                set_user: shim_fn!("delima_harness_set_user"),
                set_authtok: shim_fn!("delima_harness_set_authtok"),
                set_old_authtok: shim_fn!("delima_harness_set_old_authtok"),
                log_count: shim_fn!("delima_harness_log_count"),
                cleanup_count: shim_fn!("delima_harness_cleanup_count"),
                last_log: shim_fn!("delima_harness_last_log"),
                authenticate: module_fn!("pam_sm_authenticate"),
                chauthtok: module_fn!("pam_sm_chauthtok"),
                open_session: module_fn!("pam_sm_open_session"),
                close_session: module_fn!("pam_sm_close_session"),
                _shim: shim,
                _module: module,
            })
        }
    }

    pub fn reset(&self) {
        // SAFETY: shim state is owned by the loaded shim library.
        unsafe { (self.reset)() };
    }

    pub fn set_user(&self, user: &str) {
        if let Ok(user) = CString::new(user) {
            // SAFETY: the shim borrows the string only for the duration of the call.
            unsafe { (self.set_user)(user.as_ptr()) };
        }
    }

    pub fn set_authtok(&self, token: Option<&str>) {
        let token = token.and_then(|value| CString::new(value).ok());
        let ptr = token.as_ref().map_or(std::ptr::null(), |value| value.as_ptr());
        // SAFETY: the shim copies the string during the call; `token` stays alive.
        unsafe { (self.set_authtok)(ptr) };
    }

    pub fn set_old_authtok(&self, token: &str) {
        if let Ok(token) = CString::new(token) {
            // SAFETY: the shim copies the string during the call.
            unsafe { (self.set_old_authtok)(token.as_ptr()) };
        }
    }

    pub fn log_count(&self) -> c_int {
        // SAFETY: plain accessor on shim state.
        unsafe { (self.log_count)() }
    }

    pub fn cleanup_count(&self) -> c_int {
        // SAFETY: plain accessor on shim state.
        unsafe { (self.cleanup_count)() }
    }

    pub fn last_log(&self) -> String {
        // SAFETY: the shim returns a valid NUL-terminated static buffer.
        let ptr = unsafe { (self.last_log)() };
        if ptr.is_null() {
            "(none)".to_string()
        } else {
            // SAFETY: non-null, NUL-terminated, owned by the shim.
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    }

    pub fn authenticate(&self, handle: *mut c_void) -> c_int {
        // SAFETY: `handle` is the opaque handle supplied by the harness; the module is
        // called with PAM's exact ABI.
        unsafe { (self.authenticate)(handle, 0, 0, std::ptr::null()) }
    }

    pub fn open_session(&self, handle: *mut c_void) -> c_int {
        // SAFETY: as above.
        unsafe { (self.open_session)(handle, 0, 0, std::ptr::null()) }
    }

    pub fn close_session(&self, handle: *mut c_void) -> c_int {
        // SAFETY: as above.
        unsafe { (self.close_session)(handle, 0, 0, std::ptr::null()) }
    }

    pub fn chauthtok(&self, handle: *mut c_void, flags: c_int) -> c_int {
        // SAFETY: as above.
        unsafe { (self.chauthtok)(handle, flags, 0, std::ptr::null()) }
    }
}

/// Verify that `pam_delima_keyring.so` exports the five PAM entry points.
pub fn verify_pam_exports(library: &Path) -> Result<(), String> {
    if !library.exists() {
        return Err(format!(
            "the PAM cdylib must be built before this test runs: {}",
            library.display()
        ));
    }
    // A PAM module has undefined `pam_*` symbols by design: the PAM stack supplies them.
    // SAFETY: preload libpam globally, exactly as `pam_start` would, then dlopen the module.
    let _pam = unsafe {
        Library::open(
            Some("libpam.so.0"),
            RTLD_NOW | RTLD_GLOBAL,
        )
    }
    .map_err(|error| format!("preload libpam.so.0: {error}"))?;
    // SAFETY: both libraries stay loaded for this function.
    let lib = unsafe {
        Library::open(Some(library), RTLD_NOW)
            .map_err(|error| format!("dlopen libpam_delima_keyring.so: {error}"))?
    };
    for symbol in [
        "pam_sm_authenticate",
        "pam_sm_open_session",
        "pam_sm_close_session",
        "pam_sm_setcred",
        "pam_sm_chauthtok",
    ] {
        let name = format!("{symbol}\0");
        // SAFETY: we only assert the symbol resolves; we never call it with a real handle.
        let resolved = unsafe { lib.get::<*const ()>(name.as_bytes()) };
        resolved.map_err(|error| format!("missing PAM entry point {symbol}: {error}"))?;
    }
    Ok(())
}

/// Spawn `command` with data supplied on inherited numeric file descriptors.
pub fn run_with_fds(
    mut command: Command,
    fd_inputs: &[(i32, Vec<u8>)],
) -> io::Result<Output> {
    let mut read_files = Vec::new();
    let mut write_files = Vec::new();
    let mut raw_targets = Vec::new();
    let mut raw_to_close = Vec::new();
    for (target, data) in fd_inputs {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a valid two-element array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe` returned two owned descriptors.
        let read_file = unsafe { File::from_raw_fd(fds[0]) };
        // SAFETY: as above.
        let write_file = unsafe { File::from_raw_fd(fds[1]) };
        raw_targets.push((fds[0], *target));
        raw_to_close.push(fds[0]);
        raw_to_close.push(fds[1]);
        read_files.push(read_file);
        write_files.push((write_file, data.clone()));
    }
    let specs = raw_targets.clone();
    let close_specs = raw_to_close.clone();
    // Duplicate every source above every target first so one source fd can never
    // be clobbered by another source's `dup2` onto its target.
    let safe_base = raw_targets
        .iter()
        .map(|(_, target)| *target)
        .max()
        .map_or(0, |max| max.saturating_add(1));
    let mut temp_fds = vec![-1i32; specs.len()];
    // SAFETY: the closure only calls async-signal-safe libc fd operations and
    // `temp_fds` is preallocated, so it performs no allocation after `fork`.
    unsafe {
        command.pre_exec(move || {
            for (index, (old, _)) in specs.iter().enumerate() {
                let temp = libc::fcntl(*old, libc::F_DUPFD_CLOEXEC, safe_base);
                if temp < 0 {
                    return Err(io::Error::last_os_error());
                }
                temp_fds[index] = temp;
            }
            for fd in &close_specs {
                libc::close(*fd);
            }
            for (index, (_, new)) in specs.iter().enumerate() {
                if libc::dup2(temp_fds[index], *new) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            for fd in &temp_fds {
                libc::close(*fd);
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    drop(read_files);
    for (mut write_file, data) in write_files {
        write_file.write_all(&data)?;
    }
    child.wait_with_output()
}

/// Test-only environment mutation (the sandbox test binary runs a single test).
pub fn set_env_var(key: &str, value: &str) {
    // SAFETY: callers guarantee no other thread is reading the environment.
    unsafe { std::env::set_var(key, value) };
}

/// Test-only environment removal (the sandbox test binary runs a single test).
pub fn remove_env_var(key: &str) {
    // SAFETY: callers guarantee no other thread is reading the environment.
    unsafe { std::env::remove_var(key) };
}
