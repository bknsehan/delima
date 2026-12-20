//! Pure-Rust parsers for local crash data sources.
//!
//! Inputs are plain `&str` so callers can exercise every parser without a
//! display, a journal, or `coredumpctl` installed. Parsers are deliberately
//! total: malformed, truncated or partial lines are skipped or left empty, and
//! never panic.

use crate::model::{
    CrashEntry, CrashSource, basename, desktop_app_for, leading_u32, parse_signal_field,
    parse_u32_token,
};

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn core_field(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "-" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Parse `coredumpctl list --no-pager --no-legend`.
///
/// Typical rows (`coredumpctl` <= 255):
/// `Wed 2026-12-16 18:42:11 UTC 4242 1000 1000 SIGSEGV present /usr/bin/delima-files 4.2M`
///
/// Newer builds may append a storage column or abbreviate the signal; the
/// parser locates the PID/UID/GID/SIG quartet instead of assuming fixed column
/// offsets, so both layouts work and header noise is ignored.
#[must_use]
pub fn parse_coredumpctl_list(input: &str) -> Vec<CrashEntry> {
    let mut entries = Vec::new();
    for line in input.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 4 {
            continue;
        }
        let mut header = None;
        let max_start = tokens.len().saturating_sub(4);
        for index in 0..=max_start {
            let Some(pid) = parse_u32_token(tokens[index]) else {
                continue;
            };
            let Some(uid) = parse_u32_token(tokens[index + 1]) else {
                continue;
            };
            let Some(gid) = parse_u32_token(tokens[index + 2]) else {
                continue;
            };
            let signal_token = tokens[index + 3];
            let (signal, signal_number) = parse_signal_field(signal_token);
            let placeholder = signal_token.trim() == "-";
            if signal.is_none() && signal_number.is_none() && !placeholder {
                continue;
            }
            // A bare numeric token such as `4` is too weak on its own: require
            // the core-file and executable columns to back it up.
            let has_alpha = signal_token
                .chars()
                .any(|ch| ch.is_ascii_alphabetic());
            let trailing = tokens.len().saturating_sub(index + 4);
            if !placeholder && !has_alpha && trailing < 2 {
                continue;
            }
            header = Some((index, pid, uid, gid, signal, signal_number));
            break;
        }
        let Some((index, pid, uid, gid, signal, signal_number)) = header else {
            continue;
        };
        let timestamp = tokens[..index].join(" ");
        let rest = &tokens[index + 4..];
        let core_file = rest.first().and_then(|value| core_field(value));
        let executable = rest
            .get(1)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty() && *value != "-")
            .unwrap_or("")
            .to_string();
        let size = rest
            .get(2)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty() && *value != "-")
            .map(str::to_string);
        let storage = if rest.len() > 3 {
            let tail = rest[3..].join(" ");
            non_empty_trimmed(&tail)
        } else {
            None
        };
        let process_name = basename(&executable).to_string();
        let desktop_app = desktop_app_for(&executable, &process_name, None);
        entries.push(CrashEntry {
            pid: Some(pid),
            uid: Some(uid),
            gid: Some(gid),
            signal,
            signal_number,
            timestamp,
            executable,
            process_name,
            core_file,
            storage,
            size,
            desktop_app,
            source: CrashSource::CoredumpctlList,
            ..Default::default()
        });
    }
    entries
}

fn split_field(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    Some((key, value.trim()))
}

fn strip_trailing_parenthetical(value: &str) -> String {
    let trimmed = value.trim();
    if !trimmed.ends_with(')') {
        return trimmed.to_string();
    }
    let Some(open) = trimmed.rfind('(') else {
        return trimmed.to_string();
    };
    // Only strip trailing relative-time annotations like "(2 days ago)".
    let inside = &trimmed[open + 1..trimmed.len() - 1];
    if inside.contains("ago") || inside.contains("left") {
        trimmed[..open].trim_end().to_string()
    } else {
        trimmed.to_string()
    }
}

