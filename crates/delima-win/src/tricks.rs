//! Curated `winetricks` / `protontricks` frontend and streaming process runner.
//!
//! Component commands are built through the helpers in `delima_system::win`;
//! no custom component server is used. Live process launches are gated behind
//! [`delima_system::mock`] so tests never spawn real `winetricks` or
//! `protontricks` binaries.

use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::rc::Rc;

use delima_system::win::{self, WinProbe, WinetricksVerb};
use delima_system::{Command, mock};
use gtk::gio::prelude::*;

/// One curated component exposed by the frontend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Component {
    /// Safe winetricks verb.
    pub verb: WinetricksVerb,
    /// Friendly label shown in the UI.
    pub label: &'static str,
}

/// Curated components in UI order.
pub const COMPONENTS: [Component; 7] = [
    Component {
        verb: WinetricksVerb::Dxvk,
        label: "DXVK",
    },
    Component {
        verb: WinetricksVerb::Vkd3d,
        label: "VKD3D-Proton",
    },
    Component {
        verb: WinetricksVerb::Vcrun2022,
        label: "VC++ 2022 Redist",
    },
    Component {
        verb: WinetricksVerb::Dotnet48,
        label: ".NET Framework 4.8",
    },
    Component {
        verb: WinetricksVerb::Mono,
        label: "Wine-Mono",
    },
    Component {
        verb: WinetricksVerb::Corefonts,
        label: "Core Fonts",
    },
    Component {
        verb: WinetricksVerb::D3dcompiler47,
        label: "D3DCompiler 47",
    },
];

/// The curated component catalog.
#[must_use]
pub fn components() -> &'static [Component] {
    &COMPONENTS
}

/// Backend tool used to install components.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TricksTool {
    /// Prefix-based `winetricks`.
    Winetricks,
    /// Steam-app-based `protontricks`.
    Protontricks,
}

impl TricksTool {
    /// Tool name for status labels and logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Winetricks => "winetricks",
            Self::Protontricks => "protontricks",
        }
    }
}

/// Chooses the available backend, preferring `winetricks` for prefixes.
#[must_use]
pub fn available_tool(probe: &WinProbe) -> Option<TricksTool> {
    if probe.winetricks.is_some() {
        Some(TricksTool::Winetricks)
    } else if probe.protontricks.is_some() {
        Some(TricksTool::Protontricks)
    } else {
        None
    }
}

/// Whether either `winetricks` or `protontricks` is installed.
#[must_use]
pub fn has_any_tool(probe: &WinProbe) -> bool {
    available_tool(probe).is_some()
}

fn valid_custom_verb(token: &str) -> bool {
    let mut chars = token.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    token.len() <= 64
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '=' | '+'))
}

/// Parses whitespace- or comma-separated custom winetricks verbs.
///
/// Verbs must start with an ASCII letter/digit and contain only
/// `[A-Za-z0-9_.=+-]`; leading dashes are rejected so users cannot inject
/// arbitrary tool flags.
pub fn parse_custom_verbs(input: &str) -> Result<Vec<String>, String> {
    let mut verbs: Vec<String> = Vec::new();
    let mut tokens = 0usize;
    for token in input
        .split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';')
        .filter(|token| !token.is_empty())
    {
        tokens += 1;
        if tokens > 32 {
            return Err("Too many custom verbs (limit 32).".to_string());
        }
        if !valid_custom_verb(token) {
            return Err(format!(
                "Invalid verb \"{token}\". Use letters, digits and _ . = + - without a leading dash."
            ));
        }
        let owned = token.to_string();
        if !verbs.contains(&owned) {
            verbs.push(owned);
        }
    }
    Ok(verbs)
}

fn env_assignment(key: &str, value: impl AsRef<OsStr>) -> OsString {
    let mut out = OsString::from(key);
    out.push("=");
    out.push(value.as_ref());
    out
}

/// Builds `env WINEPREFIX=<prefix> winetricks -q <verbs...>` for custom verbs.
#[must_use]
pub fn custom_winetricks_command_with(
    prefix: &Path,
    verbs: &[String],
    mocked: bool,
    available: bool,
) -> Option<Command> {
    if mocked
        || !available
        || prefix.as_os_str().is_empty()
        || verbs.is_empty()
        || !verbs.iter().all(|verb| valid_custom_verb(verb))
    {
        return None;
    }
    let mut args = vec![env_assignment("WINEPREFIX", prefix)];
    args.push(OsString::from("winetricks"));
    args.push(OsString::from("-q"));
    for verb in verbs {
        args.push(OsString::from(verb));
    }
    Some(Command::new("env", args))
}

