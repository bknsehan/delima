//! Shared asynchronous default-application launch for local files.
//!
//! `gio::AppInfo::launch_default_for_uri()` resolves `file:` URIs through the
//! generic `x-scheme-handler/file` association before it ever looks at the
//! file's content type. A desktop whose file manager owns
//! `x-scheme-handler/file` therefore receives every local file back instead of
//! the document being handed to its per-MIME default application. Explicit
//! Open With already avoids that path by resolving the content type first.
//!
//! This module applies the same content-type resolution for default Open:
//! query `standard::content-type`, ask GIO for the default application for
//! that type (honouring the user's `mimeapps.list`), then launch the document
//! asynchronously. Nothing here writes associations or names an application.

use std::fmt;
use std::path::Path;

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

/// Why a default launch could not be started.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DefaultLaunchError {
    /// The file's type could not be queried.
    Inspect { file: String, message: String },
    /// GIO did not report a MIME type for the file.
    UnknownType { file: String },
    /// No default application is associated with the file's MIME type.
    NoApplication { file: String, content_type: String },
    /// The resolved application failed to launch.
    Launch {
        file: String,
        application: String,
        message: String,
    },
}

impl fmt::Display for DefaultLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inspect { file, message } => {
                write!(f, "Could not inspect `{file}`: {message}")
            }
            Self::UnknownType { file } => write!(
                f,
                "Could not determine the file type of `{file}`. Use Open With… to choose an application."
            ),
            Self::NoApplication { file, content_type } => write!(
                f,
                "No application is registered to open `{file}` ({content_type}). Use Open With… to choose one."
            ),
            Self::Launch {
                file,
                application,
                message,
            } => write!(f, "{application} could not open `{file}`: {message}"),
        }
    }
}

impl std::error::Error for DefaultLaunchError {}

fn display_path(path: &Path) -> String {
    path.display().to_string()
}

/// Desktop entry shipped for the Windows compatibility manager.
pub const WINDOWS_APP_DESKTOP_ID: &str = "delima-win.desktop";
/// Executable used when the desktop entry is not installed (for example, in a
/// development checkout).
const WINDOWS_APP_BINARY: &str = "delima-win";

/// Resolves the installed `delima-win.desktop` entry, falling back to the
/// `delima-win` binary so opening a Windows executable never silently fails.
fn windows_app_info() -> Result<gio::AppInfo, glib::Error> {
    if let Some(app) = gio::AppInfo::all()
        .into_iter()
        .find(|app| app.id().as_deref() == Some(WINDOWS_APP_DESKTOP_ID))
    {
        return Ok(app);
    }
    gio::AppInfo::create_from_commandline(
        format!("{WINDOWS_APP_BINARY} %f"),
        Some("Windows Apps"),
        gio::AppInfoCreateFlags::NONE,
    )
}

/// Launches a `.exe` or `.msi` with `delima-win.desktop`, or with the
/// `delima-win` program when the desktop entry is unavailable.
///
/// Used by the file manager's explicit Open action so double-click and the
/// context-menu Open entry reach the Windows compatibility layer directly;
/// the user's default MIME association still applies to generic GIO launches.
pub fn launch_windows_async(path: &Path, on_error: impl FnOnce(DefaultLaunchError) + 'static) {
    let file = gio::File::for_path(path);
    let uri = file.uri();
    let app = match windows_app_info() {
        Ok(app) => app,
        Err(error) => {
            on_error(DefaultLaunchError::NoApplication {
                file: display_path(path),
                content_type: format!("Windows application ({error})"),
            });
            return;
        }
    };
    let app_name = app.name().to_string();
    let launch_path = path.to_path_buf();
    app.launch_uris_async(
        &[uri.as_str()],
        gio::AppLaunchContext::NONE,
        gio::Cancellable::NONE,
        move |result| {
            if let Err(error) = result {
                on_error(DefaultLaunchError::Launch {
                    file: display_path(&launch_path),
                    application: app_name,
                    message: error.to_string(),
                });
            }
        },
    );
}

