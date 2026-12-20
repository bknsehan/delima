//! Small shared desktop preferences and editable accelerator defaults.
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs, io,
    path::PathBuf,
    time::{Duration, Instant},
};

pub const ACTIONS: &[(&str, &str, &str)] = &[
    ("terminal", "Open Terminal", "Super+Return,Super+t"),
    ("files", "File Manager", "Super+e"),
    ("settings", "Settings", "Super+i"),
    ("drawer", "Launcher", "Alt+space"),
    ("overview", "Workspace Overview", "Super+Tab"),
    ("clipboard", "Clipboard history", "Super+v"),
    ("lock", "Lock screen", "Super+l"),
    ("left", "Tile left", "Super+Left"),
    ("right", "Tile right", "Super+Right"),
    ("maximize", "Maximize", "Super+Up"),
    ("restore", "Restore", "Super+Down"),
    ("minimize", "Minimize", "Super+h"),
    ("close", "Close window", "Super+q,Alt+F4"),
    ("fullscreen", "Fullscreen", "Super+F11"),
    ("edge", "Lock fullscreen panel", "Super+Shift+i"),
    ("region", "Capture region", "Super+Shift+s"),
    ("record", "Toggle recording", "Super+Shift+r"),
];
fn path(file: &str) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        })
        .join("delima")
        .join(file)
}
#[derive(Clone, Default)]
pub struct Config(pub BTreeMap<String, String>);
impl Config {
    pub fn read(file: &str) -> Self {
        let mut data = Self::default();
        if let Ok(text) = fs::read_to_string(path(file)) {
            for line in text.lines().filter(|s| !s.starts_with('#')) {
                if let Some((k, v)) = line.split_once('=') {
                    data.0.insert(k.trim().into(), v.trim().into());
                }
            }
        }
        data
    }
    pub fn save(&self, file: &str) -> io::Result<()> {
        let p = path(file);
        fs::create_dir_all(p.parent().unwrap())?;
        let tmp = p.with_extension(format!("tmp-{}", std::process::id()));
        let mut text = String::new();
        for (k, v) in &self.0 {
            if v.contains(['\n', '\r']) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid line break",
                ));
            }
            text.push_str(&format!("{k}={v}\n"));
        }
        fs::write(&tmp, text)?;
        fs::rename(tmp, p)?;
        CACHE.with(|c| c.borrow_mut().clear());
        Ok(())
    }
    pub fn value<'a>(&'a self, k: &str, default: &'a str) -> &'a str {
        self.0.get(k).map(String::as_str).unwrap_or(default)
    }
    pub fn action(&self, key: &str) -> Option<&'static str> {
        ACTIONS
            .iter()
            .find(|(id, _, def)| {
                self.value(id, def)
                    .split(',')
                    .any(|v| v.trim().eq_ignore_ascii_case(key))
            })
            .map(|a| a.0)
    }
}
thread_local! {static CACHE:RefCell<BTreeMap<&'static str,(Instant,Config)>>=RefCell::new(BTreeMap::new());}
fn cached<T>(file: &'static str, f: impl FnOnce(&Config) -> T) -> T {
    CACHE.with(|c| {
        let mut map = c.borrow_mut();
        let now = Instant::now();
        let pair = map.entry(file).or_insert_with(|| (now, Config::read(file)));
        if pair.0.elapsed() >= Duration::from_millis(200) {
            *pair = (now, Config::read(file));
        }
        f(&pair.1)
    })
}
pub fn binding(key: &str) -> Option<&'static str> {
    cached("shortcuts.conf", |c| c.action(key))
}
pub fn get(key: &str, default: &str) -> String {
    cached("desktop.conf", |c| c.value(key, default).into())
}
pub fn enabled(key: &str) -> bool {
    get(key, "false") == "true"
}
pub fn set(key: &str, value: &str) -> io::Result<()> {
    let mut c = Config::read("desktop.conf");
    c.0.insert(key.into(), value.into());
    c.save("desktop.conf")
}
pub fn chord(logo: bool, ctrl: bool, alt: bool, shift: bool, name: &str) -> String {
    let mut key = String::new();
    for (on, prefix) in [
        (logo, "Super+"),
        (ctrl, "Ctrl+"),
        (alt, "Alt+"),
        (shift, "Shift+"),
    ] {
        if on {
            key.push_str(prefix)
        }
    }
    key.push_str(name);
    key
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn client_alt_and_remapping() {
        let mut c = Config::default();
        for name in [
            "Alt+Return",
            "Alt+Left",
            "Alt+Right",
            "Alt+v",
            "Ctrl+Super+t",
        ] {
            assert_eq!(c.action(name), None)
        }
        assert_eq!(c.action("Super+Return"), Some("terminal"));
        c.0.insert("terminal".into(), "Ctrl+Alt+t".into());
        assert_eq!(c.action("Super+Return"), None);
        assert_eq!(c.action("Ctrl+Alt+T"), Some("terminal"));
    }
}
