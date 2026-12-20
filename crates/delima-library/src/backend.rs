use std::{
    fs,
    process::{Command, Stdio},
};

pub const FLATHUB: &str = "https://dl.flathub.org/repo/flathub.flatpakrepo";
pub const FOREIGN: &str = "Local / foreign";
pub const READ_ONLY: &str = "Native Install and Apply are unavailable. Pacman can re-resolve changes after review. Use your system updater.";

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
pub fn scope_name(scope: &str) -> String {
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
    pub repos: Vec<String>,
    pub flatpak: bool,
    pub user_read: bool,
    pub remotes: Vec<Remote>,
    pub issues: Vec<String>,
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Target {
    pub scope: String,
    pub remote: String,
    pub reference: String,
    pub action: &'static str,
}
#[derive(Clone, Debug, Default)]
pub struct Item {
    // Installed native rows can match several current repositories.
    pub local_record: bool,
    pub sources: Vec<String>,
    pub title: String,
    pub id: String,
    pub detail: String,
    pub installed: bool,
    pub target: Option<Target>,
    pub native: bool,
}

impl Item {
    pub fn source(&self) -> String {
        let text = self.sources.join(", ");
        if self.native
            && self.installed
            && self.sources.first().is_some_and(|s| s != FOREIGN)
            && self.local_record
        {
            format!("Available from {text}")
        } else {
            text
        }
    }
}

pub fn ranked<'a>(
    rows: &'a [Item],
    query: &str,
    source: Option<&str>,
    status: u32,
) -> Vec<&'a Item> {
    let query = query.trim().to_lowercase();
    let words = query.split_whitespace().collect::<Vec<_>>();
    let mut groups = [vec![], vec![], vec![]];
    for row in rows {
        if source.is_some_and(|s| !row.sources.iter().any(|x| x == s))
            || (status == 1 && !row.installed)
            || (status == 2 && row.installed)
        {
            continue;
        }
        let rank = if query.is_empty() {
            1
        } else {
            let name = row.title.to_lowercase();
            let id = row.id.to_lowercase();
            if query == name || query == id {
                0
            } else if words.iter().all(|w| name.contains(w) || id.contains(w)) {
                1
            } else {
                let detail = row.detail.to_lowercase();
                if !words
                    .iter()
                    .all(|w| name.contains(w) || id.contains(w) || detail.contains(w))
                {
                    continue;
                }
                2
            }
        };
        groups[rank].push(row);
    }
    groups.into_iter().flatten().collect()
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
            Ok(_) => {
                s.native = true;
                match run("pacman-conf", &["--repo-list"]) {
                    Ok(text) => s.repos = text.lines().map(String::from).collect(),
                    Err(e) => s.issues.push(e),
                }
            }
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

pub fn toggle(remote: &Remote) -> Result<String, String> {
    let current = remotes(&remote.scope)?;
    if !current
        .iter()
        .any(|r| r.name == remote.name && r.enabled == remote.enabled && r.url == remote.url)
    {
        return Err("Source changed. Refresh and review again.".into());
    }
    run(
        "flatpak",
        &[
            "remote-modify",
            &remote.scope,
            if remote.enabled {
                "--disable"
            } else {
                "--enable"
            },
            "--",
            &remote.name,
        ],
    )?;
    Ok(format!(
        "{} · {}",
        remote.label(),
        if remote.enabled {
            "Disabled"
        } else {
            "Enabled"
        }
    ))
}

fn packages(text: &str) -> Vec<Item> {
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
        rows.push(Item {
            sources: vec![repo.into()],
            title: name.into(),
            detail: format!("{version}  —  {description}"),
            native: true,
            ..Default::default()
        });
    }
    rows
}

fn join_native(mut sync: Vec<Item>, mut local: Vec<Item>) -> [Vec<Item>; 2] {
    use std::collections::HashMap;
    let mut index = HashMap::new();
    for row in &mut local {
        row.sources.clear();
        row.local_record = true;
        row.installed = true;
        row.id = row.title.clone();
        index.insert(row.title.clone(), row);
    }
    for row in &mut sync {
        if let Some(found) = index.get_mut(&row.title) {
            row.installed = true;
            found.sources.extend(row.sources.iter().cloned());
        }
    }
    for row in local.iter_mut().filter(|r| r.sources.is_empty()) {
        row.sources.push(FOREIGN.into())
    }
    [sync, local]
}

pub fn native() -> Result<[Vec<Item>; 2], String> {
    let query = |flag| run("pacman", &[flag, "--color", "never", "."]).map(|s| packages(&s));
    Ok(join_native(query("-Ss")?, query("-Qs")?))
}

pub fn installed(scope: &str) -> Result<Vec<Item>, String> {
    let text = run(
        "flatpak",
        &[
            "list",
            scope,
            "--app",
            "--columns=name,ref,origin,version,active,description",
        ],
    )?;
    Ok(text
        .lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let name = f.next()?;
            let reference = f.next()?.trim_start_matches("app/");
            let origin = f.next().filter(|s| !s.is_empty()).unwrap_or("Local");
            let version = f.next().unwrap_or_default();
            let commit = f.next().unwrap_or_default();
            let description = f.next().unwrap_or_default();
            Some(Item {
                sources: vec![format!("{origin} · {}", scope_name(scope))],
                title: name.into(),
                id: reference.split('/').next()?.into(),
                detail: format!("{reference}  {version}  {commit}  {description}"),
                installed: true,
                ..Default::default()
            })
        })
        .collect())
}

