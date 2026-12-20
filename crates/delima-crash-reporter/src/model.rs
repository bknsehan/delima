//! Pure data model for crash records and report metadata.

/// Where a crash record came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CrashSource {
    /// Unknown or synthetic source.
    #[default]
    Unknown,
    /// A row from `coredumpctl list --no-pager --no-legend`.
    CoredumpctlList,
    /// A block from `coredumpctl info <pid>`.
    CoredumpctlInfo,
    /// A `systemd-coredump` line from the systemd journal.
    Journal,
    /// A standalone crash report file.
    StandaloneReport,
    /// Built-in sample data used in mock mode.
    Mock,
}

impl CrashSource {
    /// Short human-readable label for the source.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::CoredumpctlList => "coredumpctl list",
            Self::CoredumpctlInfo => "coredumpctl info",
            Self::Journal => "systemd journal",
            Self::StandaloneReport => "report file",
            Self::Mock => "mock sample",
        }
    }
}

/// One local crash record.
///
/// Every field other than [`CrashEntry::timestamp`] and
/// [`CrashEntry::executable`] is optional by design: partial `coredumpctl`
/// output, journal lines and hand-written reports must never panic a parser or
/// a formatter. Missing values are rendered as `unknown` / `-`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrashEntry {
    /// Process ID (`None` when the source did not record one).
    pub pid: Option<u32>,
    /// Real user ID.
    pub uid: Option<u32>,
    /// Real group ID.
    pub gid: Option<u32>,
    /// Normalized signal name such as `SIGSEGV`.
    pub signal: Option<String>,
    /// Numeric signal such as `11`.
    pub signal_number: Option<u32>,
    /// Timestamp text as recorded by the source.
    pub timestamp: String,
    /// Executable path, or the short process name from a journal line.
    pub executable: String,
    /// Short process name (`delima-files`, `foo`, ...).
    pub process_name: String,
    /// Core file status (`present`, `missing`, `journal`, ...).
    pub core_file: Option<String>,
    /// Core file path (`Storage:` in `coredumpctl info`).
    pub storage: Option<String>,
    /// Core size text (`1.2M`, ...).
    pub size: Option<String>,
    /// Systemd unit, e.g. `app-gnome-io.delima.DelimaFiles-4242.scope`.
    pub unit: Option<String>,
    /// Desktop application ID matched from the unit or executable.
    pub desktop_app: Option<String>,
    /// Hostname recorded by the source.
    pub hostname: Option<String>,
    /// Command line (redacted before export).
    pub command_line: Option<String>,
    /// Human-readable crash message.
    pub message: Option<String>,
    /// Captured stack trace / journal continuation lines.
    pub stack_trace: Vec<String>,
    /// Full source output, preserved for the technical report viewer.
    pub raw_report: Option<String>,
    /// Where this record came from.
    pub source: CrashSource,
}

impl CrashEntry {
    /// Best display name for the crashing application.
    #[must_use]
    pub fn app_name(&self) -> String {
        if !self.process_name.trim().is_empty() {
            return self.process_name.trim().to_string();
        }
        let base = basename(&self.executable);
        if !base.is_empty() {
            return base.to_string();
        }
        if let Some(app) = self.desktop_app.as_deref()
            && !app.trim().is_empty()
        {
            return app.trim().to_string();
        }
        if let Some(unit) = self.unit.as_deref()
            && !unit.trim().is_empty()
        {
            return unit.trim().to_string();
        }
        "Unknown process".to_string()
    }

    /// Short signal label for list rows (`SIGSEGV`, `SIGABRT`, `unknown`).
    #[must_use]
    pub fn signal_label(&self) -> String {
        if let Some(signal) = self.signal.as_deref()
            && !signal.trim().is_empty()
        {
            return signal.trim().to_string();
        }
        if let Some(number) = self.signal_number {
            return signal_name_for_number(number)
                .unwrap_or("SIG?")
                .to_string();
        }
        "unknown".to_string()
    }

    /// Signal label with its numeric value when known (`SIGSEGV (11)`).
    #[must_use]
    pub fn display_signal(&self) -> String {
        match (self.signal.as_deref(), self.signal_number) {
            (Some(signal), Some(number)) if !signal.trim().is_empty() => {
                format!("{} ({number})", signal.trim())
            }
            (Some(signal), None) if !signal.trim().is_empty() => signal.trim().to_string(),
            (_, Some(number)) => match signal_name_for_number(number) {
                Some(name) => format!("{name} ({number})"),
                None => format!("signal {number}"),
            },
            _ => "unknown".to_string(),
        }
    }

