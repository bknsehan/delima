//! Human user discovery from `/etc/passwd` and avatar lookup.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Default passwd database path.
pub const PASSWD_PATH: &str = "/etc/passwd";

/// Environment variable overriding `/etc/passwd` for tests.
pub const PASSWD_ENV: &str = "DELIMA_PASSWD_PATH";

/// Lowest human user UID on standard Linux/Arch systems.
pub const MIN_HUMAN_UID: u32 = 1000;

/// Highest human user UID (excluding `nobody` at 65534).
pub const MAX_HUMAN_UID: u32 = 60000;

/// System-wide staged avatars readable by the `greeter` user.
pub const SYSTEM_AVATARS_DIR: &str = "/etc/delima/avatars";

/// AccountsService icon directory (usually world-readable `0644` files).
pub const ACCOUNTS_ICONS_DIR: &str = "/var/lib/AccountsService/icons";

/// AccountsService per-user metadata directory (`Icon=` entries).
pub const ACCOUNTS_USERS_DIR: &str = "/var/lib/AccountsService/users";

/// Extensions checked for staged avatars in [`SYSTEM_AVATARS_DIR`].
pub const AVATAR_EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

/// Local staged square PNG avatar shared with the settings Accounts page.
pub const USER_AVATAR_CACHE_RELATIVE: &str = ".config/delima/avatar.png";

/// Traditional local face image fallback.
pub const FACE_FILE_NAME: &str = ".face";

/// A login-capable local user discovered from `/etc/passwd`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserEntry {
    /// UNIX login username.
    pub username: String,
    /// Friendly display name (GECOS primary field, or `username` when blank).
    pub display_name: String,
    /// Numeric UID.
    pub uid: u32,
    /// Home directory path.
    pub home: String,
    /// Login shell path.
    pub shell: String,
}

impl UserEntry {
    /// Label used in the user dropdown.
    #[must_use]
    pub fn label(&self) -> String {
        if self.display_name == self.username {
            self.username.clone()
        } else {
            format!("{} ({})", self.display_name, self.username)
        }
    }

    /// Two-letter (or one-letter) uppercase initials for the avatar badge.
    #[must_use]
    pub fn initials(&self) -> String {
        initials_for(&self.display_name)
    }

    /// Resolves the first readable avatar image for this user using the
    /// production system, AccountsService and home candidate locations.
    #[must_use]
    pub fn avatar_path(&self) -> Option<PathBuf> {
        resolve_avatar_for_home(&self.username, Path::new(&self.home))
    }
}

/// Configurable avatar search roots (tests inject temporary directories so
/// they never read `/var/lib`, `/etc/delima`, or the real `$HOME`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AvatarSearchPaths {
    /// System-staged avatar directories (`<dir>/<username>.<ext>`).
    pub system_avatar_dirs: Vec<PathBuf>,
    /// AccountsService icon directories (`<dir>/<username>`).
    pub accounts_icon_dirs: Vec<PathBuf>,
    /// AccountsService user metadata directories (`Icon=` entries).
    pub accounts_user_dirs: Vec<PathBuf>,
    /// User home directory for `~/.config/delima/avatar.png` and `~/.face`.
    pub home: Option<PathBuf>,
}

impl AvatarSearchPaths {
    /// Production search roots with an optional user home directory.
    #[must_use]
    pub fn production(home: Option<PathBuf>) -> Self {
        Self {
            system_avatar_dirs: vec![PathBuf::from(SYSTEM_AVATARS_DIR)],
            accounts_icon_dirs: vec![PathBuf::from(ACCOUNTS_ICONS_DIR)],
            accounts_user_dirs: vec![PathBuf::from(ACCOUNTS_USERS_DIR)],
            home,
        }
    }

    /// Explicit search roots for deterministic tests.
    #[must_use]
    pub fn custom(
        system_avatar_dir: impl Into<PathBuf>,
        accounts_icon_dir: impl Into<PathBuf>,
        accounts_user_dir: impl Into<PathBuf>,
        home: Option<PathBuf>,
    ) -> Self {
        Self {
            system_avatar_dirs: vec![system_avatar_dir.into()],
            accounts_icon_dirs: vec![accounts_icon_dir.into()],
            accounts_user_dirs: vec![accounts_user_dir.into()],
            home,
        }
    }
}

