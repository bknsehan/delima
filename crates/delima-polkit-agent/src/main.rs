//! `delima-polkit-agent` binary entry point.

#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::gio::prelude::{ApplicationExt, ApplicationExtManual};
use gtk::glib;
use tupai::TupaiApplication;

use delima_polkit_agent::agent::{self, Agent, StartError};
use delima_polkit_agent::instance::InstanceLock;

const APP_ID: &str = "org.delima.PolKitAgent";
const WORKER_FLAG: &str = "--supervised-quit-file";

fn usage() -> &'static str {
    "\
DELIMA PolicyKit authentication agent

USAGE:
    delima-polkit-agent

Registers an org.freedesktop.PolicyKit1.AuthenticationAgent for the current
logind session and shows Tupai credential prompts for privileged actions.
"
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

fn main() -> glib::ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(position) = args.iter().position(|arg| arg == WORKER_FLAG) {
        let quit_file = args.get(position + 1).map(PathBuf::from);
        return run_worker(quit_file);
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }
    match supervise_and_exec(&args) {
        Ok(()) => glib::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "delima-polkit-agent: signal supervisor unavailable ({error}); continuing without it"
            );
            run_worker(None)
        }
    }
}

/// Replaces this process with a tiny shell supervisor that traps SIGINT and
/// SIGTERM and touches a quit file polled by the GTK worker.
///
/// glib 0.22 no longer exposes `g_unix_signal_add`, and this workspace forbids
/// `unsafe`, so a safe Rust signal disposition is not available directly.
/// Keeping the supervisor under the same PID means `kill <agent-pid>` triggers
/// a clean cancel + `UnregisterAuthenticationAgent`. Signals delivered to the
/// whole process group still end the worker immediately; polkitd removes the
/// registration when the system-bus unique name disappears.
fn supervise_and_exec(args: &[OsString]) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    let exe = std::env::current_exe()?;
    let quit = runtime_dir().join(format!("delima-polkit-agent-{}.quit", std::process::id()));
    let _ = std::fs::remove_file(&quit);
    // `$1` is the quit file, `$2` the worker executable, the rest user args.
    // On an interrupted `wait`, wait again so the quit file is not removed
    // before the worker finishes its clean shutdown.
    let script = r#"q=$1
exe=$2
shift 2
rm -f "$q"
trap 'touch "$q"' INT TERM
"$exe" --supervised-quit-file "$q" "$@" &
child=$!
wait "$child"
status=$?
while kill -0 "$child" 2>/dev/null; do
  wait "$child"
  status=$?
done
rm -f "$q"
exit "$status"
"#;
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(script)
        .arg("delima-polkit-agent-supervisor")
        .arg(&quit)
        .arg(&exe)
        .args(args);
    let error = command.exec();
    Err(error)
}

fn run_worker(quit_file: Option<PathBuf>) -> glib::ExitCode {
    let Some(session_id) = agent::resolve_session_id() else {
        eprintln!("delima-polkit-agent: cannot determine the current logind session");
        return glib::ExitCode::from(1);
    };
    let locale = agent::locale_from_env();

    let lock = match InstanceLock::acquire(&runtime_dir(), &session_id) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!(
                "delima-polkit-agent: another agent is already running for session {session_id}"
            );
            return glib::ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("delima-polkit-agent: cannot create session lock: {error}");
            return glib::ExitCode::from(1);
        }
    };

    if let Err(error) = gtk::init() {
        eprintln!("delima-polkit-agent: failed to initialize GTK: {error}");
        return glib::ExitCode::from(1);
    }

    // `TupaiApplication::new` installs `ThemeManager`, which watches
    // `appearance.conf` live; dialogs inherit accent, dark/light and
    // Transparent/Solid updates without restarting the agent.
    let app = TupaiApplication::new(APP_ID);
    let application = app.application().clone();
    let _hold = application.hold();

    let agent_slot: Rc<RefCell<Option<Rc<Agent>>>> = Rc::new(RefCell::new(None));
    let exit_code = Rc::new(Cell::new(0u8));
    {
        let agent_slot = Rc::clone(&agent_slot);
        let exit_code = Rc::clone(&exit_code);
        let application = application.clone();
        let session_id = session_id.clone();
        app.connect_activate(move |_app, _theme| {
            if agent_slot.borrow().is_some() {
                return;
            }
            match Agent::start(session_id.clone(), locale.clone()) {
                Ok(agent) => {
                    agent_slot.borrow_mut().replace(agent);
                }
                Err(error) => {
                    match error {
                        StartError::AlreadyRegistered => eprintln!(
                            "delima-polkit-agent: {error}; leaving the existing agent in charge"
                        ),
                        StartError::Other(message) => {
                            eprintln!("delima-polkit-agent: {message}");
                            exit_code.set(1);
                        }
                    }
                    application.quit();
                }
            }
        });
    }

    if let Some(quit_file) = quit_file {
        let application = application.clone();
        let agent_slot = Rc::clone(&agent_slot);
        glib::timeout_add_local(Duration::from_millis(120), move || {
            if quit_file.exists() {
                if let Some(agent) = agent_slot.borrow().as_ref() {
                    agent.shutdown();
                }
                application.quit();
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    // Sanitized argv: the internal `--supervised-quit-file` flag must never
    // reach GApplication's option parser.
    let _exit = application.run_with_args(&["delima-polkit-agent"]);
    if let Some(agent) = agent_slot.borrow().as_ref() {
        agent.shutdown();
    }
    let code = exit_code.get();
    drop(lock);
    glib::ExitCode::from(code)
}
