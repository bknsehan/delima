//! Crash report formatting, sanitization and secret redaction.
//!
//! Report export is local-only. Formatting applies two safety passes:
//! - [`sanitize_text`] removes ANSI escape sequences and control characters that
//!   could corrupt a terminal or the GTK text view.
//! - [`redact_sensitive`] masks common credential patterns (`--password=...`,
//!   `--token ...`, `Authorization: Bearer ...`, ...) before command lines or
//!   raw crash metadata leave the process.

use crate::model::CrashEntry;

/// Metadata included at the top of every exported report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportContext {
    /// Local generation timestamp.
    pub generated_at: String,
    /// Operating system description (`PRETTY_NAME` from `/etc/os-release`).
    pub os_name: String,
    /// DELIMA application version.
    pub delima_version: String,
    /// Host name.
    pub hostname: String,
}

impl Default for ReportContext {
    fn default() -> Self {
        Self {
            generated_at: "unknown".to_string(),
            os_name: "Linux".to_string(),
            delima_version: env!("CARGO_PKG_VERSION").to_string(),
            hostname: "unknown".to_string(),
        }
    }
}

impl ReportContext {
    /// Collect OS, version, hostname and local time from the current host.
    #[must_use]
    pub fn detect() -> Self {
        let os_name = read_os_release().unwrap_or_else(|| {
            format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH)
        });
        let hostname = read_hostname().unwrap_or_else(|| "unknown".to_string());
        let generated_at = gtk::glib::DateTime::now_local()
            .ok()
            .and_then(|date_time| date_time.format("%Y-%m-%d %H:%M:%S %Z").ok())
            .map(|text| text.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        Self {
            generated_at,
            os_name,
            delima_version: env!("CARGO_PKG_VERSION").to_string(),
            hostname,
        }
    }
}

fn read_os_release() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .ok()?;
    parse_os_release(&text)
}

/// Extract `PRETTY_NAME` (falling back to `NAME`) from `os-release` content.
#[must_use]
pub fn parse_os_release(text: &str) -> Option<String> {
    let mut name = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_string();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "PRETTY_NAME" => return Some(value),
            "NAME" => name = Some(value),
            _ => {}
        }
    }
    name
}

fn read_hostname() -> Option<String> {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .and_then(|text| {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
}

/// Strip ANSI escape sequences and control characters while preserving line
/// structure and tabs. Safe for arbitrary UTF-8, including partial output.
#[must_use]
pub fn sanitize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => {
                    // CSI sequence: parameter/intermediate bytes then final byte.
                    while let Some(next) = chars.next() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC sequence: terminated by BEL or ST (ESC \\).
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' {
                            if let Some(&'\\') = chars.peek() {
                                chars.next();
                                break;
                            }
                        }
                    }
                }
                Some(_) | None => {}
            },
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(ch),
            control if control.is_control() => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn is_secret_key(key: &str) -> bool {
    let key = key
        .trim()
        .trim_matches(|ch| ch == '"' || ch == '\'')
        .trim_start_matches('-')
        .trim_end_matches(':')
        .to_ascii_lowercase();
    let compact: String = key.chars().filter(char::is_ascii_alphanumeric).collect();
    if compact.is_empty() {
        return false;
    }
    matches!(
        compact.as_str(),
        "password"
            | "passwd"
            | "passphrase"
            | "secret"
            | "clientsecret"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "apikey"
            | "apitoken"
            | "credential"
            | "credentials"
            | "authorization"
            | "proxyauthorization"
            | "cookie"
            | "sessionid"
    ) || compact.ends_with("password")
        || compact.ends_with("secret")
        || compact.ends_with("token")
        || compact.ends_with("apikey")
}

struct Word {
    leading: String,
    text: String,
}

