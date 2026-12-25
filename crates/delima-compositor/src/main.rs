//! DELIMA Wayland compositor: a nested Smithay compositor for testing the
//! DELIMA desktop.
//!
//! It hosts real Wayland clients (GTK4 apps such as `tupai-showcase`) in a
//! winit window, with damage-driven rendering, Windows-style snapping, a
//! dynamic workspace set, and Alt-based shortcuts for environments where the
//! host compositor intercepts `Super`.

mod animate;
mod appearance;
mod backend;
mod capture_pipeline;
mod capture_stream;
mod clipboard;
mod fps_overlay;
mod gamepad;
mod gamepad_device;
mod grabs;
mod image_copy_capture;
mod input;
mod input_config;
mod input_probe;
mod keymapper;
mod kms;
mod kms_input;
mod kms_modes;
mod managed;
mod monitors;
mod pointer;
mod process;
mod scene;
mod screencopy;
mod script;
mod session_lock;
mod snapping;
mod ssd;
mod state;
mod tablet;
mod tearing;
mod verify;
mod window_shape;
mod winit;
mod workspaces;
mod x11_taskbar;
mod xfocus;
mod xwayland;

/// The compositor ⇄ shell protocol, shared with `delima-shell`.
pub(crate) use delima_ipc as ipc;

use std::path::PathBuf;

/// Command-line arguments.
struct Args {
    /// Commands to spawn once the socket is ready (repeatable).
    spawn: Vec<String>,
    /// Requested socket name.
    socket: Option<String>,
    /// Scripted interactive test (path of the client to drive).
    self_test: Option<String>,
    /// Phase 3.3 verification: clients to spawn before driving the state.
    verify: Vec<String>,
    /// Write one composited frame to this PPM file, then exit.
    capture: Option<PathBuf>,
    /// Launch the shell alongside the compositor.
    with_shell: bool,
    /// Wallpaper image forwarded to `delima-shell`.
    wallpaper: Option<PathBuf>,
    /// Backend requested on the command line.
    backend: crate::backend::BackendChoice,
    /// Disable XWayland integration (`--no-xwayland`).
    no_xwayland: bool,
    /// Exit the compositor once a `--spawn` client terminates.
    exit_with_spawn: bool,
}