fn split_storage_status(value: &str) -> (Option<String>, Option<String>) {
    let trimmed = value.trim();
    if trimmed.ends_with(')')
        && let Some(open) = trimmed.rfind('(')
    {
        let path = trimmed[..open].trim();
        let status = trimmed[open + 1..trimmed.len() - 1].trim();
        return (
            non_empty_trimmed(status),
            non_empty_trimmed(path),
        );
    }
    (None, non_empty_trimmed(trimmed))
}

fn is_stack_frame(trimmed: &str) -> bool {
    if let Some(rest) = trimmed.strip_prefix('#') {
        return rest.chars().next().is_some_and(|ch| ch.is_ascii_digit());
    }
    false
}

fn parse_pid_and_name(value: &str) -> (Option<u32>, Option<String>) {
    let pid = leading_u32(value);
    let name = value
        .find('(')
        .and_then(|open| {
            let rest = &value[open + 1..];
            rest.find(')').map(|close| rest[..close].trim().to_string())
        })
        .filter(|name| !name.is_empty());
    (pid, name)
}

/// Parse a `Process <pid> (<name>) of user <uid>` fragment.
fn parse_process_fragment(message: &str) -> Option<(u32, Option<String>, Option<u32>)> {
    let start = message.find("Process ")?;
    let rest = message[start + "Process ".len()..].trim_start();
    let pid = leading_u32(rest)?;
    let after_pid = rest[pid.to_string().len()..].trim_start();
    let name = if let Some(inner) = after_pid.strip_prefix('(') {
        inner
            .find(')')
            .map(|close| inner[..close].trim().to_string())
            .filter(|name| !name.is_empty())
    } else {
        None
    };
    let uid = message.find("of user ").and_then(|index| {
        let tail = message[index + "of user ".len()..].trim_start();
        leading_u32(tail)
    });
    Some((pid, name, uid))
}

fn signal_from_message(message: &str) -> (Option<String>, Option<u32>) {
    if let Some(index) = message.find("with signal ") {
        let tail = message[index + "with signal ".len()..].trim_start();
        let token: String = tail
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '(' | ')'))
            .collect();
        return parse_signal_field(&token);
    }
    (None, None)
}

fn update_process_names(entry: &mut CrashEntry) {
    if entry.process_name.is_empty() && !entry.executable.is_empty() {
        entry.process_name = basename(&entry.executable).to_string();
    }
    if entry.desktop_app.is_none() {
        entry.desktop_app =
            desktop_app_for(&entry.executable, &entry.process_name, entry.unit.as_deref());
    }
    if entry.pid.is_none()
        && let Some(message) = entry.message.as_deref()
        && let Some((pid, name, uid)) = parse_process_fragment(message)
    {
        entry.pid = Some(pid);
        if entry.process_name.is_empty()
            && let Some(name) = name
        {
            entry.process_name = name;
        }
        if entry.uid.is_none() {
            entry.uid = uid;
        }
    }
    if entry.signal.is_none() && entry.signal_number.is_none()
        && let Some(message) = entry.message.as_deref()
    {
        let (signal, number) = signal_from_message(message);
        entry.signal = signal;
        entry.signal_number = number;
    }
}