/// Launches `path` with the default application for its content type.
///
/// Both the type query and the launch are asynchronous; the GTK thread is
/// never blocked on file I/O or the spawned handler. `on_error` runs on the
/// main context only when the launch cannot start.
pub fn launch_default_async(path: &Path, on_error: impl FnOnce(DefaultLaunchError) + 'static) {
    let path = path.to_path_buf();
    let file = gio::File::for_path(&path);
    let uri = file.uri();
    let query_path = path.clone();
    file.query_info_async(
        "standard::content-type,standard::fast-content-type",
        gio::FileQueryInfoFlags::NONE,
        glib::Priority::DEFAULT,
        gio::Cancellable::NONE,
        move |result| {
            let info = match result {
                Ok(info) => info,
                Err(error) => {
                    on_error(DefaultLaunchError::Inspect {
                        file: display_path(&query_path),
                        message: error.to_string(),
                    });
                    return;
                }
            };
            let content_type = info
                .content_type()
                .or_else(|| info.attribute_string("standard::fast-content-type"))
                .map(|content_type| content_type.to_string());
            let Some(content_type) = content_type else {
                on_error(DefaultLaunchError::UnknownType {
                    file: display_path(&query_path),
                });
                return;
            };
            let Some(app) = gio::AppInfo::default_for_type(&content_type, false) else {
                on_error(DefaultLaunchError::NoApplication {
                    file: display_path(&query_path),
                    content_type,
                });
                return;
            };
            let app_name = app.name().to_string();
            let launch_path = query_path.clone();
            app.launch_uris_async(
                &[uri.as_str()],
                gio::AppLaunchContext::NONE,
                gio::Cancellable::NONE,
                move |result| {
                    if let Err(error) = result {
                        on_error(DefaultLaunchError::Launch {
                            file: display_path(&launch_path),
                            application: app_name,
                            message: error.to_string(),
                        });
                    }
                },
            );
        },
    );
}

/// A permission bit alone is common on shared filesystems, even for documents.
pub(crate) fn is_native_program(path: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return false;
    }
    let mut header = [0; 4];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && (header == *b"\x7fELF" || header.starts_with(b"#!"))
}

