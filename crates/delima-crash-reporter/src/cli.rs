//! Command-line parsing for `delima-crash-reporter`.
//!
//! Kept pure so unit tests can exercise every option without starting GTK.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

/// Help text printed by `-h` / `--help` and on argument errors.
pub const USAGE: &str = "\
Usage: delima-crash-reporter [OPTIONS]

View local crash diagnostics and export reports. Nothing is uploaded automatically.

Options:
      --pid <PID>       Select the crash with this process ID
      --unit <NAME>     Filter crashes by systemd unit
      --exe <PATH>      Filter crashes by executable path
      --file <PATH>     Open a standalone crash report file
  -h, --help            Show this help
";

/// Parsed command-line options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliOptions {
    /// Select/filter by process ID.
    pub pid: Option<u32>,
    /// Select/filter by systemd unit.
    pub unit: Option<String>,
    /// Select/filter by executable path or process name.
    pub exe: Option<String>,
    /// Standalone report file to open.
    pub file: Option<PathBuf>,
    /// Show help and exit.
    pub help: bool,
}

/// Argument parsing failure with a user-facing message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError {
    /// Explanation of what was wrong.
    pub message: String,
}

impl CliError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

fn require_value(
    args: &[OsString],
    index: &mut usize,
    option: &str,
    inline: Option<String>,
) -> Result<String, CliError> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(CliError::new(format!("option '{option}' requires a value")));
        }
        return Ok(value);
    }
    *index += 1;
    let Some(value) = args.get(*index) else {
        return Err(CliError::new(format!("option '{option}' requires a value")));
    };
    let value = value.to_string_lossy().into_owned();
    if value.is_empty() {
        return Err(CliError::new(format!("option '{option}' requires a value")));
    }
    Ok(value)
}

fn parse_pid(value: &str) -> Result<u32, CliError> {
    let trimmed = value.trim();
    let pid = trimmed
        .parse::<u32>()
        .map_err(|_| CliError::new(format!("invalid PID '{value}': expected a positive integer")))?;
    if pid == 0 {
        return Err(CliError::new("invalid PID '0': expected a positive integer"));
    }
    Ok(pid)
}

/// Parse application arguments (without `argv[0]`).
///
/// Supports `--option value` and `--option=value`, one positional report path
/// as a shorthand for `--file`, and `-h` / `--help`.
pub fn parse_cli<I>(args: I) -> Result<CliOptions, CliError>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    let mut options = CliOptions::default();
    let mut index = 0;
    let mut positional_only = false;
    while index < args.len() {
        let raw = args[index].to_string_lossy().into_owned();
        if positional_only {
            if options.file.is_none() {
                options.file = Some(PathBuf::from(&raw));
            } else {
                return Err(CliError::new(format!("unexpected argument '{raw}'")));
            }
            index += 1;
            continue;
        }
        if raw == "--" {
            positional_only = true;
            index += 1;
            continue;
        }
        if raw == "-h" || raw == "--help" {
            options.help = true;
            return Ok(options);
        }
        if let Some(rest) = raw.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (rest, None),
            };
            match name {
                "pid" => {
                    let value = require_value(&args, &mut index, "--pid", inline)?;
                    options.pid = Some(parse_pid(&value)?);
                }
                "unit" => {
                    let value = require_value(&args, &mut index, "--unit", inline)?;
                    options.unit = Some(value);
                }
                "exe" => {
                    let value = require_value(&args, &mut index, "--exe", inline)?;
                    options.exe = Some(value);
                }
                "file" => {
                    let value = require_value(&args, &mut index, "--file", inline)?;
                    options.file = Some(PathBuf::from(value));
                }
                "" => {
                    return Err(CliError::new(format!("unexpected argument '{raw}'")));
                }
                _ => {
                    return Err(CliError::new(format!("unknown option '--{name}'")));
                }
            }
            index += 1;
            continue;
        }
        if raw.starts_with('-') && raw != "-" {
            return Err(CliError::new(format!("unknown option '{raw}'")));
        }
        if options.file.is_none() {
            options.file = Some(PathBuf::from(&raw));
        } else {
            return Err(CliError::new(format!("unexpected argument '{raw}'")));
        }
        index += 1;
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliOptions, CliError> {
        parse_cli(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_all_supported_options() {
        let options = parse(&[
            "--pid",
            "4242",
            "--unit",
            "app-gnome-io.delima.DelimaFiles-4242.scope",
            "--exe",
            "/usr/bin/delima-files",
            "--file",
            "/tmp/report.txt",
        ])
        .expect("valid options");
        assert_eq!(options.pid, Some(4242));
        assert_eq!(
            options.unit.as_deref(),
            Some("app-gnome-io.delima.DelimaFiles-4242.scope")
        );
        assert_eq!(options.exe.as_deref(), Some("/usr/bin/delima-files"));
        assert_eq!(options.file, Some(PathBuf::from("/tmp/report.txt")));
        assert!(!options.help);
    }

    #[test]
    fn parses_equals_forms_and_positional_report() {
        let options = parse(&["--pid=7", "--unit=foo.service", "--exe=bar", "report.txt"])
            .expect("valid options");
        assert_eq!(options.pid, Some(7));
        assert_eq!(options.unit.as_deref(), Some("foo.service"));
        assert_eq!(options.exe.as_deref(), Some("bar"));
        assert_eq!(options.file, Some(PathBuf::from("report.txt")));
    }

    #[test]
    fn help_short_circuits_without_validation() {
        let options = parse(&["--help"]).expect("help");
        assert!(options.help);
        let options = parse(&["-h", "--pid", "bad"]).expect("help short-circuit");
        assert!(options.help);
    }

    #[test]
    fn rejects_invalid_pid_values_and_missing_arguments() {
        assert!(parse(&["--pid"]).is_err());
        assert!(parse(&["--pid", "abc"]).is_err());
        assert!(parse(&["--pid=0"]).is_err());
        assert!(parse(&["--unit"]).is_err());
        assert!(parse(&["--exe="]).is_err());
        assert!(parse(&["--file"]).is_err());
        assert!(parse(&["--unknown"]).is_err());
        assert!(parse(&["-x"]).is_err());
        assert!(parse(&["one.txt", "two.txt"]).is_err());
    }

    #[test]
    fn usage_documents_every_option() {
        for option in ["--pid", "--unit", "--exe", "--file", "-h", "--help"] {
            assert!(USAGE.contains(option), "usage missing {option}");
        }
    }
}
