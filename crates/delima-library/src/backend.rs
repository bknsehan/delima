use std::{
    fs,
    process::{Command, Stdio},
};

pub const FLATHUB: &str = "https://dl.flathub.org/repo/flathub.flatpakrepo";
pub const FOREIGN: &str = "Local / foreign";
/// Scope for selections that resolve in the native system transaction. It is
/// never grouped with a Flatpak installation.
pub const NATIVE_SCOPE: &str = "native";
pub const NATIVE_NOTE: &str = "Review all updates together before installing. Pacman checks signatures and runs your configured hooks.";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemUpdate {
    pub name: String,
    pub old_version: String,
    pub new_version: String,
}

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
        NATIVE_SCOPE => "System packages".into(),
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

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Target {
    pub scope: String,
    pub remote: String,
    pub reference: String,
    pub action: &'static str,
}

impl Target {
    pub fn action_label(&self) -> &'static str {
        if self.action == "install" {
            "Install"
        } else {
            "Update"
        }
    }
}

fn scope_rank(scope: &str) -> (u8, &str) {
    match scope {
        NATIVE_SCOPE => (0, scope),
        "--user" => (1, scope),
        "--system" => (2, scope),
        other => (3, other),
    }
}

/// Groups selected targets by Flatpak installation. Each group is one
/// transaction; user and system selections never share a group.
pub fn group_targets(targets: &[Target]) -> Vec<(String, Vec<Target>)> {
    let mut sorted = targets.to_vec();
    sorted.sort_by(|a, b| {
        scope_rank(&a.scope)
            .cmp(&scope_rank(&b.scope))
            .then_with(|| a.remote.cmp(&b.remote))
            .then_with(|| a.action.cmp(b.action))
            .then_with(|| a.reference.cmp(&b.reference))
    });
    let mut groups: Vec<(String, Vec<Target>)> = Vec::new();
    for target in sorted {
        match groups.last_mut() {
            Some((scope, items)) if scope == &target.scope => items.push(target),
            _ => groups.push((target.scope.clone(), vec![target])),
        }
    }
    groups
}

pub fn group_summary(scope: &str, targets: &[Target]) -> String {
    let installs = targets.iter().filter(|t| t.action == "install").count();
    let updates = targets.iter().filter(|t| t.action == "update").count();
    let mut parts = Vec::new();
    if installs > 0 {
        parts.push(format!(
            "{installs} install{}",
            if installs == 1 { "" } else { "s" }
        ));
    }
    if updates > 0 {
        parts.push(format!(
            "{updates} update{}",
            if updates == 1 { "" } else { "s" }
        ));
    }
    format!("{}: {}", scope_name(scope), parts.join(", "))
}
#[derive(Clone, Debug, Default)]
pub struct Item {
    // Installed native rows can match several current repositories.
    pub local_record: bool,
    pub sources: Vec<String>,
    pub title: String,
    pub id: String,
    pub icon_path: Option<std::path::PathBuf>,
    pub summary: Option<String>,
    pub detail: String,
    pub installed: bool,
    pub target: Option<Target>,
    // Removals are always reviewed individually, never included in Select all.
    pub removal: Option<Target>,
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
        row.removal = Some(Target {
            scope: NATIVE_SCOPE.into(),
            remote: String::new(),
            reference: row.title.clone(),
            action: "remove",
        });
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
    for row in sync.iter_mut().filter(|r| !r.installed) {
        let Some(repo) = row.sources.first() else {
            continue;
        };
        row.target = Some(Target {
            scope: NATIVE_SCOPE.into(),
            remote: repo.clone(),
            reference: row.title.clone(),
            action: "install",
        });
    }
    [sync, local]
}

pub fn native() -> Result<[Vec<Item>; 2], String> {
    let query = |flag| run("pacman", &[flag, "--color", "never", "."]).map(|s| packages(&s));
    Ok(join_native(query("-Ss")?, query("-Qs")?))
}

