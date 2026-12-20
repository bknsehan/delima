use std::{
    fs,
    process::{Command, Stdio},
};

pub const FLATHUB: &str = "https://dl.flathub.org/repo/flathub.flatpakrepo";
pub const NATIVE: &str = "Pacman";

#[derive(Clone, Debug)]
pub struct Remote {
    pub name: String,
    pub scope: String,
    pub url: String,
    pub enabled: bool,
}
impl Remote {
    pub fn label(&self) -> String {
        format!("{} · {}", self.name, scope_name(&self.scope))
    }
    pub fn user_flathub(&self) -> bool {
        self.scope == "--user" && self.name == "flathub"
    }
}
fn scope_name(scope: &str) -> String {
    match scope {
        "--user" => "For me".into(),
        "--system" => "System-wide".into(),
        other => format!(
            "System-wide ({})",
            other.trim_start_matches("--installation=")
        ),
    }
}

#[derive(Default)]
pub struct Sources {
    pub native: bool,
    pub flatpak: bool,
    pub user_read: bool,
    pub remotes: Vec<Remote>,
    pub issues: Vec<String>,
    pub scopes: Vec<String>,
}

pub struct Item {
    pub source: String,
    pub title: String,
    pub detail: String,
    pub search: String,
}
impl Item {
    fn new(source: String, title: &str, detail: String) -> Self {
        let search = format!("{title} {detail} {source}").to_lowercase();
        Self {
            source,
            title: title.to_owned(),
            detail,
            search,
        }
    }
}

fn arch(release: &str) -> bool {
    release
        .lines()
        .filter_map(|line| line.split_once('='))
        .any(|(key, value)| {
            matches!(key.trim(), "ID" | "ID_LIKE")
                && value
                    .trim()
                    .trim_matches(['\'', '"'])
                    .split_whitespace()
                    .any(|id| id.eq_ignore_ascii_case("arch"))
        })
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new("timeout")
        .args(["-k", "5", "90", program])
        .args(args)
        .stdin(Stdio::null())
        .env("LC_ALL", "C.UTF-8")
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(124) {
        Err(format!("{program} timed out"))
    } else if message.trim().is_empty() {
        Err(format!("{program} returned {}", output.status))
    } else {
        Err(message.trim().to_owned())
    }
}

fn remotes(scope: &str) -> Result<Vec<Remote>, String> {
    let out = run(
        "flatpak",
        &[
            "remotes",
            scope,
            "--show-disabled",
            "--columns=name,options,url",
        ],
    )?;
    parse_remotes(scope, &out)
}

fn parse_remotes(scope: &str, out: &str) -> Result<Vec<Remote>, String> {
    out.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut fields = line.splitn(3, '\t');
            let name = fields.next().unwrap().into();
            let options = fields.next().ok_or("Missing Flatpak options")?;
            let enabled = !options.split([',', ' ']).any(|o| o == "disabled");
            Ok(Remote {
                name,
                scope: scope.into(),
                enabled,
                url: fields.next().unwrap_or_default().into(),
            })
        })
        .collect()
}

