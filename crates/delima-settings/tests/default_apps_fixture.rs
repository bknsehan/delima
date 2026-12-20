//! Isolated XDG fixtures for the session default-application seeding.
//!
//! Each fixture runs the real `packaging/arch/delima-session` script with a
//! throwaway `HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `XDG_DATA_DIRS`,
//! stubs for the executables the script starts, and verifies the effective
//! defaults through `gio mime` instead of only inspecting the config files.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use delima_settings::{
    Category, DELIMA_MEDIA_DESKTOP, DELIMA_READER_DESKTOP, DefaultApps,
};

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
    data_dirs: PathBuf,
    state_home: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "delima-default-apps-fixture-{}-{name}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let config_home = home.join(".config");
        let data_home = home.join(".local/share");
        let data_dirs = root.join("share");
        let state_home = root.join("state");
        let bin = root.join("bin");
        fs::create_dir_all(config_home.join("delima")).unwrap();
        fs::create_dir_all(data_home.join("applications")).unwrap();
        fs::create_dir_all(&data_dirs).unwrap();
        fs::create_dir_all(&state_home).unwrap();
        fs::create_dir_all(&bin).unwrap();
        // Pretend CHERRY migration already ran so the live /usr/lib helper is
        // never invoked against the fixture.
        fs::write(config_home.join("delima/.cherry-imported"), "").unwrap();

        let fixture = Self {
            root,
            home,
            config_home,
            data_home,
            data_dirs,
            state_home,
            bin,
        };
        fixture.install_stubs();
        fixture.install_desktop_entries();
        fixture
    }

    fn applications_dir(&self) -> PathBuf {
        self.data_home.join("applications")
    }

    fn install_stub(&self, name: &str, script: &str) {
        let path = self.bin.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
    }

    fn install_stubs(&self) {
        self.install_stub("delima-compositor", "exit 0");
        self.install_stub("delima-gtk-unity", "exit 0");
        self.install_stub("delima-keyringd", "exit 0");
        self.install_stub("pgrep", "exit 1");
        self.install_stub("busctl", "exit 1");
        self.install_stub("dbus-send", "exit 1");
    }

    fn install_desktop_entries(&self) {
        let applications = self.applications_dir();
        for (id, name, mime) in [
            ("delima-files.desktop", "DELIMA Files", "inode/directory;"),
            ("nautilus.desktop", "Nautilus", "inode/directory;"),
            ("dolphin.desktop", "Dolphin", "inode/directory;"),
            (
                "delima-viewer.desktop",
                "DELIMA Viewer",
                "image/png;image/jpeg;image/webp;",
            ),
            ("gimp.desktop", "GIMP", "image/png;"),
            (
                "delima-notes.desktop",
                "DELIMA Notes",
                "text/plain;text/markdown;",
            ),
            (
                "delima-media.desktop",
                "DELIMA Media",
                "video/mp4;video/x-matroska;audio/mpeg;audio/flac;",
            ),
            (
                "delima-reader.desktop",
                "DELIMA Reader",
                "application/pdf;",
            ),
            ("vim.desktop", "Vim", "text/plain;"),
        ] {
            fs::write(
                applications.join(id),
                format!(
                    "[Desktop Entry]\nType=Application\nName={name}\nExec=true %U\nMimeType={mime}\n"
                ),
            )
            .unwrap();
        }
    }

    fn write_config(&self, relative: &str, content: &str) {
        let path = self.config_home.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn read_config(&self, relative: &str) -> String {
        fs::read_to_string(self.config_home.join(relative)).unwrap_or_default()
    }

    fn apply_env(&self, command: &mut Command) {
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("XDG_DATA_DIRS", &self.data_dirs)
            .env("XDG_STATE_HOME", &self.state_home)
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("LC_ALL", "C");
    }

    fn run_session(&self) {
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packaging/arch/delima-session");
        let mut command = Command::new("/bin/sh");
        command.arg(&script).current_dir(&self.root);
        self.apply_env(&mut command);
        let output = command.output().expect("run delima-session");
        assert!(
            output.status.success(),
            "delima-session failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn gio_default(&self, mime: &str) -> Option<String> {
        let mut command = Command::new("gio");
        command.arg("mime").arg(mime);
        self.apply_env(&mut command);
        command
            .env("XDG_CURRENT_DESKTOP", "delima")
            .env("XDG_SESSION_DESKTOP", "delima");
        let output = command.output().expect("run gio mime");
        assert!(
            output.status.success(),
            "gio mime {mime} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout.lines().find_map(|line| {
            line.strip_prefix("Default application for")
                .and_then(|rest| rest.rsplit_once(':'))
                .map(|(_, value)| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
    }

    fn apps(&self) -> DefaultApps {
        DefaultApps::new(&self.config_home)
    }

    fn assert_png_and_text_defaults(&self) {
        assert_eq!(
            self.gio_default("image/png").as_deref(),
            Some("gimp.desktop"),
            "generic PNG default must survive session seeding"
        );
        assert_eq!(
            self.gio_default("text/plain").as_deref(),
            Some("vim.desktop"),
            "generic text/plain default must survive session seeding"
        );
        let apps = self.apps();
        assert_eq!(
            apps.current(Category::ImageViewer).as_deref(),
            Some("gimp.desktop")
        );
        assert_eq!(
            apps.current(Category::Editor).as_deref(),
            Some("vim.desktop")
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn explicit_generic_directory_default_wins_over_session_fallback() {
    let fixture = Fixture::new("explicit-generic");
    let generic = "\
# user choices
[Default Applications]
inode/directory=nautilus.desktop
image/png=gimp.desktop
text/plain=vim.desktop
";
    fixture.write_config("mimeapps.list", generic);

    fixture.run_session();

    assert_eq!(
        fixture.gio_default("inode/directory").as_deref(),
        Some("nautilus.desktop"),
        "GIO must resolve the user's explicit generic file manager"
    );
    assert_eq!(fixture.read_config("mimeapps.list"), generic);
    assert_eq!(
        fixture.read_config("delima-mimeapps.list"),
        "",
        "no DELIMA-scoped fallback should be planted over a generic choice"
    );
    assert_eq!(
        fixture.apps().current(Category::FileManager).as_deref(),
        Some("nautilus.desktop"),
        "Settings must show the actual GIO result"
    );
    assert!(
        fixture
            .read_config("delima/default-apps.conf")
            .contains("file_manager=nautilus.desktop")
    );
    fixture.assert_png_and_text_defaults();
}

#[test]
fn explicit_delima_scoped_directory_default_is_preserved() {
    let fixture = Fixture::new("explicit-delima");
    fixture.write_config(
        "mimeapps.list",
        "[Default Applications]\ninode/directory=nautilus.desktop\nimage/png=gimp.desktop\ntext/plain=vim.desktop\n",
    );
    let scoped = "# keep this comment\n[Default Applications]\ninode/directory=dolphin.desktop\n";
    fixture.write_config("delima-mimeapps.list", scoped);

    fixture.run_session();

    assert_eq!(
        fixture.gio_default("inode/directory").as_deref(),
        Some("dolphin.desktop"),
        "GIO must keep the DELIMA-specific directory default"
    );
    assert_eq!(fixture.read_config("delima-mimeapps.list"), scoped);
    assert_eq!(
        fixture.apps().current(Category::FileManager).as_deref(),
        Some("dolphin.desktop"),
        "Settings must show the actual GIO result"
    );
    assert!(
        fixture
            .read_config("delima/default-apps.conf")
            .contains("file_manager=dolphin.desktop")
    );
    fixture.assert_png_and_text_defaults();
}

#[test]
fn fresh_account_gets_delima_files_as_scoped_fallback_only() {
    let fixture = Fixture::new("fresh");

    fixture.run_session();

    assert_eq!(
        fixture.gio_default("inode/directory").as_deref(),
        Some("delima-files.desktop"),
        "fresh accounts should resolve DELIMA Files inside the session"
    );
    let scoped = fixture.read_config("delima-mimeapps.list");
    assert!(scoped.contains("[Default Applications]"));
    assert!(scoped.contains("inode/directory=delima-files.desktop"));
    assert_eq!(
        fixture.read_config("mimeapps.list"),
        "",
        "fresh seeding must not write a generic mimeapps.list"
    );
    assert_eq!(
        fixture.gio_default("x-scheme-handler/file").as_deref(),
        None,
        "DELIMA Files must never become a generic file:// handler"
    );
    assert_eq!(
        fixture.apps().current(Category::FileManager).as_deref(),
        Some("delima-files.desktop")
    );
    assert!(
        fixture
            .read_config("delima/default-apps.conf")
            .contains("file_manager=delima-files.desktop")
    );
}

#[test]
fn explicit_generic_delima_directory_default_is_not_treated_as_legacy() {
    let fixture = Fixture::new("explicit-generic-delima");
    let generic = "\
[Default Applications]
inode/directory=delima-files.desktop
image/png=gimp.desktop
text/plain=vim.desktop
";
    fixture.write_config("mimeapps.list", generic);

    fixture.run_session();

    assert_eq!(
        fixture.read_config("mimeapps.list"),
        generic,
        "a lone explicit generic DELIMA Files default must be preserved"
    );
    assert_eq!(
        fixture.read_config("delima-mimeapps.list"),
        "",
        "an explicit generic choice does not need a scoped fallback"
    );
    assert_eq!(
        fixture.gio_default("inode/directory").as_deref(),
        Some("delima-files.desktop")
    );
    assert_eq!(
        fixture.apps().current(Category::FileManager).as_deref(),
        Some("delima-files.desktop")
    );
    fixture.assert_png_and_text_defaults();

    // The old session also planted a generic file:// handler alongside an
    // explicit generic directory default. That one is identifiable as legacy
    // and must be removed without disturbing the user's directory choice.
    let with_legacy_file = "\
[Default Applications]
inode/directory=nautilus.desktop
x-scheme-handler/file=delima-files.desktop
image/png=gimp.desktop
text/plain=vim.desktop
";
    fixture.write_config("mimeapps.list", with_legacy_file);
    fixture.run_session();

    let cleaned = fixture.read_config("mimeapps.list");
    assert!(!cleaned.contains("x-scheme-handler/file"));
    assert!(cleaned.contains("inode/directory=nautilus.desktop"));
    assert_eq!(
        fixture.gio_default("inode/directory").as_deref(),
        Some("nautilus.desktop")
    );
    assert_eq!(fixture.gio_default("x-scheme-handler/file"), None);
    assert_eq!(
        fixture.apps().current(Category::FileManager).as_deref(),
        Some("nautilus.desktop")
    );
    fixture.assert_png_and_text_defaults();
}

#[test]
fn legacy_generated_entries_are_cleaned_and_unrelated_defaults_survive() {
    let fixture = Fixture::new("legacy");
    fixture.write_config(
        "mimeapps.list",
        "\
# old DELIMA seed
[Default Applications]
inode/directory=delima-files.desktop
x-scheme-handler/file=delima-files.desktop
image/png=gimp.desktop
text/plain=vim.desktop

[Added Associations]
inode/directory=delima-files.desktop;
x-scheme-handler/file=delima-files.desktop;
text/plain=vim.desktop;

[Removed Associations]
image/png=bad.desktop
",
    );
    fixture.write_config(
        "delima/default-apps.conf",
        "file_manager=delima-files.desktop\nterminal=delima-terminal.desktop\n",
    );

    fixture.run_session();

    let generic = fixture.read_config("mimeapps.list");
    assert!(generic.contains("# old DELIMA seed"));
    assert!(!generic.contains("x-scheme-handler/file=delima-files.desktop"));
    assert!(!generic.contains("inode/directory=delima-files.desktop"));
    assert!(generic.contains("image/png=gimp.desktop"));
    assert!(generic.contains("text/plain=vim.desktop"));
    assert!(generic.contains("[Removed Associations]\nimage/png=bad.desktop"));
    assert_eq!(
        fixture.gio_default("x-scheme-handler/file").as_deref(),
        None,
        "legacy generic file:// handler must be removed"
    );
    assert_eq!(
        fixture.gio_default("inode/directory").as_deref(),
        Some("delima-files.desktop"),
        "after cleaning legacy entries the session fallback applies"
    );
    let scoped = fixture.read_config("delima-mimeapps.list");
    assert!(scoped.contains("inode/directory=delima-files.desktop"));
    assert_eq!(
        fixture.apps().current(Category::FileManager).as_deref(),
        Some("delima-files.desktop")
    );
    fixture.assert_png_and_text_defaults();
}

#[test]
fn delima_media_and_reader_preferred_defaults_resolve() {
    let fixture = Fixture::new("media-reader");
    fixture.run_session();
    let apps = fixture.apps();
    assert_eq!(
        Category::MediaPlayer.preferred_desktop(),
        Some(DELIMA_MEDIA_DESKTOP)
    );
    assert_eq!(
        Category::DocumentViewer.preferred_desktop(),
        Some(DELIMA_READER_DESKTOP)
    );

    apps.apply(Category::MediaPlayer, DELIMA_MEDIA_DESKTOP, false)
        .unwrap();
    apps.apply(Category::DocumentViewer, DELIMA_READER_DESKTOP, false)
        .unwrap();

    assert_eq!(
        fixture.gio_default("video/mp4").as_deref(),
        Some(DELIMA_MEDIA_DESKTOP),
        "DELIMA Media must resolve as the GIO video handler"
    );
    assert_eq!(
        fixture.gio_default("application/pdf").as_deref(),
        Some(DELIMA_READER_DESKTOP),
        "DELIMA Reader must resolve as the GIO PDF handler"
    );
    assert_eq!(
        apps.current(Category::MediaPlayer).as_deref(),
        Some(DELIMA_MEDIA_DESKTOP)
    );
    assert_eq!(
        apps.current(Category::DocumentViewer).as_deref(),
        Some(DELIMA_READER_DESKTOP)
    );
}