/// Pass the absolute filename as one argument, even for names with spaces.
pub(crate) fn launch_native(path: &Path) -> Result<(), glib::Error> {
    let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::NONE);
    if let Some(parent) = path.parent() {
        launcher.set_cwd(parent);
    }
    launcher.spawn(&[path.as_os_str()]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn pump_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + timeout;
        loop {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if predicate() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Child half of [`default_launch_is_asynchronous_and_reports_errors`].
    /// Runs with isolated XDG directories so the real user associations are
    /// never read or changed.
    #[test]
    #[ignore = "spawned with isolated XDG directories by the parent test"]
    fn isolated_launch_child() {
        let data_home = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("XDG_DATA_HOME"));
        let config_home =
            PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").expect("XDG_CONFIG_HOME"));
        let root = data_home.parent().expect("test root").to_path_buf();
        let applications = data_home.join("applications");
        fs::create_dir_all(&applications).expect("applications dir");
        fs::create_dir_all(&config_home).expect("config dir");

        let resolved = root.join("resolved-path.txt");
        let content = root.join("received-content.bin");
        let default_log = root.join("default.log");
        let decoy_log = root.join("decoy.log");
        let wrong_log = root.join("wrong.log");

        let script = |log: &Path, resolved: &Path, content: &Path| {
            format!(
                "#!/usr/bin/env python3
import sys
from urllib.parse import urlparse, unquote
with open({log}, 'a', encoding='utf-8') as f:
    for arg in sys.argv[1:]:
        f.write(arg + '\\n')
if len(sys.argv) > 1:
    arg = sys.argv[1]
    path = unquote(urlparse(arg).path) if arg.startswith('file://') else arg
    with open({resolved}, 'a', encoding='utf-8') as f:
        f.write(path + '\\n')
    try:
        with open(path, 'rb') as src:
            data = src.read()
        with open({content}, 'wb') as dst:
            dst.write(data)
    except OSError:
        pass
",
                log = format!("{:?}", log.to_string_lossy()),
                resolved = format!("{:?}", resolved.to_string_lossy()),
                content = format!("{:?}", content.to_string_lossy()),
            )
        };
        let install_script = |name: &str, body: String| -> PathBuf {
            let path = root.join(name);
            fs::write(&path, body).expect("write handler script");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("chmod handler script");
            path
        };
        let default_script = install_script(
            "default-handler.py",
            script(&default_log, &resolved, &content),
        );
        let decoy_script = install_script(
            "decoy-handler.py",
            script(
                &decoy_log,
                &root.join("decoy-received.bin"),
                &root.join("decoy-content.bin"),
            ),
        );
        let wrong_script = install_script(
            "wrong-handler.py",
            script(
                &wrong_log,
                &root.join("wrong-path.txt"),
                &root.join("wrong-content.bin"),
            ),
        );

        let desktop = |file: &str, name: &str, exec: &Path, mime: &str| {
            fs::write(
                applications.join(file),
                format!(
                    "[Desktop Entry]\nType=Application\nName={name}\nExec={} %U\nTerminal=false\nMimeType={mime}\n",
                    exec.display()
                ),
            )
            .expect("write desktop entry");
        };
        desktop(
            "default-handler.desktop",
            "Content Default",
            &default_script,
            "text/plain;",
        );
        desktop(
            "a-decoy-handler.desktop",
            "A Decoy",
            &decoy_script,
            "text/plain;",
        );
        desktop(
            "file-scheme-handler.desktop",
            "File Scheme Handler",
            &wrong_script,
            "x-scheme-handler/file;",
        );
        let win_log = root.join("win.log");
        let win_script = install_script(
            "win-handler.py",
            script(
                &win_log,
                &root.join("win-received.txt"),
                &root.join("win-content.bin"),
            ),
        );
        desktop(
            "delima-win.desktop",
            "Windows Apps",
            &win_script,
            "application/x-ms-dos-executable;application/x-msi;application/x-msdownload;",
        );

        fs::write(
            config_home.join("mimeapps.list"),
            "[Default Applications]\n\
             text/plain=default-handler.desktop;\n\
             x-scheme-handler/file=file-scheme-handler.desktop;\n",
        )
        .expect("write mimeapps.list");

        // 1. Space + non-ASCII path reaches the content-type default handler
        //    with the exact path and document bytes, never the file-scheme
        //    handler or the other registered text/plain handler.
        let spaced_dir = root.join("dir with space");
        fs::create_dir_all(&spaced_dir).expect("spaced dir");
        let document = spaced_dir.join("ünicode note.txt");
        fs::write(&document, "hello ünicode\n").expect("write document");

        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        launch_default_async(&document, move |error| {
            let _ = tx.send(error);
        });
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "launch_default_async must not block the GTK thread"
        );
        assert!(
            pump_until(
                || {
                    fs::read_to_string(&resolved).is_ok_and(|text| !text.trim().is_empty())
                        && content.is_file()
                },
                Duration::from_secs(5)
            ),
            "content-type default handler must run and receive the file"
        );
        assert!(
            rx.try_recv().is_err(),
            "a successful launch must not report an error"
        );
        let received_path = fs::read_to_string(&resolved).expect("resolved path log");
        assert_eq!(
            received_path.trim_end_matches(['\r', '\n']),
            document.to_string_lossy(),
            "handler must receive the exact path including spaces and non-ASCII"
        );
        assert_eq!(
            fs::read(&content).expect("received document"),
            fs::read(&document).expect("source document"),
            "handler must receive the document bytes"
        );
        assert!(
            !wrong_log.exists(),
            "x-scheme-handler/file must not steal default Open"
        );
        assert!(
            !decoy_log.exists(),
            "per-user MIME default must win over other handlers for the type"
        );

        // 2. Explicit Open on a `.exe` routes through `delima-win.desktop`
        //    with the exact file path, asynchronously.
        let windows_exe = root.join("setup.exe");
        fs::write(&windows_exe, b"MZ fake installer").expect("write exe");
        let win_outcome = std::rc::Rc::new(std::cell::RefCell::new(None));
        let win_outcome_for_cb = std::rc::Rc::clone(&win_outcome);
        launch_windows_async(&windows_exe, move |error| {
            *win_outcome_for_cb.borrow_mut() = Some(error);
        });
        assert!(
            pump_until(
                || fs::read_to_string(&win_log).is_ok_and(|text| !text.trim().is_empty()),
                Duration::from_secs(5)
            ),
            "delima-win.desktop must receive the Windows application"
        );
        assert!(
            win_outcome.borrow().is_none(),
            "a successful Windows launch must not report an error"
        );
        let win_received = fs::read_to_string(&win_log).expect("windows handler log");
        assert!(
            win_received.contains("setup.exe"),
            "Windows handler must receive the file name: {win_received}"
        );

        // 3. Unknown MIME type with no default reports an actionable error.
        let mystery = root.join("mystery.zzz");
        fs::write(&mystery, [0_u8, 1, 2, 3, 4, 5]).expect("write mystery file");
        let outcome = std::rc::Rc::new(std::cell::RefCell::new(None));
        let outcome_for_cb = std::rc::Rc::clone(&outcome);
        launch_default_async(&mystery, move |error| {
            *outcome_for_cb.borrow_mut() = Some(error);
        });
        assert!(
            pump_until(|| outcome.borrow().is_some(), Duration::from_secs(5)),
            "missing default must settle asynchronously"
        );
        let error = outcome.borrow_mut().take().expect("launch error");
        assert!(
            matches!(error, DefaultLaunchError::NoApplication { .. }),
            "expected NoApplication, got {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("Open With"),
            "error not actionable: {message}"
        );
        assert!(
            message.contains("mystery.zzz"),
            "error must name the file: {message}"
        );
    }

    #[test]
    fn launch_errors_are_actionable_and_name_the_file() {
        let inspect = DefaultLaunchError::Inspect {
            file: "/tmp/a.png".into(),
            message: "permission denied".into(),
        };
        assert!(inspect.to_string().contains("/tmp/a.png"));
        assert!(inspect.to_string().contains("permission denied"));

        let unknown = DefaultLaunchError::UnknownType {
            file: "/tmp/b.bin".into(),
        };
        assert!(unknown.to_string().contains("Open With"));

        let missing = DefaultLaunchError::NoApplication {
            file: "/tmp/c.xyz".into(),
            content_type: "application/x-xyz".into(),
        };
        let message = missing.to_string();
        assert!(message.contains("/tmp/c.xyz"));
        assert!(message.contains("application/x-xyz"));
        assert!(message.contains("Open With"));

        let failed = DefaultLaunchError::Launch {
            file: "/tmp/d.png".into(),
            application: "Image Viewer".into(),
            message: "spawn failed".into(),
        };
        let message = failed.to_string();
        assert!(message.contains("Image Viewer"));
        assert!(message.contains("/tmp/d.png"));
        assert!(message.contains("spawn failed"));
    }

    #[test]
    fn default_launch_is_asynchronous_and_reports_errors() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "delima-files-launch-test-{}-{nanos}",
            std::process::id()
        ));
        let data_home = root.join("data");
        let config_home = root.join("config");
        let sysdata = root.join("sysdata");
        fs::create_dir_all(data_home.join("applications")).expect("data apps");
        fs::create_dir_all(&config_home).expect("config home");
        fs::create_dir_all(&sysdata).expect("sysdata");
        std::os::unix::fs::symlink("/usr/share/mime", sysdata.join("mime"))
            .expect("link shared-mime-info");

        let output = Command::new(std::env::current_exe().expect("test binary"))
            .arg("--exact")
            .arg("launch::tests::isolated_launch_child")
            .arg("--ignored")
            .arg("--nocapture")
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_DIRS", &sysdata)
            .env("XDG_CURRENT_DESKTOP", "delima")
            .env_remove("GIO_USE_PORTALS")
            .output()
            .expect("run isolated launch child");
        let _ = fs::remove_dir_all(&root);
        assert!(
            output.status.success(),
            "isolated child failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
