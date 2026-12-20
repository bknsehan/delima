//! Crash discovery: mock records, query filtering, report files, and
//! host-side `coredumpctl` / `journalctl` collection.
//!
//! Host probes never run on the GTK main thread; callers use
//! [`spawn_blocking`] and receive the result back on the GLib main context.
//! Mock runs (see [`delima_system::mock`]) never execute host commands.

use std::path::Path;
use std::process::Command;

use crate::model::{CrashEntry, CrashSource, basename};
use crate::parser::{
    merge_info, parse_coredumpctl_info, parse_coredumpctl_list, parse_journal, parse_report_text,
};

/// Filter criteria shared by CLI selection and refresh.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrashQuery {
    /// Match only this PID.
    pub pid: Option<u32>,
    /// Match only units containing this string (case-insensitive).
    pub unit: Option<String>,
    /// Match only this executable path or process name.
    pub exe: Option<String>,
}

impl CrashQuery {
    /// Whether no filter is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pid.is_none() && self.unit.is_none() && self.exe.is_none()
    }

    /// Whether `entry` satisfies every configured criterion.
    #[must_use]
    pub fn matches(&self, entry: &CrashEntry) -> bool {
        if let Some(pid) = self.pid
            && entry.pid != Some(pid)
        {
            return false;
        }
        if let Some(unit) = self.unit.as_deref()
            && !unit.trim().is_empty()
        {
            let needle = unit.trim().to_ascii_lowercase();
            let matched = entry
                .unit
                .as_deref()
                .is_some_and(|value| value.to_ascii_lowercase().contains(&needle));
            if !matched {
                return false;
            }
        }
        if let Some(exe) = self.exe.as_deref()
            && !exe.trim().is_empty()
        {
            let needle = exe.trim();
            let needle_lower = needle.to_ascii_lowercase();
            let entry_exe = entry.executable.trim();
            let matched = entry_exe == needle
                || entry_exe.eq_ignore_ascii_case(needle)
                || basename(entry_exe) == needle
                || basename(entry_exe).eq_ignore_ascii_case(needle)
                || entry.process_name.trim() == needle
                || entry.process_name.trim().eq_ignore_ascii_case(needle)
                || (!needle.contains('/')
                    && entry_exe
                        .to_ascii_lowercase()
                        .ends_with(&format!("/{}", needle_lower)));
            if !matched {
                return false;
            }
        }
        true
    }
}

/// Filter a list of crash entries by `query`.
#[must_use]
pub fn filter_query(entries: Vec<CrashEntry>, query: &CrashQuery) -> Vec<CrashEntry> {
    if query.is_empty() {
        return entries;
    }
    entries
        .into_iter()
        .filter(|entry| query.matches(entry))
        .collect()
}

/// Case-insensitive sidebar search across app name, executable, PID, signal,
/// unit, desktop ID, timestamp and source.
#[must_use]
pub fn filter_entries(entries: &[CrashEntry], needle: &str) -> Vec<CrashEntry> {
    let needle = needle.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|entry| {
            let pid = entry.pid.map(|pid| pid.to_string()).unwrap_or_default();
            let haystacks = [
                entry.app_name(),
                entry.executable.clone(),
                entry.process_name.clone(),
                entry.signal_label(),
                entry.timestamp.clone(),
                pid,
                entry.unit.clone().unwrap_or_default(),
                entry.desktop_app.clone().unwrap_or_default(),
                entry.source.label().to_string(),
                entry.message.clone().unwrap_or_default(),
            ];
            haystacks
                .iter()
                .any(|value| value.to_ascii_lowercase().contains(&needle))
        })
        .cloned()
        .collect()
}

fn mock_raw(entry: &CrashEntry, signal_text: &str) -> String {
    let mut raw = String::new();
    let pid = entry.pid.unwrap_or(0);
    let uid = entry.uid.unwrap_or(0);
    raw.push_str(&format!(
        "           PID: {pid} ({})\n",
        entry.process_name
    ));
    raw.push_str(&format!("           UID: {uid} (user)\n"));
    raw.push_str(&format!("           GID: {uid} (user)\n"));
    raw.push_str(&format!("        Signal: {signal_text}\n"));
    raw.push_str(&format!("     Timestamp: {} (recent)\n", entry.timestamp));
    if let Some(command_line) = entry.command_line.as_deref() {
        raw.push_str(&format!("  Command Line: {command_line}\n"));
    }
    raw.push_str(&format!("    Executable: {}\n", entry.executable));
    if let Some(unit) = entry.unit.as_deref() {
        raw.push_str(&format!("          Unit: {unit}\n"));
    }
    raw.push_str(&format!(
        "      Hostname: {}\n",
        entry.hostname.as_deref().unwrap_or("delima-workstation")
    ));
    if let Some(storage) = entry.storage.as_deref() {
        let status = entry.core_file.as_deref().unwrap_or("present");
        raw.push_str(&format!("       Storage: {storage} ({status})\n"));
    }
    if let Some(size) = entry.size.as_deref() {
        raw.push_str(&format!("          Size: {size}\n"));
    }
    if let Some(message) = entry.message.as_deref() {
        raw.push_str(&format!("       Message: {message}\n"));
    }
    if !entry.stack_trace.is_empty() {
        raw.push_str("\n                Stack trace of thread:\n");
        for frame in &entry.stack_trace {
            raw.push_str("                ");
            raw.push_str(frame);
            raw.push('\n');
        }
    }
    raw
}