/// Builds `protontricks -q <app_id> <verbs...>` for custom verbs.
#[must_use]
pub fn custom_protontricks_command_with(
    app_id: u32,
    verbs: &[String],
    mocked: bool,
    available: bool,
) -> Option<Command> {
    if mocked
        || !available
        || app_id == 0
        || verbs.is_empty()
        || !verbs.iter().all(|verb| valid_custom_verb(verb))
    {
        return None;
    }
    let mut args = vec![
        OsString::from("-q"),
        OsString::from(app_id.to_string()),
    ];
    for verb in verbs {
        args.push(OsString::from(verb));
    }
    Some(Command::new("protontricks", args))
}

/// Plans the commands for installing the selected components and custom verbs.
///
/// Commands are constructed through the `delima_system::win` helpers; the
/// caller must gate execution behind [`delima_system::mock`] (see
/// [`start_streaming`]).
pub fn plan_install_commands(
    probe: &WinProbe,
    tool: TricksTool,
    prefix: &Path,
    app_id: u32,
    selected: &[WinetricksVerb],
    custom: &str,
) -> Result<Vec<Command>, String> {
    let custom_verbs = parse_custom_verbs(custom)?;
    if selected.is_empty() && custom_verbs.is_empty() {
        return Err("Select at least one component or enter custom verbs.".to_string());
    }
    let mut commands = Vec::new();
    match tool {
        TricksTool::Winetricks => {
            if probe.winetricks.is_none() {
                return Err(
                    "winetricks is not installed. Install the Arch package `winetricks` to enable component installation."
                        .to_string(),
                );
            }
            if prefix.as_os_str().is_empty() {
                return Err("Choose a prefix first.".to_string());
            }
            for verb in selected {
                let command = win::winetricks_prefix_command_with(prefix, *verb, false, true)
                    .ok_or_else(|| format!("Could not build winetricks command for {}.", verb.id()))?;
                commands.push(command);
            }
            if !custom_verbs.is_empty() {
                let command =
                    custom_winetricks_command_with(prefix, &custom_verbs, false, true)
                        .ok_or_else(|| "Could not build custom winetricks command.".to_string())?;
                commands.push(command);
            }
        }
        TricksTool::Protontricks => {
            if probe.protontricks.is_none() {
                return Err(
                    "protontricks is not installed. Install it to install components into Steam prefixes."
                        .to_string(),
                );
            }
            if app_id == 0 {
                return Err("Enter a valid Steam App ID.".to_string());
            }
            for verb in selected {
                let command = win::protontricks_command_with(app_id, *verb, false, true)
                    .ok_or_else(|| format!("Could not build protontricks command for {}.", verb.id()))?;
                commands.push(command);
            }
            if !custom_verbs.is_empty() {
                let command =
                    custom_protontricks_command_with(app_id, &custom_verbs, false, true)
                        .ok_or_else(|| "Could not build custom protontricks command.".to_string())?;
                commands.push(command);
            }
        }
    }
    Ok(commands)
}

/// Outcome of one streamed component command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessOutcome {
    /// The process exited; `success` is true for status zero.
    Exited {
        /// Raw exit status.
        status: i32,
        /// Whether the process succeeded.
        success: bool,
    },
    /// The process could not be started or wait failed.
    Failed(String),
    /// The user cancelled the process.
    Cancelled,
    /// Mock mode suppressed the spawn.
    Mocked,
}

/// Handle to a running streamed process, used by the UI Cancel button.
pub struct StreamProcess {
    subprocess: gtk::gio::Subprocess,
    cancellable: gtk::gio::Cancellable,
}

impl StreamProcess {
    /// Cancels output streaming and terminates the child process.
    pub fn cancel(&self) {
        self.cancellable.cancel();
        let _ = self.subprocess.force_exit();
    }
}