/// Whether `path` is a regular file this process can read.
///
/// Checking the mode bits as well as opening keeps avatar fallback
/// deterministic even when tests run as root.
#[must_use]
pub fn is_readable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && metadata.permissions().mode() & 0o444 != 0 && fs::File::open(path).is_ok()
}

/// Parses `Icon=...` from AccountsService `/var/lib/AccountsService/users/<user>`.
#[must_use]
pub fn parse_accounts_icon_path(text: &str) -> Option<PathBuf> {
    text.lines().find_map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        if key.trim() != "Icon" {
            return None;
        }
        let value = value.trim();
        (!value.is_empty()).then(|| PathBuf::from(value))
    })
}

/// Resolves the first readable avatar for `username` using `search` roots:
///
/// 1. `/etc/delima/avatars/<username>.{png,jpg,jpeg,webp}`
/// 2. `/var/lib/AccountsService/icons/<username>` then `Icon=` metadata
/// 3. `<home>/.config/delima/avatar.png`, then `<home>/.face`
///
/// Missing or unreadable candidates are skipped.
#[must_use]
pub fn resolve_user_avatar_at(username: &str, search: &AvatarSearchPaths) -> Option<PathBuf> {
    let username = username.trim();
    if username.is_empty()
        || username == "."
        || username == ".."
        || username.contains('/')
        || username.contains('\0')
    {
        return None;
    }

    for dir in &search.system_avatar_dirs {
        for extension in AVATAR_EXTENSIONS {
            let candidate = dir.join(format!("{username}.{extension}"));
            if is_readable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    for dir in &search.accounts_icon_dirs {
        let candidate = dir.join(username);
        if is_readable_file(&candidate) {
            return Some(candidate);
        }
    }

    for dir in &search.accounts_user_dirs {
        let metadata_path = dir.join(username);
        if !is_readable_file(&metadata_path) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&metadata_path) else {
            continue;
        };
        if let Some(icon) = parse_accounts_icon_path(&text)
            && is_readable_file(&icon)
        {
            return Some(icon);
        }
    }

    if let Some(home) = search.home.as_deref() {
        for relative in [USER_AVATAR_CACHE_RELATIVE, FACE_FILE_NAME] {
            let candidate = home.join(relative);
            if is_readable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

/// Production avatar lookup for a known home directory.
#[must_use]
pub fn resolve_avatar_for_home(username: &str, home: &Path) -> Option<PathBuf> {
    let search = AvatarSearchPaths::production(Some(home.to_path_buf()));
    resolve_user_avatar_at(username, &search)
}

/// Looks up a user's home directory from `/etc/passwd` (or `$DELIMA_PASSWD_PATH`).
#[must_use]
pub fn home_for_username(username: &str) -> Option<PathBuf> {
    let path = std::env::var_os(PASSWD_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(PASSWD_PATH).to_path_buf());
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let mut fields = line.split(':');
        let name = fields.next()?;
        if name != username {
            continue;
        }
        let _password = fields.next()?;
        let _uid = fields.next()?;
        let _gid = fields.next()?;
        let _gecos = fields.next()?;
        let home = fields.next()?;
        if !home.trim().is_empty() {
            return Some(PathBuf::from(home.trim()));
        }
    }
    None
}

/// Production avatar lookup for the active session's user (`delima-lock`).
#[must_use]
pub fn resolve_current_user_avatar(username: &str) -> Option<PathBuf> {
    let home = home_for_username(username).or_else(|| {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    resolve_user_avatar_at(username, &AvatarSearchPaths::production(home))
}

/// Computes compact uppercase initials for a user's display name or username.
#[must_use]
pub fn initials_for(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-')
        .filter(|part| !part.is_empty())
        .collect();
    match words.len() {
        0 => "?".to_string(),
        1 => words[0]
            .chars()
            .take(2)
            .flat_map(char::to_uppercase)
            .collect(),
        _ => {
            let first = words[0].chars().next();
            let last = words[words.len() - 1].chars().next();
            [first, last]
                .into_iter()
                .flatten()
                .flat_map(char::to_uppercase)
                .collect()
        }
    }
}

/// Discovers human users, honoring `$DELIMA_PASSWD_PATH` when set.
#[must_use]
pub fn discover_users() -> Vec<UserEntry> {
    let path = std::env::var_os(PASSWD_ENV)
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(PASSWD_PATH).to_path_buf());
    discover_users_from(&path)
}

/// Reads and parses users from `path`.
#[must_use]
pub fn discover_users_from(path: &Path) -> Vec<UserEntry> {
    fs::read_to_string(path)
        .map(|text| parse_passwd(&text))
        .unwrap_or_default()
}

/// Parses `/etc/passwd` content, keeping UID `1000..=60000` with login shells.
#[must_use]
pub fn parse_passwd(text: &str) -> Vec<UserEntry> {
    let mut users = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.splitn(7, ':');
        let (
            Some(username),
            Some(_password),
            Some(uid_str),
            Some(_gid),
            Some(gecos),
            Some(home),
            Some(shell),
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
            continue;
        };

        let username = username.trim();
        if username.is_empty() {
            continue;
        }
        let Ok(uid) = uid_str.trim().parse::<u32>() else {
            continue;
        };
        if !(MIN_HUMAN_UID..=MAX_HUMAN_UID).contains(&uid) {
            continue;
        }
        let shell = shell.trim();
        if is_non_login_shell(shell) {
            continue;
        }
        let display_name = gecos
            .split(',')
            .next()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(username)
            .to_string();

        users.push(UserEntry {
            username: username.to_string(),
            display_name,
            uid,
            home: home.trim().to_string(),
            shell: shell.to_string(),
        });
    }

    users.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
            .then_with(|| a.username.cmp(&b.username))
    });
    users
}

fn is_non_login_shell(shell: &str) -> bool {
    if shell.is_empty() {
        return true;
    }
    let basename = Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell);
    matches!(basename, "nologin" | "false" | "sync" | "halt" | "shutdown")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_system_accounts_and_nologin_shells() {
        let passwd = "\
root:x:0:0:root:/root:/bin/bash
daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
greeter:x:969:969:Greeter User:/var/lib/greetd:/usr/bin/nologin
alice:x:1000:1000:Alice Example,Room 42,,:/home/alice:/bin/zsh
bob:x:1001:1001::/home/bob:/bin/bash
svc:x:1002:1002:Service:/var/empty:/bin/false
locked:x:1003:1003:Locked:/home/locked:/usr/bin/nologin
nobody:x:65534:65534:Kernel Overflow User:/:/usr/bin/nologin
";
        let users = parse_passwd(passwd);
        assert_eq!(users.len(), 2);
        assert_eq!(users[0].username, "alice");
        assert_eq!(users[0].display_name, "Alice Example");
        assert_eq!(users[0].initials(), "AE");
        assert_eq!(users[0].label(), "Alice Example (alice)");
        assert_eq!(users[1].username, "bob");
        assert_eq!(users[1].display_name, "bob");
        assert_eq!(users[1].initials(), "BO");
        assert_eq!(users[1].label(), "bob");
    }

    #[test]
    fn skips_malformed_lines_cleanly() {
        let passwd = "broken:line\n:x:1000:1000::/home/empty:/bin/sh\ncarol:x:notnum:1000::/home/carol:/bin/sh\n";
        assert!(parse_passwd(passwd).is_empty());
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "delima-greeter-avatar-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn avatar_discovery_follows_priority_order_and_falls_back() {
        let root = scratch_dir("order");
        let system = root.join("avatars");
        let icons = root.join("icons");
        let users = root.join("users");
        let home = root.join("home");
        for dir in [&system, &icons, &users, &home] {
            fs::create_dir_all(dir).unwrap();
        }
        let with_icon = home.join(USER_AVATAR_CACHE_RELATIVE);
        fs::create_dir_all(with_icon.parent().unwrap()).unwrap();
        fs::write(&with_icon, b"cache").unwrap();
        let face = home.join(FACE_FILE_NAME);
        fs::write(&face, b"face").unwrap();

        let search = AvatarSearchPaths::custom(&system, &icons, &users, Some(home.clone()));

        // Home cache is the last fallback when no system/service copy exists,
        // and `.face` is only used when the cache is absent.
        assert_eq!(
            resolve_user_avatar_at("alice", &search),
            Some(with_icon.clone())
        );
        fs::remove_file(&with_icon).unwrap();
        assert_eq!(resolve_user_avatar_at("alice", &search), Some(face.clone()));

        // AccountsService `Icon=` metadata beats local home files.
        let icon_meta = root.join("custom-icon.png");
        fs::write(&icon_meta, b"meta").unwrap();
        fs::write(
            users.join("alice"),
            format!("[User]\nIcon={}\n", icon_meta.display()),
        )
        .unwrap();
        assert_eq!(
            resolve_user_avatar_at("alice", &search),
            Some(icon_meta.clone())
        );

        // AccountsService icons/<user> beats the metadata file.
        let accounts_icon = icons.join("alice");
        fs::write(&accounts_icon, b"accounts").unwrap();
        assert_eq!(
            resolve_user_avatar_at("alice", &search),
            Some(accounts_icon.clone())
        );

        // Staged /etc/delima/avatars beats AccountsService.
        let staged_png = system.join("alice.png");
        fs::write(&staged_png, b"staged-png").unwrap();
        assert_eq!(
            resolve_user_avatar_at("alice", &search),
            Some(staged_png.clone())
        );

        // Remaining staged extensions are supported in png/jpg/jpeg/webp order.
        let staged_jpg = system.join("alice.jpg");
        fs::write(&staged_jpg, b"staged-jpg").unwrap();
        fs::remove_file(&staged_png).unwrap();
        assert_eq!(resolve_user_avatar_at("alice", &search), Some(staged_jpg));
        let staged_webp = system.join("alice.webp");
        fs::write(&staged_webp, b"staged-webp").unwrap();
        fs::remove_file(system.join("alice.jpg")).unwrap();
        assert_eq!(resolve_user_avatar_at("alice", &search), Some(staged_webp));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unreadable_avatar_candidates_are_skipped() {
        let root = scratch_dir("unreadable");
        let system = root.join("avatars");
        let icons = root.join("icons");
        let users = root.join("users");
        let home = root.join("home");
        for dir in [&system, &icons, &users, &home] {
            fs::create_dir_all(dir).unwrap();
        }
        let unreadable_staged = system.join("alice.png");
        fs::write(&unreadable_staged, b"staged").unwrap();
        fs::set_permissions(&unreadable_staged, fs::Permissions::from_mode(0o000)).unwrap();

        let unreadable_icon = icons.join("alice");
        fs::write(&unreadable_icon, b"icon").unwrap();
        fs::set_permissions(&unreadable_icon, fs::Permissions::from_mode(0o000)).unwrap();

        let bad_meta_icon = root.join("bad-icon.png");
        fs::write(&bad_meta_icon, b"bad").unwrap();
        fs::set_permissions(&bad_meta_icon, fs::Permissions::from_mode(0o000)).unwrap();
        fs::write(
            users.join("alice"),
            format!("[User]\nIcon={}\n", bad_meta_icon.display()),
        )
        .unwrap();

        let face = home.join(FACE_FILE_NAME);
        fs::write(&face, b"face").unwrap();

        let search = AvatarSearchPaths::custom(&system, &icons, &users, Some(home));
        assert_eq!(resolve_user_avatar_at("alice", &search), Some(face));

        // Invalid usernames never escape into path traversal.
        assert_eq!(resolve_user_avatar_at("../alice", &search), None);
        assert_eq!(resolve_user_avatar_at("", &search), None);

        fs::set_permissions(&unreadable_staged, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&unreadable_icon, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&bad_meta_icon, fs::Permissions::from_mode(0o644)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_accounts_service_icon_key() {
        assert_eq!(
            parse_accounts_icon_path("[User]\nIcon=/var/lib/AccountsService/icons/alice\n"),
            Some(PathBuf::from("/var/lib/AccountsService/icons/alice"))
        );
        assert_eq!(parse_accounts_icon_path("Icon=\n"), None);
        assert_eq!(parse_accounts_icon_path("Other=/tmp/x\n"), None);
    }

    #[test]
    fn user_entry_avatar_path_uses_home_fallback() {
        let root = scratch_dir("entry");
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let face = home.join(FACE_FILE_NAME);
        fs::write(&face, b"face").unwrap();
        let username = format!("avatar-test-{}", std::process::id());
        let user = UserEntry {
            username: username.clone(),
            display_name: "Avatar Test".to_string(),
            uid: 12345,
            home: home.display().to_string(),
            shell: "/bin/bash".to_string(),
        };
        assert_eq!(user.avatar_path(), Some(face));
        let _ = fs::remove_dir_all(&root);
    }
}