pub fn browse(r: &Remote, updates: bool) -> Result<Vec<Item>, String> {
    if !r.enabled {
        return Ok(vec![]);
    }
    let mut args = vec![
        "remote-ls",
        &r.scope,
        "--columns=name,ref,version,commit,description",
    ];
    args.push(if updates { "--updates" } else { "--app" });
    args.extend(["--", &r.name]);
    let text = run("flatpak", &args)?;
    let local = run(
        "flatpak",
        &["list", &r.scope, "--columns=ref,origin,version,active"],
    )?;
    let mut refs = std::collections::HashMap::new();
    for line in local.lines() {
        let mut f = line.split('\t');
        if let (Some(key), Some(origin)) = (f.next(), f.next()) {
            refs.insert(
                key,
                (
                    origin,
                    format!(
                        "{} {}",
                        f.next().unwrap_or_default(),
                        f.next().unwrap_or_default()
                    ),
                ),
            );
        }
    }
    Ok(text
        .lines()
        .filter_map(|line| {
            let mut f = line.splitn(5, '\t');
            let name = f.next()?;
            let reference = f.next()?;
            let key = reference.split_once('/')?.1;
            let version = f.next().unwrap_or_default();
            let commit = f.next().unwrap_or_default();
            let desc = f.next().unwrap_or_default();
            let old = refs.get(key);
            if updates && old.is_none_or(|(origin, _)| *origin != r.name) {
                return None;
            }
            let from = if updates {
                format!("{} → ", old?.1)
            } else {
                String::new()
            };
            let action = if updates { "update" } else { "install" };
            Some(Item {
                sources: vec![r.label()],
                title: name.into(),
                id: key.split('/').next()?.into(),
                detail: format!("{reference}  {from}{version} {commit}  {desc}"),
                installed: old.is_some(),
                native: false,
                local_record: false,
                target: (updates || old.is_none()).then(|| Target {
                    scope: r.scope.clone(),
                    remote: r.name.clone(),
                    reference: reference.into(),
                    action,
                }),
            })
        })
        .collect())
}

pub fn system_updates() -> Result<String, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let result = Command::new("timeout")
        .args(["-k", "5", "180", "checkupdates", "--nocolor"])
        .env("CHECKUPDATES_DB", dir.path())
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .output();
    let out = result.map_err(|e| e.to_string())?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Some(2) => Ok("System is up to date.".into()),
        Some(124) => Err("System check timed out.".into()),
        _ => Err(format!(
            "System check failed. Check mirrors, pacman-contrib and fakeroot. {}",
            String::from_utf8_lossy(&out.stderr)
        )),
    }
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
        assert!(browse(&r, false).unwrap().is_empty());
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;
    #[test]
    fn repositories_and_status() {
        let [browse, local] = join_native(
            packages("custom/app 1\n  First\nextra/app 2\n  Second\nextra/new 1\n  Third"),
            packages("local/app 1\n  Test\nlocal/mine 1\n  Private"),
        );
        assert_eq!(ranked(&browse, "app", None, 1).len(), 2);
        assert_eq!(
            ranked(&browse, "app", Some("extra"), 1)[0].detail,
            "2  —  Second"
        );
        assert_eq!(ranked(&browse, "", None, 2)[0].title, "new");
        assert_eq!(
            ranked(&local, "", Some("extra"), 0)[0].source(),
            "Available from custom, extra"
        );
        assert_eq!(ranked(&local, "", Some(FOREIGN), 0)[0].title, "mine");
    }
    #[test]
    fn rank_before_paging() {
        let mut rows = vec![
            Item {
                detail: "Search probe".into(),
                ..Default::default()
            };
            60
        ];
        rows.push(Item {
            title: "Probe extension".into(),
            ..Default::default()
        });
        rows.push(Item {
            title: "PROBE".into(),
            ..Default::default()
        });
        for scope in ["For me", "System-wide", "System-wide (lab)"] {
            rows.push(Item {
                title: "Probe".into(),
                id: "org.example.Probe".into(),
                sources: vec![format!("flathub · {scope}")],
                ..Default::default()
            });
        }
        let matches = ranked(&rows, "probe", None, 0);
        assert_eq!(matches[0].title, "PROBE");
        assert_eq!(matches[4].title, "Probe extension");
        assert_eq!(
            ranked(&rows, "ORG.EXAMPLE.PROBE", Some("flathub · For me"), 0).len(),
            1
        );
    }
    #[test]
    #[ignore]
    fn live_catalog() {
        let [browse, local] = native().unwrap();
        println!(
            "{} browse, {} installed, {} foreign",
            browse.len(),
            local.len(),
            ranked(&local, "", Some(FOREIGN), 0).len()
        );
        assert!(ranked(&browse, "gtk4", None, 1)[0].title == "gtk4");
        println!("gtk4: {}", ranked(&local, "gtk4", None, 0)[0].source());
        let text = system_updates().unwrap();
        println!(
            "System check: {} lines; {:?}",
            text.lines().count(),
            text.lines().next()
        );
    }
}