impl Args {
    fn parse() -> Self {
        let mut args = Args {
            spawn: Vec::new(),
            socket: None,
            self_test: None,
            verify: Vec::new(),
            capture: None,
            with_shell: false,
            wallpaper: None,
            backend: crate::backend::BackendChoice::Auto,
            no_xwayland: false,
            exit_with_spawn: false,
        };
        let mut iter = std::env::args().skip(1);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--spawn" => {
                    // Repeatable: each occurrence launches one more client.
                    if let Some(command) = iter.next() {
                        args.spawn.push(command);
                    }
                }
                "--socket" => args.socket = iter.next(),
                "--self-test" => args.self_test = Some(iter.next().unwrap_or_default()),
                "--capture" => args.capture = iter.next().map(PathBuf::from),
                "--verify" => {
                    // Repeatable: every occurrence spawns one more client.
                    if let Some(command) = iter.next() {
                        args.verify.push(command);
                    }
                }
                "--with-shell" => args.with_shell = true,
                "--no-xwayland" => args.no_xwayland = true,
                "--exit-with-spawn" => args.exit_with_spawn = true,
                "--backend" => {
                    let value = iter.next().unwrap_or_default();
                    let Some(choice) = crate::backend::BackendChoice::parse(&value) else {
                        eprintln!(
                            "delima-compositor: unknown backend `{value}` (use auto, winit or drm)"
                        );
                        std::process::exit(2);
                    };
                    match crate::backend::fold_alias(args.backend, choice) {
                        Ok(folded) => args.backend = folded,
                        Err(error) => {
                            eprintln!("delima-compositor: {error}");
                            std::process::exit(2);
                        }
                    }
                }
                "--drm" | "--winit" => {
                    let alias = if arg == "--drm" {
                        crate::backend::BackendChoice::Drm
                    } else {
                        crate::backend::BackendChoice::Winit
                    };
                    match crate::backend::fold_alias(args.backend, alias) {
                        Ok(folded) => args.backend = folded,
                        Err(error) => {
                            eprintln!("delima-compositor: {error}");
                            std::process::exit(2);
                        }
                    }
                }
                "--wallpaper" => {
                    args.wallpaper = iter.next().map(PathBuf::from);
                    args.with_shell = true;
                }
                "-h" | "--help" => {
                    println!(
                        "delima-compositor — DELIMA compositor (nested or bare metal)\n\n\
                         USAGE:\n  delima-compositor [--backend auto|winit|drm] [--spawn <COMMAND>] [--socket <NAME>]\n\n\
                         OPTIONS:\n\
                         \x20 --spawn <COMMAND>  Launch a client (repeatable; each spawns one)\n\
                         \x20 --socket <NAME>    Wayland socket name (default: wayland-N)\n\
                         \x20 --backend <NAME>   Presentation backend: auto, winit or drm\n\
                         \x20 --drm              Shorthand for --backend drm (bare metal TTY)\n\
                         \x20 --winit            Shorthand for --backend winit (nested window)\n\
                         \x20 --with-shell       Launch delima-shell --layer-shell\n\
                         \x20 --no-xwayland      Disable XWayland X11 support\n\
                         \x20 --exit-with-spawn  Exit once a spawned --spawn client exits\n\
                         \x20 --wallpaper <PATH> Wallpaper for delima-shell (implies --with-shell)\n\
                         \x20 --self-test <CMD>  Scripted interactive verification\n\
                         \x20 --verify <CMD>     Phase 3.3 check; repeatable (one client each)\n\
                         \x20 --capture <PATH>   Write one composited frame as a PPM, then exit\n\n\
                         SHORTCUTS:\n\
                         \x20 Super+Left/Right       Snap focused window to the left/right half\n\
                         \x20 Super+Up/Down          Maximize / restore the focused window\n\
                         \x20 Super+1..9       Switch workspace (smooth modular snap)\n\
                         \x20 Super+Shift+1..9 Move the focused window to a workspace\n\
                         \x20 Super/Alt+Scroll     Free-scroll continuously along the workspace strip\n\
                         \x20 Super/Alt+Ctrl+Scroll Snap to the previous/next workspace\n\
                         \x20 Alt+Tab              Cycle focus on this workspace (skips minimized)\n\
                         \x20 Super+Q / Alt+F4       Close the focused window\n\
                         \x20 Super+Return           Spawn a terminal\n\
                         \x20 Alt+Space            Toggle the shell drawer (works nested)\n\
                         \x20 Super+L              Lock through the shell\n\
                         \x20 Super+V          Toggle the clipboard history picker\n\
                         \x20 Super (tap)          Toggle the shell drawer (when the host\n\
                         \x20                      does not intercept it)\n\
                         \x20 Alt+drag             Move (left button) / resize (right button)\n\n\
                         BARE METAL (--backend drm):\n\
                         \x20 Run from a free TTY (Ctrl+Alt+F3), not from a terminal emulator.\n\
                         \x20 Ctrl+Alt+F1..F12    Switch virtual terminal\n\
                         \x20 Ctrl+Alt+Backspace  Not bound: the VT owns it\n\
                         \x20 SIGINT/SIGTERM      Release DRM master and the seat cleanly"
                    );
                    std::process::exit(0);
                }
                other => {
                    eprintln!("delima-compositor: unknown argument `{other}` (try --help)");
                    std::process::exit(2);
                }
            }
        }
        args
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(
                "delima_compositor=info,smithay=warn",
            ))
            .init();
    }

    let args = Args::parse();
    let script = args.self_test.map(|client| script::Script {
        client,
        report: PathBuf::from("/tmp/delima-selftest.txt"),
    });
    // With `--verify`, the capture belongs to the script, so the plain
    // one-shot path is not armed.
    let verify = (!args.verify.is_empty()).then(|| verify::Verify {
        clients: args.verify.clone(),
        report: PathBuf::from("/tmp/delima-verify.txt"),
        capture: args.capture.clone(),
    });
    let capture = if verify.is_some() {
        None
    } else {
        args.capture.clone()
    };
    // The verification drives chrome modes through the appearance file, and
    // its first check needs the glass baseline. Without an explicit file it
    // would inherit whatever the developer's desktop uses (Transparent here,
    // which publishes no glass at all and fails phase 1), so give it a private
    // one. The shell and the spawned clients inherit the variable.
    if verify.is_some() && std::env::var_os("DELIMA_APPEARANCE_FILE").is_none() {
        let path = std::env::temp_dir().join(format!(
            "delima-verify-appearance-{}.conf",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        // SAFETY: single-threaded, before the shell or any client is spawned.
        unsafe {
            std::env::set_var("DELIMA_APPEARANCE_FILE", &path);
        }
    }
    let resolved = backend::Resolved::resolve(
        backend::SelectionInput {
            choice: args.backend,
            verify: verify.is_some(),
            self_test: script.is_some(),
            capture: capture.is_some(),
        },
        &backend::SessionEnv::from_process(),
    );
    tracing::info!(
        backend = resolved.backend.name(),
        reason = resolved.selection.reason(),
        "backend selected"
    );

    match resolved.backend {
        backend::Backend::Winit => winit::run(winit::Config {
            spawn: args.spawn,
            with_shell: args.with_shell,
            wallpaper: args.wallpaper,
            socket: args.socket.map(PathBuf::from),
            script,
            verify,
            capture,
            no_xwayland: args.no_xwayland,
            exit_with_spawn: args.exit_with_spawn,
        }),
        backend::Backend::Drm => {
            // The nested-only drivers (`--verify`, `--self-test`, `--capture`)
            // cannot observe a TTY, so reaching here with one means the user
            // forced `--backend drm` alongside them. That is a real
            // configuration error, not something to silently ignore.
            if verify.is_some() || script.is_some() || capture.is_some() {
                eprintln!(
                    "delima-compositor: --verify/--self-test/--capture need the nested backend"
                );
                std::process::exit(2);
            }
            kms::run(
                kms::Config {
                    spawn: args.spawn,
                    with_shell: args.with_shell,
                    wallpaper: args.wallpaper,
                    socket: args.socket.map(PathBuf::from),
                    no_xwayland: args.no_xwayland,
                    exit_with_spawn: args.exit_with_spawn,
                },
                resolved,
            )
        }
    }
}