/// Starts `command` with stdout/stderr streamed line by line to `on_line`.
///
/// The spawn is always gated behind [`delima_system::mock`] as well as the
/// explicit `mocked` flag. In mock mode no process is created: the command is
/// logged with a `[mock]` prefix and `on_done` is called synchronously with
/// [`ProcessOutcome::Mocked`].
pub fn start_streaming<L, D>(
    command: &Command,
    mocked: bool,
    on_line: L,
    on_done: D,
) -> Result<Option<StreamProcess>, String>
where
    L: Fn(String) + 'static,
    D: FnOnce(ProcessOutcome) + 'static,
{
    if mocked || mock() {
        on_line(format!("[mock] {}", command.display()));
        on_done(ProcessOutcome::Mocked);
        return Ok(None);
    }

    let mut argv: Vec<OsString> = vec![OsString::from(command.program)];
    argv.extend(command.args.iter().cloned());
    let borrowed: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();
    let flags = gtk::gio::SubprocessFlags::STDOUT_PIPE | gtk::gio::SubprocessFlags::STDERR_PIPE;
    let subprocess = gtk::gio::Subprocess::newv(&borrowed, flags)
        .map_err(|error| format!("Could not start {}: {error}", command.display()))?;
    let cancellable = gtk::gio::Cancellable::new();
    let on_line: Rc<dyn Fn(String)> = Rc::new(on_line);
    let done_slot: Rc<RefCell<Option<Box<dyn FnOnce(ProcessOutcome)>>>> =
        Rc::new(RefCell::new(Some(Box::new(on_done))));
    let finish: Rc<dyn Fn(ProcessOutcome)> = {
        let done_slot = Rc::clone(&done_slot);
        Rc::new(move |outcome| {
            if let Some(callback) = done_slot.borrow_mut().take() {
                callback(outcome);
            }
        })
    };
    let remaining = Rc::new(Cell::new(0usize));
    let wait_started = Rc::new(Cell::new(false));

    let on_eof: Rc<dyn Fn()> = {
        let remaining = Rc::clone(&remaining);
        let wait_started = Rc::clone(&wait_started);
        let subprocess = subprocess.clone();
        let cancellable = cancellable.clone();
        let finish = Rc::clone(&finish);
        Rc::new(move || {
            let left = remaining.get().saturating_sub(1);
            remaining.set(left);
            if left != 0 || wait_started.replace(true) {
                return;
            }
            let wait_process = subprocess.clone();
            let finish = Rc::clone(&finish);
            let cancellable_check = cancellable.clone();
            subprocess.wait_async(Some(&cancellable), move |result| {
                if cancellable_check.is_cancelled() {
                    finish(ProcessOutcome::Cancelled);
                    return;
                }
                match result {
                    Ok(()) => finish(ProcessOutcome::Exited {
                        status: wait_process.exit_status(),
                        success: wait_process.is_successful(),
                    }),
                    Err(error) => finish(ProcessOutcome::Failed(error.to_string())),
                }
            });
        })
    };

    let mut streams = 0usize;
    if let Some(stdout) = subprocess.stdout_pipe() {
        streams += 1;
        read_stream(stdout, cancellable.clone(), Rc::clone(&on_line), Rc::clone(&on_eof));
    }
    if let Some(stderr) = subprocess.stderr_pipe() {
        streams += 1;
        read_stream(stderr, cancellable.clone(), Rc::clone(&on_line), Rc::clone(&on_eof));
    }
    remaining.set(streams);
    if streams == 0 {
        on_eof();
    }

    Ok(Some(StreamProcess {
        subprocess,
        cancellable,
    }))
}

fn read_stream(
    stream: gtk::gio::InputStream,
    cancellable: gtk::gio::Cancellable,
    on_line: Rc<dyn Fn(String)>,
    on_eof: Rc<dyn Fn()>,
) {
    let reader = gtk::gio::DataInputStream::new(&stream);
    read_next_line(reader, cancellable, on_line, on_eof);
}