fn mock_entry(
    pid: u32,
    signal: &str,
    signal_number: u32,
    signal_text: &str,
    timestamp: &str,
    executable: &str,
    process_name: &str,
    unit: &str,
    desktop_app: &str,
    core_file: Option<&str>,
    storage: Option<&str>,
    size: Option<&str>,
    command_line: &str,
    message: &str,
    stack_trace: &[&str],
) -> CrashEntry {
    let mut entry = CrashEntry {
        pid: Some(pid),
        uid: Some(1000),
        gid: Some(1000),
        signal: Some(signal.to_string()),
        signal_number: Some(signal_number),
        timestamp: timestamp.to_string(),
        executable: executable.to_string(),
        process_name: process_name.to_string(),
        core_file: core_file.map(str::to_string),
        storage: storage.map(str::to_string),
        size: size.map(str::to_string),
        unit: Some(unit.to_string()),
        desktop_app: Some(desktop_app.to_string()),
        hostname: Some("delima-workstation".to_string()),
        command_line: Some(command_line.to_string()),
        message: Some(message.to_string()),
        stack_trace: stack_trace.iter().map(|frame| (*frame).to_string()).collect(),
        raw_report: None,
        source: CrashSource::Mock,
    };
    entry.raw_report = Some(mock_raw(&entry, signal_text));
    entry
}

/// Deterministic realistic crash samples used whenever
/// [`delima_system::mock`] is `true`; no host `coredumpctl` or journal is read.
#[must_use]
pub fn mock_crashes() -> Vec<CrashEntry> {
    vec![
        mock_entry(
            4242,
            "SIGSEGV",
            11,
            "11 (SEGV)",
            "Tue 2026-12-16 18:42:11 UTC",
            "/usr/bin/delima-files",
            "delima-files",
            "app-gnome-io.delima.DelimaFiles-4242.scope",
            "io.delima.DelimaFiles",
            Some("present"),
            Some("/var/lib/systemd/coredump/core.delima-files.1000.4242.zst"),
            Some("4.2M"),
            "/usr/bin/delima-files --new-window /home/user/Documents",
            "Process 4242 (delima-files) of user 1000 dumped core.",
            &[
                "#0  0x00007f9a3c2b1f2e in g_log_structured_array () from /lib/x86_64-linux-gnu/libglib-2.0.so.0",
                "#1  0x000055d1a2c4e8b3 in delima_files::window::refresh_directory () at src/window.rs:1284",
                "#2  0x000055d1a2c3a19c in delima_files::app::activate () at src/app.rs:212",
            ],
        ),
        mock_entry(
            5103,
            "SIGABRT",
            6,
            "6 (ABRT)",
            "Mon 2026-12-15 09:17:03 UTC",
            "/usr/bin/delima-notes",
            "delima-notes",
            "app-gnome-io.delima.DelimaNotes-5103.scope",
            "io.delima.DelimaNotes",
            Some("present"),
            Some("/var/lib/systemd/coredump/core.delima-notes.1000.5103.zst"),
            Some("2.8M"),
            "/usr/bin/delima-notes /home/user/notes/todo.md",
            "Process 5103 (delima-notes) of user 1000 dumped core.",
            &[
                "#0  0x00007f2b7c1d7d3c in g_assertion_message_expr () from /lib/x86_64-linux-gnu/libglib-2.0.so.0",
                "#1  0x0000558e11f4a2c0 in delima_notes::storage::autosave () at src/storage.rs:412",
                "#2  0x0000558e11f3c914 in delima_notes::ui::window::flush_draft () at src/window.rs:980",
            ],
        ),
        mock_entry(
            7331,
            "SIGBUS",
            7,
            "7 (BUS)",
            "Sun 2026-12-14 21:05:49 UTC",
            "/usr/bin/delima-system-monitor",
            "delima-system-monitor",
            "app-gnome-io.delima.DelimaSystemMonitor-7331.scope",
            "io.delima.DelimaSystemMonitor",
            None,
            None,
            None,
            "/usr/bin/delima-system-monitor",
            "Process 7331 (delima-system-monitor) of user 1000 dumped core.",
            &[
                "#0  0x000055c0aa31b8f4 in delima_system_monitor::procfs::read_stat () at src/procfs.rs:204",
                "#1  0x000055c0aa319a10 in delima_system_monitor::ui::sample_cpu () at src/ui/mod.rs:154",
            ],
        ),
    ]
}