    /// Core file status with storage path when available.
    #[must_use]
    pub fn core_status(&self) -> String {
        let status = self
            .core_file
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let storage = self
            .storage
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        match (status, storage) {
            (Some(status), Some(storage)) => format!("{status} · {storage}"),
            (Some(status), None) => status.to_string(),
            (None, Some(storage)) => format!("not recorded · {storage}"),
            (None, None) => "unknown".to_string(),
        }
    }
}

/// Base name of a path, returning the input unchanged when it has no separator.
#[must_use]
pub fn basename(path: &str) -> &str {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "";
    }
    trimmed
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(trimmed)
}

/// Parse a leading unsigned integer from a token such as `1234 (foo)` or `11`.
#[must_use]
pub fn leading_u32(text: &str) -> Option<u32> {
    let trimmed = text.trim_start();
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok()
}

/// Whether a string is a valid pure unsigned integer token.
#[must_use]
pub fn parse_u32_token(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u32>().ok()
}

/// Map a signal number to its conventional Linux name.
#[must_use]
pub fn signal_name_for_number(number: u32) -> Option<&'static str> {
    Some(match number {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        16 => "SIGSTKFLT",
        17 => "SIGCHLD",
        18 => "SIGCONT",
        19 => "SIGSTOP",
        20 => "SIGTSTP",
        21 => "SIGTTIN",
        22 => "SIGTTOU",
        23 => "SIGURG",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        26 => "SIGVTALRM",
        27 => "SIGPROF",
        28 => "SIGWINCH",
        29 => "SIGIO",
        30 => "SIGPWR",
        31 => "SIGSYS",
        _ => return None,
    })
}

/// Map a signal name (with or without the `SIG` prefix) to its number on Linux.
#[must_use]
pub fn signal_number_for_name(name: &str) -> Option<u32> {
    let upper = name.trim().to_ascii_uppercase();
    let upper = upper.strip_prefix("SIG").unwrap_or(&upper);
    Some(match upper {
        "HUP" => 1,
        "INT" => 2,
        "QUIT" => 3,
        "ILL" => 4,
        "TRAP" => 5,
        "ABRT" | "IOT" => 6,
        "BUS" => 7,
        "FPE" => 8,
        "KILL" => 9,
        "USR1" => 10,
        "SEGV" => 11,
        "USR2" => 12,
        "PIPE" => 13,
        "ALRM" => 14,
        "TERM" => 15,
        "STKFLT" => 16,
        "CHLD" => 17,
        "CONT" => 18,
        "STOP" => 19,
        "TSTP" => 20,
        "TTIN" => 21,
        "TTOU" => 22,
        "URG" => 23,
        "XCPU" => 24,
        "XFSZ" => 25,
        "VTALRM" => 26,
        "PROF" => 27,
        "WINCH" => 28,
        "IO" => 29,
        "PWR" => 30,
        "SYS" => 31,
        _ => return None,
    })
}

/// Normalize a signal spelling (`SEGV`, `SIGSEGV`, `11`, `11 (SEGV)`,
/// `SIGSEGV (11)`) to `SIGSEGV`. Returns `None` for placeholders such as `-`
/// or unknown text.
#[must_use]
pub fn normalize_signal(raw: &str) -> Option<String> {
    parse_signal_parts(raw).0
}

fn parse_signal_atom(atom: &str) -> (Option<String>, Option<u32>) {
    let trimmed = atom.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    if let Some(number) = parse_u32_token(trimmed) {
        return (
            signal_name_for_number(number).map(str::to_string),
            Some(number),
        );
    }
    if let Some(name) = normalize_signal_name(trimmed) {
        let number = signal_number_for_name(&name);
        return (Some(name), number);
    }
    (None, None)
}

fn parse_signal_parts(raw: &str) -> (Option<String>, Option<u32>) {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "-"
        || trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return (None, None);
    }
    let (name, number) = if let Some((left, right)) = trimmed.split_once('/') {
        let (left_name, left_number) = parse_signal_atom(left);
        let (right_name, right_number) = parse_signal_atom(right);
        (left_name.or(right_name), left_number.or(right_number))
    } else if let Some(open) = trimmed.find('(') {
        let prefix = trimmed[..open].trim();
        let inside = trimmed[open + 1..]
            .split(')')
            .next()
            .unwrap_or("")
            .trim();
        let (prefix_name, prefix_number) = parse_signal_atom(prefix);
        let (inside_name, inside_number) = parse_signal_atom(inside);
        (
            prefix_name.or(inside_name),
            prefix_number.or(inside_number),
        )
    } else {
        parse_signal_atom(trimmed)
    };
    let number =
        number.or_else(|| name.as_deref().and_then(signal_number_for_name));
    (name, number)
}