fn read_next_line(
    reader: gtk::gio::DataInputStream,
    cancellable: gtk::gio::Cancellable,
    on_line: Rc<dyn Fn(String)>,
    on_eof: Rc<dyn Fn()>,
) {
    use gtk::gio::prelude::*;

    let next_reader = reader.clone();
    let next_cancellable = cancellable.clone();
    let next_line = Rc::clone(&on_line);
    reader.read_line_utf8_async(
        gtk::glib::Priority::DEFAULT,
        Some(&cancellable),
        move |result| match result {
            Ok(Some(line)) => {
                on_line(line.to_string());
                read_next_line(next_reader, next_cancellable, next_line, on_eof);
            }
            Ok(None) => on_eof(),
            Err(error) => {
                if !error.matches(gtk::gio::IOErrorEnum::Cancelled) {
                    on_line(format!("[error] {error}"));
                }
                on_eof();
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn probe(winetricks: bool, protontricks: bool) -> WinProbe {
        WinProbe {
            wine: Some(PathBuf::from("/usr/bin/wine")),
            winetricks: winetricks.then(|| PathBuf::from("/usr/bin/winetricks")),
            protontricks: protontricks.then(|| PathBuf::from("/usr/bin/protontricks")),
            ..WinProbe::default()
        }
    }

    #[test]
    fn curated_catalog_covers_expected_components() {
        let labels: Vec<&str> = components().iter().map(|component| component.label).collect();
        for expected in [
            "DXVK",
            "VKD3D-Proton",
            "VC++ 2022 Redist",
            "Wine-Mono",
            "Core Fonts",
        ] {
            assert!(labels.contains(&expected), "missing {expected}");
        }
        for component in components() {
            assert_eq!(WinetricksVerb::parse(component.verb.id()), Some(component.verb));
            assert!(!component.verb.description().is_empty());
        }
        assert_eq!(available_tool(&probe(true, false)), Some(TricksTool::Winetricks));
        assert_eq!(available_tool(&probe(false, true)), Some(TricksTool::Protontricks));
        assert_eq!(available_tool(&probe(false, false)), None);
    }

    #[test]
    fn custom_verbs_parse_and_build_safe_commands() {
        let verbs = parse_custom_verbs("win10, d3dcompiler_47  win10 corefonts").unwrap();
        assert_eq!(verbs, ["win10", "d3dcompiler_47", "corefonts"]);
        assert!(parse_custom_verbs("--evil").is_err());
        assert!(parse_custom_verbs("bad$verb").is_err());
        assert_eq!(
            parse_custom_verbs("good;also-good").unwrap(),
            ["good", "also-good"]
        );
        assert!(parse_custom_verbs("").unwrap().is_empty());

        let prefix = Path::new("/data/delima-win/prefixes/game");
        assert!(custom_winetricks_command_with(prefix, &verbs, true, true).is_none());
        assert!(custom_winetricks_command_with(prefix, &verbs, false, false).is_none());
        assert!(custom_winetricks_command_with(prefix, &[], false, true).is_none());
        let command = custom_winetricks_command_with(prefix, &verbs, false, true).unwrap();
        assert_eq!(command.program, "env");
        assert_eq!(
            command.display(),
            "env WINEPREFIX=/data/delima-win/prefixes/game winetricks -q win10 d3dcompiler_47 corefonts"
        );
        let protontricks = custom_protontricks_command_with(620, &verbs, false, true).unwrap();
        assert_eq!(protontricks.display(), "protontricks -q 620 win10 d3dcompiler_47 corefonts");
        assert!(custom_protontricks_command_with(0, &verbs, false, true).is_none());
    }

    #[test]
    fn plan_install_commands_wraps_winetricks_and_protontricks_helpers() {
        let prefix = Path::new("/data/delima-win/prefixes/game");
        let winetricks_probe = probe(true, false);
        let commands = plan_install_commands(
            &winetricks_probe,
            TricksTool::Winetricks,
            prefix,
            0,
            &[WinetricksVerb::Dxvk, WinetricksVerb::Mono],
            "win10",
        )
        .unwrap();
        let displays: Vec<String> = commands.iter().map(Command::display).collect();
        assert_eq!(
            displays,
            [
                "env WINEPREFIX=/data/delima-win/prefixes/game winetricks -q dxvk",
                "env WINEPREFIX=/data/delima-win/prefixes/game winetricks -q mono",
                "env WINEPREFIX=/data/delima-win/prefixes/game winetricks -q win10",
            ]
        );
        assert!(plan_install_commands(
            &winetricks_probe,
            TricksTool::Winetricks,
            prefix,
            0,
            &[],
            " ",
        )
        .is_err());
        assert!(plan_install_commands(
            &probe(false, true),
            TricksTool::Winetricks,
            prefix,
            0,
            &[WinetricksVerb::Dxvk],
            "",
        )
        .is_err());

        let protontricks_probe = probe(false, true);
        let commands = plan_install_commands(
            &protontricks_probe,
            TricksTool::Protontricks,
            prefix,
            620,
            &[WinetricksVerb::Vcrun2022],
            "win10",
        )
        .unwrap();
        let displays: Vec<String> = commands.iter().map(Command::display).collect();
        assert_eq!(
            displays,
            [
                "protontricks -q 620 vcrun2022",
                "protontricks -q 620 win10",
            ]
        );
        assert!(plan_install_commands(
            &protontricks_probe,
            TricksTool::Protontricks,
            prefix,
            0,
            &[WinetricksVerb::Dxvk],
            "",
        )
        .is_err());
    }

    #[test]
    fn mocked_streaming_never_spawns_missing_binary() {
        let command = Command::new(
            "delima-definitely-not-installed-winetricks",
            ["-q", "dxvk"],
        );
        let lines = Rc::new(RefCell::new(Vec::new()));
        let outcome = Rc::new(RefCell::new(None));
        let line_sink = Rc::clone(&lines);
        let outcome_sink = Rc::clone(&outcome);
        let handle = start_streaming(
            &command,
            true,
            move |line| line_sink.borrow_mut().push(line),
            move |result| *outcome_sink.borrow_mut() = Some(result),
        )
        .unwrap();
        assert!(handle.is_none());
        assert_eq!(*outcome.borrow(), Some(ProcessOutcome::Mocked));
        let lines = lines.borrow();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("[mock] "));
        assert!(lines[0].contains("winetricks -q dxvk"));
    }
}