/// Mock entries filtered by `query`.
#[must_use]
pub fn mock_entries(query: &CrashQuery) -> Vec<CrashEntry> {
    filter_query(mock_crashes(), query)
}

/// Return a detailed mock entry for `pid` when it exists.
#[must_use]
pub fn mock_detail_for(pid: u32) -> Option<CrashEntry> {
    mock_crashes().into_iter().find(|entry| entry.pid == Some(pid))
}

/// Load and parse a standalone report file. Invalid UTF-8 is decoded lossily
/// instead of aborting, so binary/truncated files still open in the viewer.
pub fn load_report_file(path: &Path) -> Result<CrashEntry, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut entry = parse_report_text(&text);
    entry.raw_report = Some(text);
    Ok(entry)
}

/// Command line arguments used to list crashes on a real host.
#[must_use]
pub fn coredumpctl_list_args() -> Vec<String> {
    vec![
        "list".to_string(),
        "--no-pager".to_string(),
        "--no-legend".to_string(),
    ]
}

/// Command line arguments used to fetch details for one PID.
#[must_use]
pub fn coredumpctl_info_args(pid: u32) -> Vec<String> {
    vec![
        "info".to_string(),
        pid.to_string(),
        "--no-pager".to_string(),
    ]
}

/// Command line arguments used for the journal fallback discovery.
#[must_use]
pub fn journalctl_args() -> Vec<String> {
    vec![
        "-b".to_string(),
        "--no-pager".to_string(),
        "--no-legend".to_string(),
        "-o".to_string(),
        "short-iso".to_string(),
        "-t".to_string(),
        "systemd-coredump".to_string(),
        "-n".to_string(),
        "200".to_string(),
    ]
}