/// Parse `coredumpctl info <pid>` output.
///
/// Handles both the standard block (`PID:`, `UID:`, `Signal: 11 (SEGV)`,
/// `Command Line:`, `Executable:`, `Unit:`, `Storage: path (present)`,
/// `Message:` and indented `#N` stack frames) and partial output from older
/// systemd versions. When output contains several PID blocks, only the first
/// one is parsed.
#[must_use]
pub fn parse_coredumpctl_info(input: &str) -> CrashEntry {
    let mut entry = CrashEntry {
        raw_report: Some(input.to_string()),
        source: CrashSource::CoredumpctlInfo,
        ..Default::default()
    };
    let mut seen_pid = false;
    for raw_line in input.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Stack trace") {
            if trimmed != "Stack trace:" {
                entry.stack_trace.push(trimmed.to_string());
            }
            continue;
        }
        if is_stack_frame(trimmed) {
            entry.stack_trace.push(trimmed.to_string());
            continue;
        }
        let Some((key, value)) = split_field(trimmed) else {
            continue;
        };
        let normalized_key = key.to_ascii_lowercase();
        if normalized_key == "pid" {
            if seen_pid {
                break;
            }
            seen_pid = true;
            let (pid, name) = parse_pid_and_name(value);
            entry.pid = pid;
            if let Some(name) = name {
                entry.process_name = name;
            }
            continue;
        }
        match normalized_key.as_str() {
            "uid" => entry.uid = leading_u32(value),
            "gid" => entry.gid = leading_u32(value),
            "signal" => {
                let (signal, number) = parse_signal_field(value);
                entry.signal = signal;
                entry.signal_number = number;
            }
            "timestamp" => entry.timestamp = strip_trailing_parenthetical(value),
            "command line" => entry.command_line = non_empty_trimmed(value),
            "executable" => entry.executable = value.trim().to_string(),
            "unit" => entry.unit = non_empty_trimmed(value),
            "hostname" => entry.hostname = non_empty_trimmed(value),
            "storage" => {
                let (status, path) = split_storage_status(value);
                if let Some(status) = status {
                    entry.core_file = Some(status);
                }
                entry.storage = path;
            }
            "size" => entry.size = non_empty_trimmed(value),
            "message" => entry.message = non_empty_trimmed(value),
            _ => {}
        }
    }
    update_process_names(&mut entry);
    entry
}

fn split_journal_message(line: &str) -> Option<(&str, &str)> {
    let marker = "systemd-coredump[";
    let start = line.find(marker)?;
    let after_open = &line[start + marker.len()..];
    let close = after_open.find("]: ")?;
    let message_start = start + marker.len() + close + 3;
    let prefix = line[..start].trim();
    let message = line.get(message_start..)?.trim();
    Some((prefix, message))
}

fn parse_journal_prefix(prefix: &str) -> (String, Option<String>) {
    let tokens: Vec<&str> = prefix.split_whitespace().collect();
    match tokens.split_last() {
        Some((host, rest)) if !rest.is_empty() => {
            (rest.join(" "), Some((*host).to_string()))
        }
        _ => (prefix.trim().to_string(), None),
    }
}

fn parse_journal_crash(prefix: &str, message: &str) -> Option<CrashEntry> {
    if !message.contains("dumped core")
        && !message.contains("terminated abnormally")
        && !message.contains("coredump")
    {
        return None;
    }
    let (pid, process_name, uid) = parse_process_fragment(message)?;
    let (timestamp, hostname) = parse_journal_prefix(prefix);
    let (signal, signal_number) = signal_from_message(message);
    let process_name = process_name.unwrap_or_default();
    let executable = process_name.clone();
    let desktop_app = desktop_app_for(&executable, &process_name, None);
    Some(CrashEntry {
        pid: Some(pid),
        uid,
        signal,
        signal_number,
        timestamp,
        executable,
        process_name,
        desktop_app,
        hostname,
        message: Some(message.to_string()),
        source: CrashSource::Journal,
        ..Default::default()
    })
}

/// Parse `systemd-coredump` crash lines from `journalctl` output (short, ISO
/// or JSON-unescaped short-iso formats).
///
/// Both classic `Process 1234 (foo) of user 1000 dumped core.` messages and
/// older `... terminated abnormally with signal 11/SEGV, processing...`
/// messages are understood. Stack-trace continuation messages (`#0 ...`) are
/// attached to the preceding crash record.
#[must_use]
pub fn parse_journal(input: &str) -> Vec<CrashEntry> {
    let mut entries: Vec<CrashEntry> = Vec::new();
    for line in input.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            continue;
        }
        let Some((prefix, message)) = split_journal_message(trimmed) else {
            continue;
        };
        if let Some(entry) = parse_journal_crash(prefix, message) {
            entries.push(entry);
            continue;
        }
        let looks_like_trace = message.starts_with('#')
            || message.starts_with("Stack trace")
            || is_stack_frame(message.trim_start());
        if looks_like_trace
            && let Some(last) = entries.last_mut()
        {
            last.stack_trace.push(message.to_string());
        }
    }
    entries
}