fn tokenize_words(line: &str) -> (Vec<Word>, String) {
    let mut words = Vec::new();
    let mut leading = String::new();
    let mut word = String::new();
    for ch in line.chars() {
        if ch.is_whitespace() {
            if !word.is_empty() {
                words.push(Word {
                    leading: std::mem::take(&mut leading),
                    text: std::mem::take(&mut word),
                });
            }
            leading.push(ch);
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        words.push(Word {
            leading: std::mem::take(&mut leading),
            text: word,
        });
    }
    (words, leading)
}

fn is_quote(ch: char) -> bool {
    ch == '"' || ch == '\''
}

fn leading_quotes(text: &str) -> String {
    text.chars().take_while(|ch| is_quote(*ch)).collect()
}

fn trailing_quotes(text: &str) -> String {
    let reversed: Vec<char> = text
        .chars()
        .rev()
        .take_while(|ch| is_quote(*ch))
        .collect();
    reversed.into_iter().rev().collect()
}

fn mask_value(value: &str, out: &mut String, swallow: &mut Option<char>) {
    let lead = leading_quotes(value);
    let after_lead = &value[lead.len()..];
    let trail = trailing_quotes(after_lead);
    out.push_str(&lead);
    out.push_str("[REDACTED]");
    if lead.is_empty() {
        out.push_str(&trail);
    } else if trail.is_empty() {
        *swallow = lead.chars().next();
    } else {
        out.push_str(&trail);
    }
}

fn redact_line(line: &str) -> String {
    let (words, trailing) = tokenize_words(line);
    let mut out = String::with_capacity(line.len());
    let mut redact_next = false;
    let mut auth_scheme_next = false;
    let mut swallow_until: Option<char> = None;
    for word in words {
        if let Some(quote) = swallow_until {
            if word.text.ends_with(quote) {
                out.push(quote);
                swallow_until = None;
            }
            continue;
        }
        out.push_str(&word.leading);
        if redact_next {
            redact_next = false;
            auth_scheme_next = false;
            // A following option is not a value; keep it visible and let the
            // loop inspect it normally.
            if word.text.starts_with('-') {
                out.push_str(&word.text);
            } else {
                mask_value(&word.text, &mut out, &mut swallow_until);
            }
            continue;
        }
        let text = word.text.as_str();
        if auth_scheme_next {
            auth_scheme_next = false;
            out.push_str(text);
            redact_next = true;
            continue;
        }
        if let Some((key, value)) = text.split_once('=') {
            if is_secret_key(key) {
                out.push_str(key);
                out.push('=');
                if value.is_empty() {
                    redact_next = true;
                } else {
                    mask_value(value, &mut out, &mut swallow_until);
                }
                continue;
            }
        }
        if text.eq_ignore_ascii_case("bearer") {
            out.push_str(text);
            redact_next = true;
            continue;
        }
        let auth_header = text
            .trim_matches(is_quote)
            .trim_end_matches(':')
            .to_ascii_lowercase();
        if auth_header == "authorization" || auth_header == "proxy-authorization" {
            out.push_str(text);
            auth_scheme_next = true;
            continue;
        }
        if is_secret_key(text) {
            out.push_str(text);
            redact_next = true;
            continue;
        }
        out.push_str(text);
    }
    out.push_str(&trailing);
    out
}

/// Mask credential-looking values in a command line, message or raw report.
///
/// Whitespace and line layout are preserved; only the secret value is replaced
/// with `[REDACTED]`. The function is deliberately conservative and never
/// panics on odd quoting.
#[must_use]
pub fn redact_sensitive(input: &str) -> String {
    input
        .split('\n')
        .map(redact_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn value_or_unknown(value: Option<&str>) -> &str {
    match value {
        Some(value) if !value.trim().is_empty() => value.trim(),
        _ => "unknown",
    }
}

fn format_signal_line(entry: &CrashEntry) -> String {
    match (entry.signal.as_deref(), entry.signal_number) {
        (Some(signal), Some(number)) if !signal.trim().is_empty() => {
            format!("{} ({number})", signal.trim())
        }
        (Some(signal), None) if !signal.trim().is_empty() => signal.trim().to_string(),
        (_, Some(number)) => match crate::model::signal_name_for_number(number) {
            Some(name) => format!("{name} ({number})"),
            None => format!("signal {number}"),
        },
        _ => "unknown".to_string(),
    }
}

/// Render the complete technical crash report for one entry.
///
/// Partial entries are fully supported: every missing field becomes
/// `unknown` / `(no stack trace captured)` instead of failing.
#[must_use]
pub fn format_report(entry: &CrashEntry, context: &ReportContext) -> String {
    let mut out = String::new();
    out.push_str("DELIMA Crash Report\n");
    out.push_str("===================\n");
    out.push_str(&format!(
        "Generated: {}\n",
        sanitize_text(&context.generated_at)
    ));
    out.push_str(&format!(
        "DELIMA: {}\n",
        sanitize_text(&context.delima_version)
    ));
    out.push_str(&format!("OS: {}\n", sanitize_text(&context.os_name)));
    out.push_str(&format!("Host: {}\n", sanitize_text(&context.hostname)));
    out.push_str(
        "Privacy: Local diagnostic only — reports are never uploaded automatically.\n\n",
    );

    out.push_str("== Crash Summary ==\n");
    out.push_str(&format!("Application: {}\n", sanitize_text(&entry.app_name())));
    out.push_str(&format!(
        "Executable: {}\n",
        sanitize_text(value_or_unknown(Some(&entry.executable)))
    ));
    out.push_str(&format!(
        "Desktop App: {}\n",
        sanitize_text(value_or_unknown(entry.desktop_app.as_deref()))
    ));
    out.push_str(&format!(
        "Unit: {}\n",
        sanitize_text(value_or_unknown(entry.unit.as_deref()))
    ));
    out.push_str(&format!(
        "PID: {}\n",
        entry
            .pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    ));
    out.push_str(&format!(
        "UID: {}\n",
        entry
            .uid
            .map(|uid| uid.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    ));
    out.push_str(&format!(
        "GID: {}\n",
        entry
            .gid
            .map(|gid| gid.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    ));
    out.push_str(&format!("Signal: {}\n", format_signal_line(entry)));
    out.push_str(&format!(
        "Timestamp: {}\n",
        sanitize_text(value_or_unknown(Some(&entry.timestamp)))
    ));
    out.push_str(&format!(
        "Process: {}\n",
        sanitize_text(&entry.process_name_or_unknown())
    ));
    out.push_str(&format!(
        "Core status: {}\n",
        sanitize_text(value_or_unknown(entry.core_file.as_deref()))
    ));
    out.push_str(&format!(
        "Core storage: {}\n",
        sanitize_text(value_or_unknown(entry.storage.as_deref()))
    ));
    out.push_str(&format!(
        "Size: {}\n",
        sanitize_text(value_or_unknown(entry.size.as_deref()))
    ));
    out.push_str(&format!(
        "Hostname: {}\n",
        sanitize_text(value_or_unknown(entry.hostname.as_deref()))
    ));
    out.push_str(&format!("Source: {}\n\n", entry.source.label()));

    if let Some(command_line) = entry.command_line.as_deref()
        && !command_line.trim().is_empty()
    {
        out.push_str("== Command Line ==\n");
        out.push_str(&redact_sensitive(&sanitize_text(command_line)));
        out.push_str("\n\n");
    }

    if let Some(message) = entry.message.as_deref()
        && !message.trim().is_empty()
    {
        out.push_str("== Message ==\n");
        out.push_str(&redact_sensitive(&sanitize_text(message)));
        out.push_str("\n\n");
    }

    out.push_str("== Stack Trace ==\n");
    if entry.stack_trace.is_empty() {
        out.push_str("(no stack trace captured)\n");
    } else {
        for frame in &entry.stack_trace {
            out.push_str(&sanitize_text(frame));
            out.push('\n');
        }
    }
    out.push('\n');

    if let Some(raw) = entry.raw_report.as_deref()
        && !raw.trim().is_empty()
    {
        out.push_str("== Raw Report ==\n");
        out.push_str(&redact_sensitive(&sanitize_text(raw)));
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }

    out
}

impl CrashEntry {
    fn process_name_or_unknown(&self) -> String {
        if self.process_name.trim().is_empty() {
            "unknown".to_string()
        } else {
            self.process_name.trim().to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CrashSource;

    fn sample_entry() -> CrashEntry {
        CrashEntry {
            pid: Some(4242),
            uid: Some(1000),
            gid: Some(1000),
            signal: Some("SIGSEGV".to_string()),
            signal_number: Some(11),
            timestamp: "Wed 2026-12-16 18:42:11 UTC".to_string(),
            executable: "/usr/bin/delima-files".to_string(),
            process_name: "delima-files".to_string(),
            core_file: Some("present".to_string()),
            storage: Some("/var/lib/systemd/coredump/core.files.zst".to_string()),
            size: Some("4.2M".to_string()),
            unit: Some("app-gnome-io.delima.DelimaFiles-4242.scope".to_string()),
            desktop_app: Some("io.delima.DelimaFiles".to_string()),
            hostname: Some("delima-workstation".to_string()),
            command_line: Some(
                "/usr/bin/delima-files --password=hunter2 --token abc123 /home/user".to_string(),
            ),
            message: Some("Process 4242 (delima-files) of user 1000 dumped core.".to_string()),
            stack_trace: vec![
                "#0  0x00007f9a3c2b1f2e in g_log_structured_array ()".to_string(),
                "#1  0x000055d1a2c4e8b3 in refresh_directory ()".to_string(),
            ],
            raw_report: Some("       Storage: /var/lib/systemd/coredump/core.files.zst (present)\n\0bad".to_string()),
            source: CrashSource::Mock,
        }
    }

    fn context() -> ReportContext {
        ReportContext {
            generated_at: "2026-12-18 12:00:00 UTC".to_string(),
            os_name: "DELIMA Linux".to_string(),
            delima_version: "1.0.0".to_string(),
            hostname: "delima-workstation".to_string(),
        }
    }

    #[test]
    fn formats_complete_report_with_context_and_trace() {
        let report = format_report(&sample_entry(), &context());
        assert!(report.starts_with("DELIMA Crash Report\n"));
        assert!(report.contains("DELIMA: 1.0.0"));
        assert!(report.contains("OS: DELIMA Linux"));
        assert!(report.contains("Host: delima-workstation"));
        assert!(report.contains("Executable: /usr/bin/delima-files"));
        assert!(report.contains("Signal: SIGSEGV (11)"));
        assert!(report.contains("Unit: app-gnome-io.delima.DelimaFiles-4242.scope"));
        assert!(report.contains("Desktop App: io.delima.DelimaFiles"));
        assert!(report.contains("Core status: present"));
        assert!(report.contains("#1  0x000055d1a2c4e8b3 in refresh_directory ()"));
        assert!(report.contains("never uploaded automatically"));
        assert!(!report.contains("hunter2"));
        assert!(!report.contains("abc123"));
        assert!(report.contains("[REDACTED]"));
        assert!(!report.contains('\0'));
    }

    #[test]
    fn formats_partial_and_empty_entries_without_panicking() {
        let entry = CrashEntry::default();
        let report = format_report(&entry, &ReportContext::default());
        assert!(report.contains("Executable: unknown"));
        assert!(report.contains("Signal: unknown"));
        assert!(report.contains("(no stack trace captured)"));
        assert!(report.contains("Application: Unknown process"));

        let partial = CrashEntry {
            signal_number: Some(6),
            timestamp: "2026-01-01".to_string(),
            ..Default::default()
        };
        let report = format_report(&partial, &context());
        assert!(report.contains("Signal: SIGABRT (6)"));
        assert!(report.contains("Timestamp: 2026-01-01"));
    }

    #[test]
    fn redacts_common_secret_patterns_and_keeps_ordinary_text() {
        assert_eq!(
            redact_sensitive("app --password=hunter2 --verbose /tmp/file"),
            "app --password=[REDACTED] --verbose /tmp/file"
        );
        assert_eq!(
            redact_sensitive("app --token abc123 --user alice"),
            "app --token [REDACTED] --user alice"
        );
        assert_eq!(
            redact_sensitive("curl -H \"Authorization: Bearer sk-secret-123\" https://x"),
            "curl -H \"Authorization: Bearer [REDACTED]\" https://x"
        );
        assert_eq!(
            redact_sensitive("api_key=topsecret retry=3"),
            "api_key=[REDACTED] retry=3"
        );
        assert_eq!(
            redact_sensitive("run --api-key \"two words\" ok"),
            "run --api-key \"[REDACTED]\" ok"
        );
        assert_eq!(
            redact_sensitive("echo token=not-a-secret"),
            "echo token=[REDACTED]"
        );
        assert_eq!(
            redact_sensitive("process --normal flag 123"),
            "process --normal flag 123"
        );
        assert!(redact_sensitive("mixed unicode ✓ password=s3cr3t").contains("[REDACTED]"));
        assert!(!redact_sensitive("mixed unicode ✓ password=s3cr3t").contains("s3cr3t"));
    }

    #[test]
    fn sanitizes_ansi_and_control_characters() {
        assert_eq!(sanitize_text("ok\n\tline"), "ok\n\tline");
        assert_eq!(sanitize_text("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(sanitize_text("a\r\nb\rc"), "a\nb\nc");
        assert_eq!(sanitize_text("bell\u{0007}text"), "bell text");
        assert_eq!(sanitize_text("\x1b]0;title\u{0007}body"), "body");
        assert_eq!(sanitize_text("plain"), "plain");
    }

    #[test]
    fn parses_os_release_pretty_name() {
        let text = "NAME=\"CachyOS\"\nPRETTY_NAME=\"CachyOS Linux\"\nID=cachyos\n";
        assert_eq!(parse_os_release(text).as_deref(), Some("CachyOS Linux"));
        assert_eq!(parse_os_release("NAME=\"OnlyName\"\n").as_deref(), Some("OnlyName"));
        assert_eq!(parse_os_release(""), None);
    }
}