pub fn sources() -> Sources {
    let release = fs::read_to_string("/etc/os-release")
        .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default();
    let mut s = Sources::default();
    if arch(&release) {
        match run("pacman", &["--version"]) {
            Ok(_) => s.native = true,
            Err(e) => s.issues.push(format!("Pacman unavailable · {e}")),
        }
    } else {
        s.issues
            .push("Native packages require an Arch-based distribution.".into())
    }
    if run("flatpak", &["--version"]).is_err() {
        s.issues
            .push("Flatpak is unavailable. Install Flatpak to use app remotes.".into());
        return s;
    }
    s.flatpak = true;
    s.scopes = vec!["--user".into(), "--system".into()];
    // Named system installations share the same remote namespace only within each installation.
    let config = std::env::var("FLATPAK_CONFIG_DIR").unwrap_or_else(|_| "/etc/flatpak".into());
    for entry in fs::read_dir(format!("{config}/installations.d"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if !entry.path().extension().is_some_and(|x| x == "conf") {
            continue;
        }
        let file = gtk::glib::KeyFile::new();
        if file
            .load_from_file(entry.path(), gtk::glib::KeyFileFlags::NONE)
            .is_ok()
        {
            for group in file.groups().iter() {
                if let Some(name) = group
                    .strip_prefix("Installation \"")
                    .and_then(|x| x.strip_suffix('"'))
                {
                    let flag = format!("--installation={name}");
                    if name != "default" && !s.scopes.contains(&flag) {
                        s.scopes.push(flag)
                    }
                }
            }
        }
    }
    for scope in &s.scopes {
        match remotes(scope) {
            Ok(rows) => {
                s.user_read |= scope == "--user";
                s.remotes.extend(rows)
            }
            Err(e) => s.issues.push(format!("{} · {e}", scope_name(scope))),
        }
    }
    s
}

pub fn add_flathub() -> Result<String, String> {
    if let Some(r) = remotes("--user")?.iter().find(|r| r.user_flathub()) {
        return Ok(if r.enabled {
            "Flathub already exists for me."
        } else {
            "Flathub already exists for me and is disabled."
        }
        .into());
    }
    run(
        "flatpak",
        &[
            "remote-add",
            "--user",
            "--if-not-exists",
            "--from",
            "flathub",
            FLATHUB,
        ],
    )?;
    Ok("Flathub configured for me.".into())
}

pub fn native(installed: bool) -> Result<Vec<Item>, String> {
    let text = run(
        "pacman",
        &[
            if installed { "-Qs" } else { "-Ss" },
            "--color",
            "never",
            ".",
        ],
    )?;
    let mut rows = Vec::new();
    let mut lines = text.lines();
    while let Some(header) = lines.next() {
        let Some((repo, rest)) = header.split_once('/') else {
            continue;
        };
        let Some((name, version)) = rest.split_once(' ') else {
            continue;
        };
        let description = lines.next().unwrap_or("").trim();
        rows.push(Item::new(
            NATIVE.into(),
            name,
            format!("{repo} · {version}  —  {description}"),
        ));
    }
    Ok(rows)
}

pub fn browse(r: &Remote) -> Result<Vec<Item>, String> {
    if !r.enabled {
        return Ok(vec![]);
    }
    let text = run(
        "flatpak",
        &[
            "remote-ls",
            &r.scope,
            "--app",
            "--columns=name,ref,description",
            "--",
            &r.name,
        ],
    )?;
    Ok(text
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let name = fields.next()?;
            let id = fields.next()?.trim_start_matches("app/");
            Some(Item::new(
                r.label(),
                if name.is_empty() { id } else { name },
                format!("{id}  {}", fields.next().unwrap_or("")),
            ))
        })
        .collect())
}

pub fn installed(scope: &str) -> Result<Vec<Item>, String> {
    let text = run(
        "flatpak",
        &["list", scope, "--app", "--columns=name,ref,origin,version"],
    )?;
    Ok(text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let name = fields.next()?;
            let id = fields.next()?;
            let origin = fields.next().filter(|x| !x.is_empty()).unwrap_or("Local");
            Some(Item::new(
                format!("{origin} · {}", scope_name(scope)),
                if name.is_empty() { id } else { name },
                format!("{id}  {}", fields.next().unwrap_or("")),
            ))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn family() {
        assert!(arch("ID=arch"));
        assert!(arch("ID=cachyos\nID_LIKE=\"linux arch\""));
        assert!(!arch("ID=debian\nNAME=arch\nID_LIKE=archival"));
    }
    #[test]
    fn remote_options() {
        let rows = parse_remotes(
            "--user",
            "one\t\thttps://one/\ntwo\tno-enumerate,disabled\thttps://two/\n",
        )
        .unwrap();
        assert!(rows[0].enabled);
        assert!(!rows[1].enabled);
        assert_eq!(rows[1].url, "https://two/");
        assert!(parse_remotes("--system", "").unwrap().is_empty());
    }
    #[test]
    fn scopes() {
        let mut r = Remote {
            name: "flathub".into(),
            scope: "--user".into(),
            url: String::new(),
            enabled: true,
        };
        let user = r.label();
        assert!(r.user_flathub());
        r.scope = "--system".into();
        assert_ne!(user, r.label());
        assert!(!r.user_flathub());
        r.enabled = false;
        assert!(browse(&r).unwrap().is_empty());
    }
}

// Run with --ignored --nocapture to inspect a live or disposable installation.
// This probe only reads packages and never calls remote-add.
#[test]
#[ignore]
fn inventory() {
    let s = sources();
    println!(
        "native={} flatpak={} issues={:?}",
        s.native, s.flatpak, s.issues
    );
    if s.native {
        for local in [false, true] {
            let rows = native(local).unwrap();
            println!(
                "pacman local={local} count={} gtk4={}",
                rows.len(),
                rows.iter().any(|i| i.title == "gtk4")
            );
            assert!(!rows.is_empty());
        }
    }
    for scope in &s.scopes {
        let rows = installed(scope).unwrap();
        println!(
            "{scope} installed={} first={:?}",
            rows.len(),
            rows.first().map(|i| &i.search)
        );
    }
    for r in s.remotes {
        println!(
            "{} enabled={} browse={:?}",
            r.label(),
            r.enabled,
            browse(&r).map(|v| v.len())
        );
    }
}