fn normalize_report_key(key: &str) -> String {
    key.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch == '_' || ch == '-' || ch == '/' { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse a standalone crash report (including reports exported by this
/// application) into a [`CrashEntry`]. Unknown text is preserved in
/// [`CrashEntry::raw_report`] so the viewer still shows it.
#[must_use]
pub fn parse_report_text(input: &str) -> CrashEntry {
    let mut entry = CrashEntry {
        raw_report: Some(input.to_string()),
        source: CrashSource::StandaloneReport,
        ..Default::default()
    };
    for raw_line in input.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Stack trace") {
            if trimmed != "Stack trace:" {
                entry.stack_trace.push(trimmed.to_string());
            }
            continue;
        }
        if is_stack_frame(trimmed) {
            entry.stack_trace.push(trimmed.to_string());
            continue;
        }
        let Some((key, value)) = split_field(trimmed) else {
            continue;
        };
        let key = normalize_report_key(key);
        match key.as_str() {
            "pid" => entry.pid = leading_u32(value),
            "pid uid" | "pid uids" => {
                let tokens: Vec<&str> = value.split_whitespace().collect();
                if let Some(first) = tokens.first() {
                    entry.pid = leading_u32(first);
                }
                if let Some(second) = tokens.get(1) {
                    entry.uid = leading_u32(second);
                }
            }
            "uid" => entry.uid = leading_u32(value),
            "gid" => entry.gid = leading_u32(value),
            "signal" => {
                let (signal, number) = parse_signal_field(value);
                entry.signal = signal;
                entry.signal_number = number;
            }
            "timestamp" | "date" | "time" => {
                let timestamp = non_empty_trimmed(value).unwrap_or_default();
                if !timestamp.is_empty() {
                    entry.timestamp = timestamp;
                }
            }
            "executable" | "exe" | "binary" | "exec" => {
                if let Some(value) = non_empty_trimmed(value) {
                    entry.executable = value;
                }
            }
            "application" | "app" | "process" | "process name" | "program" => {
                if let Some(value) = non_empty_trimmed(value) {
                    entry.process_name = value;
                }
            }
            "command line" | "command" | "cmdline" | "arguments" => {
                entry.command_line = non_empty_trimmed(value);
            }
            "unit" | "systemd unit" => entry.unit = non_empty_trimmed(value),
            "desktop app" | "desktop application" | "app id" => {
                entry.desktop_app = non_empty_trimmed(value).filter(|value| value != "unknown")
            }
            "core" | "core file" | "core status" | "corefile" => {
                entry.core_file = core_field(value)
            }
            "core storage" | "storage" => {
                let (status, path) = split_storage_status(value);
                if let Some(status) = status {
                    entry.core_file = Some(status);
                }
                entry.storage = path;
            }
            "size" => entry.size = core_field(value),
            "hostname" | "host" => entry.hostname = non_empty_trimmed(value),
            "message" => entry.message = non_empty_trimmed(value),
            _ => {}
        }
    }
    update_process_names(&mut entry);
    entry
}

/// Merge detailed `coredumpctl info` fields onto a list entry, keeping the
/// original values for anything the detail output could not provide.
#[must_use]
pub fn merge_info(base: &CrashEntry, info: &CrashEntry) -> CrashEntry {
    let mut merged = base.clone();
    merged.pid = info.pid.or(base.pid);
    merged.uid = info.uid.or(base.uid);
    merged.gid = info.gid.or(base.gid);
    if info.signal.is_some() {
        merged.signal = info.signal.clone();
    }
    if info.signal_number.is_some() {
        merged.signal_number = info.signal_number;
    }
    if !info.timestamp.is_empty() {
        merged.timestamp = info.timestamp.clone();
    }
    if !info.executable.is_empty() {
        merged.executable = info.executable.clone();
    }
    if !info.process_name.is_empty() {
        merged.process_name = info.process_name.clone();
    }
    if info.core_file.is_some() {
        merged.core_file = info.core_file.clone();
    }
    if info.storage.is_some() {
        merged.storage = info.storage.clone();
    }
    if info.size.is_some() {
        merged.size = info.size.clone();
    }
    if info.unit.is_some() {
        merged.unit = info.unit.clone();
    }
    if info.desktop_app.is_some() {
        merged.desktop_app = info.desktop_app.clone();
    }
    if info.hostname.is_some() {
        merged.hostname = info.hostname.clone();
    }
    if info.command_line.is_some() {
        merged.command_line = info.command_line.clone();
    }
    if info.message.is_some() {
        merged.message = info.message.clone();
    }
    if !info.stack_trace.is_empty() {
        merged.stack_trace = info.stack_trace.clone();
    }
    if let Some(raw) = info.raw_report.as_ref()
        && !raw.trim().is_empty()
    {
        merged.raw_report = Some(raw.clone());
    }
    if base.source != CrashSource::Mock {
        merged.source = CrashSource::CoredumpctlInfo;
    }
    update_process_names(&mut merged);
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_coredumpctl_list_rows_and_ignores_noise() {
        let input = "\
TIME                            PID   UID   GID SIG     COREFILE EXE                  SIZE
Wed 2026-12-16 18:42:11 UTC    4242  1000  1000 SIGSEGV present /usr/bin/delima-files 4.2M
Mon 2026-12-15 09:17:03 UTC    5103  1000  1000 SIGABRT missing /usr/bin/delima-notes -
Tue 2026-12-15 10:00:00 UTC    9999   500   500 11      present /usr/bin/custom      1.0K /var/lib/systemd/coredump/core.custom
malformed line without a crash
";
        let entries = parse_coredumpctl_list(input);
        assert_eq!(entries.len(), 3);
        let first = &entries[0];
        assert_eq!(first.pid, Some(4242));
        assert_eq!(first.uid, Some(1000));
        assert_eq!(first.gid, Some(1000));
        assert_eq!(first.signal.as_deref(), Some("SIGSEGV"));
        assert_eq!(first.signal_number, Some(11));
        assert_eq!(first.timestamp, "Wed 2026-12-16 18:42:11 UTC");
        assert_eq!(first.executable, "/usr/bin/delima-files");
        assert_eq!(first.process_name, "delima-files");
        assert_eq!(first.core_file.as_deref(), Some("present"));
        assert_eq!(first.size.as_deref(), Some("4.2M"));
        assert_eq!(first.desktop_app.as_deref(), Some("io.delima.DelimaFiles"));
        assert_eq!(first.source, CrashSource::CoredumpctlList);

        let second = &entries[1];
        assert_eq!(second.signal.as_deref(), Some("SIGABRT"));
        assert_eq!(second.core_file.as_deref(), Some("missing"));
        assert_eq!(second.size, None);

        let third = &entries[2];
        assert_eq!(third.signal.as_deref(), Some("SIGSEGV"));
        assert_eq!(third.size.as_deref(), Some("1.0K"));
        assert_eq!(
            third.storage.as_deref(),
            Some("/var/lib/systemd/coredump/core.custom")
        );
    }

    #[test]
    fn handles_partial_and_broken_coredumpctl_list_lines() {
        assert!(parse_coredumpctl_list("").is_empty());
        assert!(parse_coredumpctl_list("   \n\t\n").is_empty());
        assert!(parse_coredumpctl_list("garbage 1 2 3 4 5").is_empty());
        let entries = parse_coredumpctl_list("1000 1000 1000 -\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].pid, Some(1000));
        assert_eq!(entries[0].signal, None);
        assert_eq!(entries[0].executable, "");
        // Missing executable/size columns still yields a usable record.
        let entries = parse_coredumpctl_list("Wed 2026-01-01 00:00:00 UTC 7 0 0 SIGSEGV present\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].pid, Some(7));
        assert_eq!(entries[0].executable, "");
        assert_eq!(entries[0].core_file.as_deref(), Some("present"));
        assert_eq!(entries[0].app_name(), "Unknown process");
    }

    #[test]
    fn parses_coredumpctl_info_with_stack_trace() {
        let input = "\
           PID: 4242 (delima-files)
           UID: 1000 (user)
           GID: 1000 (user)
        Signal: 11 (SEGV)
     Timestamp: Wed 2026-12-16 18:42:11 UTC (1 day ago)
  Command Line: /usr/bin/delima-files --new-window /home/user/Documents
    Executable: /usr/bin/delima-files
 Control Group: /user.slice/user-1000.slice/session-2.scope
          Unit: app-gnome-io.delima.DelimaFiles-4242.scope
      Hostname: delima-workstation
       Storage: /var/lib/systemd/coredump/core.delima-files.1000.4242.zst (present)
          Size: 4.2M
       Message: Process 4242 (delima-files) of user 1000 dumped core.

                Stack trace of thread 4242:
                #0  0x00007f9a3c2b1f2e in g_log_structured_array () from /lib/libglib-2.0.so.0
                #1  0x000055d1a2c4e8b3 in refresh_directory () at src/window.rs:1284
";
        let entry = parse_coredumpctl_info(input);
        assert_eq!(entry.pid, Some(4242));
        assert_eq!(entry.uid, Some(1000));
        assert_eq!(entry.gid, Some(1000));
        assert_eq!(entry.process_name, "delima-files");
        assert_eq!(entry.signal.as_deref(), Some("SIGSEGV"));
        assert_eq!(entry.signal_number, Some(11));
        assert_eq!(entry.timestamp, "Wed 2026-12-16 18:42:11 UTC");
        assert_eq!(entry.executable, "/usr/bin/delima-files");
        assert_eq!(
            entry.command_line.as_deref(),
            Some("/usr/bin/delima-files --new-window /home/user/Documents")
        );
        assert_eq!(
            entry.unit.as_deref(),
            Some("app-gnome-io.delima.DelimaFiles-4242.scope")
        );
        assert_eq!(entry.desktop_app.as_deref(), Some("io.delima.DelimaFiles"));
        assert_eq!(entry.hostname.as_deref(), Some("delima-workstation"));
        assert_eq!(entry.core_file.as_deref(), Some("present"));
        assert_eq!(
            entry.storage.as_deref(),
            Some("/var/lib/systemd/coredump/core.delima-files.1000.4242.zst")
        );
        assert_eq!(entry.size.as_deref(), Some("4.2M"));
        assert!(entry.message.as_deref().is_some_and(|m| m.contains("dumped core")));
        assert_eq!(entry.stack_trace.len(), 3);
        assert!(entry.stack_trace[0].starts_with("Stack trace of thread 4242"));
        assert!(entry.stack_trace[1].starts_with("#0"));
        assert!(entry.raw_report.as_deref().is_some_and(|r| r.contains("PID: 4242")));
    }

    #[test]
    fn coredumpctl_info_never_panics_on_partial_or_malformed_fields() {
        for input in [
            "",
            "Signal: 11 (SEGV)\n",
            "PID: not-a-number\nUID:\nSignal: ???\nExecutable:\n",
            "PID: 9 ()\nSignal: 6/ABRT\nStorage: broken (\n",
            "PID: 1 (a)\nPID: 2 (b)\n",
        ] {
            let entry = parse_coredumpctl_info(input);
            let _ = entry.app_name();
            let _ = entry.display_signal();
            let _ = entry.core_status();
        }
        let partial = parse_coredumpctl_info("Signal: 11 (SEGV)\n");
        assert_eq!(partial.signal.as_deref(), Some("SIGSEGV"));
        assert_eq!(partial.pid, None);
        assert_eq!(partial.executable, "");
    }

    #[test]
    fn parses_journal_crash_lines_and_stack_continuations() {
        let input = "\
Dec 14 12:34:56 delima-workstation systemd-coredump[1234]: Process 5678 (delima-notes) of user 1000 dumped core.
Dec 14 12:34:56 delima-workstation systemd-coredump[1234]: Stack trace of thread 5678:
Dec 14 12:34:56 delima-workstation systemd-coredump[1234]: #0  0x00007f00 in crash_here () from /usr/bin/delima-notes
Dec 14 12:34:56 delima-workstation systemd-coredump[1234]: #1  0x00007f10 in main ()
Dec 14 12:34:56 delima-workstation systemd[1]: unrelated service line
2026-12-14T12:35:00+0000 delima-workstation systemd-coredump[42]: Process 6000 (my app) of user 1001 terminated abnormally with signal 11/SEGV, processing...
";
        let entries = parse_journal(input);
        assert_eq!(entries.len(), 2);
        let first = &entries[0];
        assert_eq!(first.pid, Some(5678));
        assert_eq!(first.process_name, "delima-notes");
        assert_eq!(first.uid, Some(1000));
        assert_eq!(first.timestamp, "Dec 14 12:34:56");
        assert_eq!(first.hostname.as_deref(), Some("delima-workstation"));
        assert_eq!(first.source, CrashSource::Journal);
        assert_eq!(first.stack_trace.len(), 3);
        assert!(first.stack_trace[0].starts_with("Stack trace"));
        assert!(first.stack_trace[1].starts_with("#0"));

        let second = &entries[1];
        assert_eq!(second.pid, Some(6000));
        assert_eq!(second.process_name, "my app");
        assert_eq!(second.signal.as_deref(), Some("SIGSEGV"));
        assert_eq!(second.signal_number, Some(11));
        assert_eq!(second.timestamp, "2026-12-14T12:35:00+0000");
    }

    #[test]
    fn parses_standalone_reports_and_keeps_unknown_text() {
        let report = "\
DELIMA Crash Report
Executable: /usr/bin/delima-terminal
Application: delima-terminal
PID: 42
UID: 1000
Signal: SIGABRT (6)
Timestamp: 2026-12-14 21:05:49 UTC
Unit: app-gnome-dev.delima.Terminal-42.scope
Core status: present
Core storage: /var/lib/systemd/coredump/core.terminal.zst
Command Line: delima-terminal --password=hunter2
Stack trace:
#0  0x1 in boom ()
#1  0x2 in main ()
";
        let entry = parse_report_text(report);
        assert_eq!(entry.source, CrashSource::StandaloneReport);
        assert_eq!(entry.pid, Some(42));
        assert_eq!(entry.uid, Some(1000));
        assert_eq!(entry.signal.as_deref(), Some("SIGABRT"));
        assert_eq!(entry.signal_number, Some(6));
        assert_eq!(entry.executable, "/usr/bin/delima-terminal");
        assert_eq!(entry.process_name, "delima-terminal");
        assert_eq!(entry.desktop_app.as_deref(), Some("dev.delima.Terminal"));
        assert_eq!(entry.core_file.as_deref(), Some("present"));
        assert_eq!(
            entry.storage.as_deref(),
            Some("/var/lib/systemd/coredump/core.terminal.zst")
        );
        assert_eq!(entry.stack_trace.len(), 2);

        let unknown = parse_report_text("just some random text\nwithout fields");
        assert_eq!(unknown.source, CrashSource::StandaloneReport);
        assert_eq!(
            unknown.raw_report.as_deref(),
            Some("just some random text\nwithout fields")
        );
        assert_eq!(unknown.app_name(), "Unknown process");
    }

    #[test]
    fn merges_partial_info_without_losing_list_fields() {
        let base = CrashEntry {
            pid: Some(10),
            uid: Some(1000),
            signal: Some("SIGSEGV".into()),
            timestamp: "old".into(),
            executable: "/usr/bin/foo".into(),
            process_name: "foo".into(),
            source: CrashSource::CoredumpctlList,
            ..Default::default()
        };
        let info = parse_coredumpctl_info("Executable: /usr/bin/foo\nStack trace:\n#0  0x1 in bar ()\n");
        let merged = merge_info(&base, &info);
        assert_eq!(merged.pid, Some(10));
        assert_eq!(merged.signal.as_deref(), Some("SIGSEGV"));
        assert_eq!(merged.timestamp, "old");
        assert_eq!(merged.stack_trace, vec!["#0  0x1 in bar ()"]);
        assert_eq!(merged.source, CrashSource::CoredumpctlInfo);
    }
}