fn normalize_signal_name(name: &str) -> Option<String> {
    let upper = name.trim().to_ascii_uppercase();
    if upper.is_empty() || !upper.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return None;
    }
    if let Some(rest) = upper.strip_prefix("SIG") {
        if rest.is_empty() {
            return None;
        }
        return Some(format!("SIG{rest}"));
    }
    if signal_number_for_name(&upper).is_some() {
        return Some(format!("SIG{upper}"));
    }
    None
}

/// Parse a `Signal:` value into `(name, number)`.
#[must_use]
pub fn parse_signal_field(raw: &str) -> (Option<String>, Option<u32>) {
    parse_signal_parts(raw)
}

/// Match a desktop application ID from a systemd unit and/or executable.
#[must_use]
pub fn desktop_app_for(
    executable: &str,
    process_name: &str,
    unit: Option<&str>,
) -> Option<String> {
    if let Some(unit) = unit {
        let unit = unit.trim();
        for prefix in ["app-gnome-", "app-"] {
            if let Some(rest) = unit.strip_prefix(prefix) {
                let rest = rest.strip_suffix(".scope").unwrap_or(rest);
                let app_id = rest
                    .rsplit_once('-')
                    .filter(|(_, tail)| tail.chars().all(|ch| ch.is_ascii_digit()))
                    .map(|(head, _)| head)
                    .unwrap_or(rest)
                    .trim();
                if app_id.contains('.') {
                    return Some(app_id.to_string());
                }
            }
        }
    }
    let base = {
        let from_path = basename(executable);
        if !from_path.is_empty() {
            from_path
        } else {
            basename(process_name)
        }
    };
    if base.is_empty() {
        return None;
    }
    if base == "delima-terminal" {
        return Some("dev.delima.Terminal".to_string());
    }
    if let Some(rest) = base.strip_prefix("delima-") {
        let mut id = String::from("io.delima.Delima");
        for part in rest.split('-').filter(|part| !part.is_empty()) {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                id.extend(first.to_uppercase());
                id.push_str(chars.as_str());
            }
        }
        if id.len() > "io.delima.Delima".len() {
            return Some(id);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_signal_spellings() {
        assert_eq!(normalize_signal("SIGSEGV").as_deref(), Some("SIGSEGV"));
        assert_eq!(normalize_signal("SEGV").as_deref(), Some("SIGSEGV"));
        assert_eq!(normalize_signal("11").as_deref(), Some("SIGSEGV"));
        assert_eq!(normalize_signal("11 (SEGV)").as_deref(), Some("SIGSEGV"));
        assert_eq!(normalize_signal("6/ABRT").as_deref(), Some("SIGABRT"));
        assert_eq!(normalize_signal("-"), None);
        assert_eq!(normalize_signal(""), None);
        assert_eq!(normalize_signal("???"), None);
    }

    #[test]
    fn derives_desktop_apps_from_units_and_binaries() {
        assert_eq!(
            desktop_app_for(
                "/usr/bin/foo",
                "foo",
                Some("app-gnome-org.gnome.Nautilus-1234.scope")
            )
            .as_deref(),
            Some("org.gnome.Nautilus")
        );
        assert_eq!(
            desktop_app_for("/usr/bin/delima-files", "delima-files", None).as_deref(),
            Some("io.delima.DelimaFiles")
        );
        assert_eq!(
            desktop_app_for("/usr/bin/delima-system-monitor", "", None).as_deref(),
            Some("io.delima.DelimaSystemMonitor")
        );
        assert_eq!(desktop_app_for("/usr/bin/foo", "foo", None), None);
    }

    #[test]
    fn entry_helpers_never_panic_on_partial_records() {
        let empty = CrashEntry::default();
        assert_eq!(empty.app_name(), "Unknown process");
        assert_eq!(empty.signal_label(), "unknown");
        assert_eq!(empty.display_signal(), "unknown");
        assert_eq!(empty.core_status(), "unknown");

        let number_only = CrashEntry {
            signal_number: Some(11),
            ..Default::default()
        };
        assert_eq!(number_only.signal_label(), "SIGSEGV");
        assert_eq!(number_only.display_signal(), "SIGSEGV (11)");
    }
}