fn app_summary(version: &str, description: &str) -> String {
    [version, description]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Use Flatpak's local AppStream cache. Only rendered rows load an image.
fn appstream_icon(scope: &str, remote: &str, reference: &str) -> Option<std::path::PathBuf> {
    let root = match scope {
        "--user" => std::env::var_os("FLATPAK_USER_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| gtk::glib::user_data_dir().join("flatpak")),
        "--system" => std::env::var_os("FLATPAK_SYSTEM_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "/var/lib/flatpak".into()),
        _ => return None,
    };
    let mut parts = reference.split('/');
    let id = parts.next()?;
    let arch = parts.next()?;
    if [remote, id, arch]
        .iter()
        .any(|part| part.is_empty() || matches!(*part, "." | "..") || part.contains('/'))
    {
        return None;
    }
    Some(
        root.join("appstream")
            .join(remote)
            .join(arch)
            .join("active/icons/64x64")
            .join(format!("{id}.png")),
    )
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
                icon_path: appstream_icon(scope, origin, reference),
                summary: Some(app_summary(version, description)),
                detail: format!("{reference}  {version}  {commit}  {description}"),
                installed: true,
                removal: Some(Target {
                    scope: scope.into(),
                    remote: origin.into(),
                    reference: format!("app/{reference}"),
                    action: "remove",
                }),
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
            let version = f.next().unwrap_or_default();
            let commit = f.next().unwrap_or_default();
            refs.insert(key, (origin, version, commit));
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
            if updates && old.is_none_or(|(origin, _, _)| *origin != r.name) {
                return None;
            }
            let from = if updates {
                format!("{} {} → ", old?.1, old?.2)
            } else {
                String::new()
            };
            let action = if updates { "update" } else { "install" };
            Some(Item {
                sources: vec![r.label()],
                title: name.into(),
                id: key.split('/').next()?.into(),
                icon_path: if reference.starts_with("app/") {
                    appstream_icon(&r.scope, &r.name, key)
                } else {
                    None
                },
                summary: Some(if updates {
                    let previous = old?.1;
                    if !previous.is_empty() && !version.is_empty() && previous != version {
                        format!("{previous} → {version}")
                    } else {
                        app_summary(version, desc)
                    }
                } else {
                    app_summary(version, desc)
                }),
                detail: format!("{reference}  {from}{version} {commit}  {desc}"),
                installed: old.is_some(),
                native: false,
                local_record: false,
                removal: None,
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

pub fn parse_system_updates(text: &str) -> Vec<SystemUpdate> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let (left, right) = line
                .split_once(" -> ")
                .or_else(|| line.split_once(" → "))
                .or_else(|| line.split_once("->"))
                .or_else(|| line.split_once('→'))?;
            let mut left = left.split_whitespace();
            let name = left.next()?.to_owned();
            let old_version = left.next()?.to_owned();
            let new_version = right.split_whitespace().next()?.to_owned();
            Some(SystemUpdate {
                name,
                old_version,
                new_version,
            })
        })
        .collect()
}

pub fn system_updates() -> Result<Vec<SystemUpdate>, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let result = Command::new("timeout")
        .args(["-k", "5", "180", "checkupdates", "--nocolor"])
        .env("CHECKUPDATES_DB", dir.path())
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .output();
    let out = result.map_err(|e| e.to_string())?;
    match out.status.code() {
        Some(0) => Ok(parse_system_updates(&String::from_utf8_lossy(&out.stdout))),
        Some(2) => Ok(Vec::new()),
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
    fn flatpak_icon_uses_local_remote_and_architecture() {
        let path = appstream_icon("--system", "flathub", "org.example.App/x86_64/stable").unwrap();
        assert!(path.ends_with("appstream/flathub/x86_64/active/icons/64x64/org.example.App.png"));
        assert!(appstream_icon("--user", "../x", "org.example.App/x86_64/stable").is_none());
        assert!(appstream_icon("--system", "flathub", "org.example.App/../stable").is_none());
    }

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

    fn target(scope: &str, reference: &str, action: &'static str) -> Target {
        Target {
            scope: scope.into(),
            remote: "flathub".into(),
            reference: reference.into(),
            action,
        }
    }

    #[test]
    fn targets_group_by_installation_and_keep_scopes_distinct() {
        let groups = group_targets(&[
            target("--system", "app/org.example.Same/x86_64/stable", "install"),
            target("--user", "app/org.example.Same/x86_64/stable", "install"),
            target("--user", "app/org.example.Other/x86_64/stable", "update"),
        ]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "--user");
        assert_eq!(groups[0].1.len(), 2);
        assert_eq!(groups[1].0, "--system");
        assert_eq!(groups[1].1.len(), 1);
        assert_eq!(
            group_summary("--user", &groups[0].1),
            "For me: 1 install, 1 update"
        );
        assert_eq!(
            group_summary("--system", &groups[1].1),
            "System-wide: 1 install"
        );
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
    fn installable_packages_carry_one_system_target() {
        let [browse, local] = join_native(
            packages("custom/app 1\n  Installed\nextra/new 2\n  Available"),
            packages("local/app 1\n  Test"),
        );
        let row = browse.iter().find(|r| r.title == "new").unwrap();
        let target = row.target.as_ref().unwrap();
        assert_eq!(target.scope, NATIVE_SCOPE);
        assert_eq!(target.remote, "extra");
        assert_eq!(target.reference, "new");
        assert_eq!(target.action, "install");
        assert!(
            browse
                .iter()
                .find(|r| r.title == "app")
                .unwrap()
                .target
                .is_none()
        );
        assert!(local.iter().all(|r| {
            r.target.is_none()
                && r.removal
                    .as_ref()
                    .is_some_and(|t| t.action == "remove" && t.reference == r.title)
        }));
        assert_eq!(
            group_summary(NATIVE_SCOPE, &[target.clone()]),
            "System packages: 1 install"
        );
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
        let rows = system_updates().unwrap();
        println!("System check: {} rows; {:?}", rows.len(), rows.first());
    }

    #[test]
    fn system_update_rows_keep_names_and_versions() {
        let rows = parse_system_updates(
            "appstream 1.2.3-11 -> 1.2.4-1\n\
             bpf 7.3.9-1 → 7.3.10-1\n\
             \n\
             malformed line\n\
             clang 23.1.7-2 -> 23.1.7-3\n",
        );
        assert_eq!(
            rows,
            vec![
                SystemUpdate {
                    name: "appstream".into(),
                    old_version: "1.2.3-11".into(),
                    new_version: "1.2.4-1".into(),
                },
                SystemUpdate {
                    name: "bpf".into(),
                    old_version: "7.3.9-1".into(),
                    new_version: "7.3.10-1".into(),
                },
                SystemUpdate {
                    name: "clang".into(),
                    old_version: "23.1.7-2".into(),
                    new_version: "23.1.7-3".into(),
                },
            ]
        );
        assert!(parse_system_updates("").is_empty());
    }
}