fn run_command(program: &str, args: &[String]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("{program}: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("command failed");
        return Err(format!("{program}: {detail}"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Collect crashes from the real host using `coredumpctl list` with a bounded
/// `journalctl` fallback. Blocking; run off the GTK main thread.
pub fn collect_host(query: &CrashQuery) -> Result<Vec<CrashEntry>, String> {
    let mut errors: Vec<String> = Vec::new();
    let mut had_success = false;
    match run_command("coredumpctl", &coredumpctl_list_args()) {
        Ok(stdout) => {
            had_success = true;
            let entries = parse_coredumpctl_list(&stdout);
            if !entries.is_empty() {
                return Ok(filter_query(entries, query));
            }
        }
        Err(error) => errors.push(error),
    }
    match run_command("journalctl", &journalctl_args()) {
        Ok(stdout) => {
            had_success = true;
            let entries = parse_journal(&stdout);
            if !entries.is_empty() {
                return Ok(filter_query(entries, query));
            }
        }
        Err(error) => errors.push(error),
    }
    if had_success {
        Ok(Vec::new())
    } else if errors.is_empty() {
        Err("neither coredumpctl nor journalctl produced crash records".to_string())
    } else {
        Err(errors.join("; "))
    }
}

/// Collect crashes, honoring [`delima_system::mock`]. Blocking.
pub fn collect_crashes_blocking(query: &CrashQuery) -> Result<Vec<CrashEntry>, String> {
    if delima_system::mock() {
        Ok(mock_entries(query))
    } else {
        collect_host(query)
    }
}

/// Fetch `coredumpctl info <pid>` for a list record, merging missing fields.
/// Mock and standalone entries return immediately without touching the host.
pub fn fetch_info_blocking(entry: &CrashEntry) -> Result<CrashEntry, String> {
    if entry.source == CrashSource::Mock || entry.source == CrashSource::StandaloneReport {
        return Ok(entry.clone());
    }
    if delima_system::mock() {
        if let Some(pid) = entry.pid
            && let Some(detail) = mock_detail_for(pid)
        {
            return Ok(detail);
        }
        return Ok(entry.clone());
    }
    let Some(pid) = entry.pid else {
        return Ok(entry.clone());
    };
    let stdout = run_command("coredumpctl", &coredumpctl_info_args(pid))?;
    let info = parse_coredumpctl_info(&stdout);
    Ok(merge_info(entry, &info))
}

/// Run `job` on a background thread and deliver its result back on the GTK
/// main thread through a channel polled by a short GLib timeout.
///
/// Unlike `glib::MainContext::invoke`, the completion callback is not required
/// to be `Send`, so it may safely upgrade an `Rc` to the window.
pub fn spawn_blocking_local<T, F, D>(job: F, done: D)
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
    D: FnOnce(T) + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(job());
    });
    let mut done = Some(done);
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(20), move || {
        match receiver.try_recv() {
            Ok(value) => {
                if let Some(done) = done.take() {
                    done(value);
                }
                gtk::glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => gtk::glib::ControlFlow::Continue,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                done.take();
                gtk::glib::ControlFlow::Break
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn mock_entries_are_realistic_and_filterable() {
        let entries = mock_crashes();
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|entry| entry.pid.is_some()));
        assert!(entries.iter().any(|entry| entry.signal_label() == "SIGSEGV"));
        assert!(entries.iter().any(|entry| entry.signal_label() == "SIGABRT"));
        assert!(
            entries
                .iter()
                .any(|entry| entry.desktop_app.as_deref() == Some("io.delima.DelimaFiles"))
        );
        assert!(entries.iter().all(|entry| !entry.stack_trace.is_empty()));

        let by_pid = mock_entries(&CrashQuery {
            pid: Some(5103),
            ..Default::default()
        });
        assert_eq!(by_pid.len(), 1);
        assert_eq!(by_pid[0].app_name(), "delima-notes");

        let by_unit = mock_entries(&CrashQuery {
            unit: Some("DelimaFiles".to_string()),
            ..Default::default()
        });
        assert_eq!(by_unit.len(), 1);
        assert_eq!(by_unit[0].pid, Some(4242));

        let by_exe = mock_entries(&CrashQuery {
            exe: Some("delima-system-monitor".to_string()),
            ..Default::default()
        });
        assert_eq!(by_exe.len(), 1);
        assert_eq!(by_exe[0].pid, Some(7331));

        let by_path = mock_entries(&CrashQuery {
            exe: Some("/usr/bin/delima-notes".to_string()),
            ..Default::default()
        });
        assert_eq!(by_path.len(), 1);
    }

    #[test]
    fn query_filter_matches_partial_paths_and_rejects_mismatches() {
        let query = CrashQuery {
            exe: Some("foo".to_string()),
            ..Default::default()
        };
        let entry = CrashEntry {
            executable: "/usr/libexec/foo".to_string(),
            process_name: "foo".to_string(),
            ..Default::default()
        };
        assert!(query.matches(&entry));
        let other = CrashEntry {
            executable: "/usr/bin/bar".to_string(),
            process_name: "bar".to_string(),
            ..Default::default()
        };
        assert!(!query.matches(&other));
    }

    #[test]
    fn sidebar_filter_matches_app_signal_pid_and_unit() {
        let entries = mock_crashes();
        assert_eq!(filter_entries(&entries, "notes").len(), 1);
        assert_eq!(filter_entries(&entries, "SIGABRT").len(), 1);
        assert_eq!(filter_entries(&entries, "4242").len(), 1);
        assert_eq!(filter_entries(&entries, "SystemMonitor").len(), 1);
        assert_eq!(filter_entries(&entries, "").len(), 3);
        assert!(filter_entries(&entries, "definitely-absent").is_empty());
    }

    #[test]
    fn loads_standalone_report_file_and_reports_missing_file() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path: PathBuf = std::env::temp_dir().join(format!(
            "delima-crash-report-test-{}-{unique}.txt",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "Executable: /usr/bin/delima-files\nSignal: 11 (SEGV)\nPID: 99\nStack trace:\n#0  0x1 in boom ()\n",
        )
        .unwrap();
        let entry = load_report_file(&path).expect("report loads");
        assert_eq!(entry.pid, Some(99));
        assert_eq!(entry.signal.as_deref(), Some("SIGSEGV"));
        assert_eq!(entry.executable, "/usr/bin/delima-files");
        assert_eq!(entry.source, CrashSource::StandaloneReport);
        assert!(entry.raw_report.as_deref().is_some_and(|text| text.contains("#0")));
        let _ = std::fs::remove_file(&path);

        let missing = load_report_file(Path::new("/nonexistent/delima-report.txt"));
        assert!(missing.is_err());
    }

    #[test]
    fn command_builders_include_required_flags() {
        assert_eq!(
            coredumpctl_list_args(),
            vec!["list", "--no-pager", "--no-legend"]
        );
        assert_eq!(coredumpctl_info_args(4242), vec!["info", "4242", "--no-pager"]);
        let journal = journalctl_args();
        assert!(journal.contains(&"systemd-coredump".to_string()));
        assert!(journal.contains(&"--no-pager".to_string()));
    }

    #[test]
    fn mock_detail_returns_matching_or_original_entry() {
        let entries = mock_crashes();
        let first = &entries[0];
        let detail = fetch_info_blocking(first).expect("mock detail");
        assert_eq!(detail.pid, Some(4242));
        assert!(detail.stack_trace.len() >= 2);
        assert!(mock_detail_for(99999).is_none());
    }
}
