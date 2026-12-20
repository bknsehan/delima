//! Passphrase / secret input plumbing shared by the CLI and the daemon.
//!
//! Supported sources, in order: inherited file descriptor, environment variable,
//! passphrase file, then stdin. File descriptors are read through `/proc/self/fd` so this
//! crate never needs `unsafe` code. This is the same shape `pam_delima_keyring.so` and
//! `delima-keyring-prompt` use: they hand over a passphrase on a private fd/stdout pipe
//! instead of putting it on a command line or in the environment.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use zeroize::Zeroizing;

/// Read arbitrary bytes from an inherited fd (`0` = stdin).
pub fn read_fd_bytes(fd: i32) -> io::Result<Vec<u8>> {
    if fd == 0 {
        let mut buf = Vec::new();
        io::stdin().lock().read_to_end(&mut buf)?;
        return Ok(buf);
    }
    let mut file = File::open(format!("/proc/self/fd/{fd}"))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Read a passphrase from an fd, trimming a single trailing newline (`\n` or `\r\n`).
pub fn read_fd_passphrase(fd: i32) -> io::Result<Zeroizing<String>> {
    let bytes = read_fd_bytes(fd)?;
    to_passphrase(bytes)
}

/// Read a passphrase from a file.
pub fn read_file_passphrase(path: &Path) -> io::Result<Zeroizing<String>> {
    let bytes = std::fs::read(path)?;
    to_passphrase(bytes)
}

/// Read a variable from `name`, falling back to the legacy `legacy` name when unset.
pub fn compat_var(name: &str, legacy: &str) -> Result<Option<String>, std::env::VarError> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => match std::env::var(legacy) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// Read a passphrase from an environment variable.
pub fn read_env_passphrase(var: &str) -> io::Result<Zeroizing<String>> {
    match std::env::var(var) {
        Ok(value) => Ok(Zeroizing::new(value)),
        Err(std::env::VarError::NotPresent) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("environment variable {var} is not set"),
        )),
        Err(std::env::VarError::NotUnicode(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("environment variable {var} is not valid UTF-8"),
        )),
    }
}

/// Read a passphrase interactively from the controlling terminal with echo disabled.
///
/// This is the production-facing CLI/daemon path: the passphrase is never accepted on a
/// command line, never placed in an environment variable, and is not echoed back to the
/// terminal. The original terminal mode is restored before returning, including on read
/// errors, and the line buffer is zeroized before drop.
pub fn read_tty_passphrase(prompt: &str) -> io::Result<Zeroizing<String>> {
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let original = rustix::termios::tcgetattr(&tty).map_err(io::Error::from)?;
    let mut hidden = original.clone();
    hidden.local_modes.remove(rustix::termios::LocalModes::ECHO);
    tty.write_all(prompt.as_bytes())?;
    tty.flush()?;
    rustix::termios::tcsetattr(&tty, rustix::termios::OptionalActions::Now, &hidden)
        .map_err(io::Error::from)?;

    let mut line = Zeroizing::new(String::new());
    let read_result = {
        let mut reader = BufReader::new(&mut tty);
        reader.read_line(&mut line)
    };
    let restore_result =
        rustix::termios::tcsetattr(&tty, rustix::termios::OptionalActions::Now, &original)
            .map_err(io::Error::from);
    let _ = tty.write_all(b"\n");
    let _ = tty.flush();
    restore_result?;
    let read = read_result?;
    if read == 0 {
        return Ok(Zeroizing::new(String::new()));
    }
    let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
    Ok(Zeroizing::new(trimmed))
}

fn to_passphrase(mut bytes: Vec<u8>) -> io::Result<Zeroizing<String>> {
    while bytes.last() == Some(&b'\n') || bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "passphrase is not UTF-8"))?;
    Ok(Zeroizing::new(text))
}

/// Trim exactly one trailing line ending from a secret read from stdin (mirrors
/// `secret-tool store`), leaving the original bytes untouched otherwise.
pub fn trim_secret_newline(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    bytes
}
