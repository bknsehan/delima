//! Startup bootstrap for native `gtk4-layer-shell` mounting.
//!
//! Ensures `libgtk4-layer-shell.so.0` precedes `libwayland-client` in loader
//! symbol order and pins `GSK_RENDERER=gl` when Vulkan would hide
//! `zwlr_layer_shell_v1`. Uses safe `CommandExt::exec` (zero `unsafe`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

const SHIM_NAME: &str = "libgtk4-layer-shell.so.0";
const PRELOADED_MARKER: &str = "DELIMA_GREETER_LAYER_PRELOADED";
const LIB_DIRS: [&str; 6] = [
    "/usr/lib",
    "/usr/lib64",
    "/usr/local/lib",
    "/lib",
    "/lib64",
    "/opt/lib",
];

fn preload_contains_shim(preload: Option<&std::ffi::OsStr>) -> bool {
    preload.is_some_and(|value| {
        std::env::split_paths(value).any(|entry| {
            entry
                .file_name()
                .is_some_and(|name| name == SHIM_NAME || name == "libgtk4-layer-shell.so")
        })
    })
}

fn find_shim() -> Option<PathBuf> {
    LIB_DIRS
        .iter()
        .map(|dir| Path::new(dir).join(SHIM_NAME))
        .find(|candidate| candidate.is_file())
}

fn needs_renderer_pin(renderer: Option<&std::ffi::OsStr>) -> bool {
    match renderer {
        None => true,
        Some(value) => value.eq_ignore_ascii_case("vulkan"),
    }
}

pub fn ensure_preloaded(layer_shell: bool) {
    use std::os::unix::process::CommandExt;

    if !layer_shell || std::env::var_os(PRELOADED_MARKER).is_some() {
        return;
    }
    let preload = std::env::var_os("LD_PRELOAD");
    let Some(shim) = find_shim() else {
        return;
    };
    let needs_shim = !preload_contains_shim(preload.as_deref());
    let needs_renderer = needs_renderer_pin(std::env::var_os("GSK_RENDERER").as_deref());
    if !needs_shim && !needs_renderer {
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut new_preload = OsString::from(shim.as_os_str());
    if let Some(existing) = preload
        && !existing.is_empty()
    {
        new_preload.push(":");
        new_preload.push(existing);
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut command = std::process::Command::new(exe);
    command
        .args(args)
        .env("LD_PRELOAD", new_preload)
        .env(PRELOADED_MARKER, "1");
    if needs_renderer {
        command.env("GSK_RENDERER", "gl");
    }
    let err = command.exec();
    eprintln!(
        "delima-greeter: could not preload {} ({err}); falling back",
        shim.display()
    );
}
