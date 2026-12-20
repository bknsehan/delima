//! Account discovery for the Settings Accounts page.
//!
//! The live backend reads AccountsService (`org.freedesktop.Accounts`) over the
//! system bus through GIO's D-Bus API. Reads are deliberately non-mutating: the
//! page works for an ordinary user with no administrator authorization, and
//! falls back to the local human accounts in `/etc/passwd` when the service is
//! absent, denies access, or returns an incomplete list.
//!
//! Account management mutations (profile photo, display name, account type,
//! account creation and initial credentials) go through AccountsService over
//! the system bus, so polkit authenticates through `delima-polkit-agent`.
//! Mock runs (`delima_system::mock()`) never call the mutation surface.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gtk::gdk_pixbuf::{InterpType, Pixbuf};
use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;

/// AccountsService well-known bus name.
pub const ACCOUNTS_BUS_NAME: &str = "org.freedesktop.Accounts";
/// AccountsService manager object path.
pub const ACCOUNTS_OBJECT_PATH: &str = "/org/freedesktop/Accounts";
/// AccountsService manager interface.
pub const ACCOUNTS_INTERFACE: &str = "org.freedesktop.Accounts";
/// AccountsService per-user interface.
pub const USER_INTERFACE: &str = "org.freedesktop.Accounts.User";
/// Standard D-Bus properties interface.
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// Per-call timeout so a wedged daemon never freezes the settings window.
pub const ACCOUNTS_CALL_TIMEOUT_MS: i32 = 2500;
/// Mutations may wait on a polkit prompt through `delima-polkit-agent`, so
/// they allow a longer timeout and always run off the GTK thread.
pub const ACCOUNTS_MUTATION_TIMEOUT_MS: i32 = 120_000;
/// Local profile photo understood by the shell, greeter and AccountsService.
pub const FACE_FILE_NAME: &str = ".face";
/// Staged square PNG copy shared with the shell profile card.
pub const AVATAR_CACHE_RELATIVE: &str = ".config/delima/avatar.png";
/// Square edge of the normalized profile photo.
pub const AVATAR_SIZE: i32 = 256;

/// Account type reported by AccountsService.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccountType {
    /// Ordinary standard account (`AccountType = 0`).
    Standard,
    /// Administrator account (`AccountType = 1`).
    Administrator,
    /// A value newer AccountsService versions may add.
    Other(i32),
}

impl AccountType {
    /// Converts the raw AccountsService integer.
    #[must_use]
    pub fn from_raw(raw: i32) -> Self {
        match raw {
            0 => Self::Standard,
            1 => Self::Administrator,
            other => Self::Other(other),
        }
    }

    /// Raw AccountsService `AccountType` value (`0` standard, `1` admin).
    #[must_use]
    pub fn raw(&self) -> i32 {
        match self {
            Self::Standard => 0,
            Self::Administrator => 1,
            Self::Other(raw) => *raw,
        }
    }

    /// Human-readable account type.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Standard => "Standard".to_string(),
            Self::Administrator => "Administrator".to_string(),
            Self::Other(raw) => format!("Unknown type ({raw})"),
        }
    }
}

/// One human account as presented by the Accounts page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Account {
    /// UNIX login username.
    pub username: String,
    /// Friendly display name, falling back to the username.
    pub display_name: String,
    /// Numeric UID when the backend provided it.
    pub uid: Option<u64>,
    /// Account type when the backend provided it.
    pub account_type: Option<AccountType>,
    /// Absolute path to the avatar image, when AccountsService provided one.
    pub avatar_path: Option<PathBuf>,
    /// Whether this is the account running the current session.
    pub is_current: bool,
}

impl Account {
    /// Two-letter (or one-letter) initials for the avatar badge.
    #[must_use]
    pub fn initials(&self) -> String {
        delima_greeter::users::initials_for(&self.display_name)
    }

    /// Human-readable account type, when available.
    #[must_use]
    pub fn account_type_label(&self) -> Option<String> {
        self.account_type.as_ref().map(AccountType::label)
    }
}

/// Where the displayed account list came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccountsSource {
    /// Live AccountsService over the system bus.
    AccountsService,
    /// Local `/etc/passwd` fallback after an AccountsService failure.
    LocalFallback,
    /// Static sample data for mocked runs and tests.
    Fixture,
}

/// Explicit condition the page must tell the user about.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccountNotice {
    /// The system bus or AccountsService is not reachable.
    ServiceUnavailable,
    /// AccountsService refused the read (polkit or bus policy).
    PermissionDenied,
    /// `ListCachedUsers` did not name every local human account.
    IncompleteList,
    /// Some individual user properties could not be read.
    PartialDetails,
    /// Another backend failure; the string is the GIO/D-Bus message.
    ReadFailed(String),
}

impl AccountNotice {
    /// User-facing explanation for the notice.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::ServiceUnavailable => "AccountsService is not available on the system bus. Showing local accounts from /etc/passwd; account types and avatars may be unavailable.".to_string(),
            Self::PermissionDenied => "Permission denied while reading AccountsService. Showing the local account list without administrator access; some details may be unavailable.".to_string(),
            Self::IncompleteList => "AccountsService returned an incomplete user list. Missing local accounts were filled in from /etc/passwd.".to_string(),
            Self::PartialDetails => "Some account details could not be read from AccountsService; those entries use local fallback data.".to_string(),
            Self::ReadFailed(detail) => format!(
                "AccountsService could not be read ({detail}). Showing local accounts from /etc/passwd."
            ),
        }
    }
}

/// Result of account discovery for the page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountsSnapshot {
    /// Current login name used to mark the current account.
    pub current_username: String,
    /// Human accounts, current account first.
    pub accounts: Vec<Account>,
    /// Which backend produced the list.
    pub source: AccountsSource,
    /// Explicit backend limitations or failures.
    pub notices: Vec<AccountNotice>,
}

impl AccountsSnapshot {
    /// The account running this session, when one could be determined.
    #[must_use]
    pub fn current(&self) -> Option<&Account> {
        self.accounts.iter().find(|account| account.is_current)
    }

    /// Every other human account.
    pub fn others(&self) -> impl Iterator<Item = &Account> {
        self.accounts.iter().filter(|account| !account.is_current)
    }
}

/// Raw account record before current-account marking and system filtering.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AccountRecord {
    /// UNIX login username.
    pub username: String,
    /// Friendly display name.
    pub display_name: String,
    /// Numeric UID.
    pub uid: Option<u64>,
    /// Account type.
    pub account_type: Option<AccountType>,
    /// Avatar image path.
    pub avatar_path: Option<PathBuf>,
    /// `SystemAccount` property, when reported.
    pub system_account: Option<bool>,
    /// `LocalAccount` property, when reported.
    pub local_account: Option<bool>,
}

impl AccountRecord {
    /// Whether the record should be offered as a human account.
    #[must_use]
    pub fn is_human(&self) -> bool {
        if self.username.trim().is_empty() || self.system_account == Some(true) {
            return false;
        }
        if self.system_account == Some(false) {
            return true;
        }
        // If the backend omitted `SystemAccount`, use the standard Linux
        // human UID range so root and service accounts still stay hidden.
        match self.uid {
            Some(uid) => (u64::from(delima_greeter::users::MIN_HUMAN_UID)
                ..=u64::from(delima_greeter::users::MAX_HUMAN_UID))
                .contains(&uid),
            None => true,
        }
    }
}

/// Current-session identity used to mark the current account.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CurrentUser {
    /// Login name of the current process.
    pub username: String,
    /// GECOS real name of the current process, when available.
    pub real_name: String,
}

/// AccountsService failure, classified for explicit UI handling.
#[derive(Clone, Debug, Eq, PartialEq)]
enum AccountsError {
    ServiceUnavailable,
    PermissionDenied,
    Failed(String),
    Other(String),
}

/// Explicit failure shown inline or in a dialog for account mutations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccountOpError {
    /// The polkit prompt was dismissed or authorization was denied.
    PermissionDenied,
    /// AccountsService is absent from the system bus.
    ServiceUnavailable,
    /// AccountsService reported `Failed` or another backend error.
    Failed(String),
    /// The page's own input validation rejected the request.
    InvalidInput(String),
    /// Local password hashing with `openssl` failed.
    PasswordHashFailed(String),
    /// Mock/preview runs never mutate host accounts or files.
    MockReadOnly,
}

impl AccountOpError {
    /// User-facing explanation for the inline banner or dialog.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::PermissionDenied => {
                "Administrator authorization was denied or dismissed. Approve the policy prompt from delima-polkit-agent and try again.".to_string()
            }
            Self::ServiceUnavailable => {
                "AccountsService is not available on the system bus. Install/start accountsservice to change accounts.".to_string()
            }
            Self::Failed(detail) => format!(
                "AccountsService could not complete the change ({detail})."
            ),
            Self::InvalidInput(detail) => detail.clone(),
            Self::PasswordHashFailed(detail) => {
                format!("The password could not be hashed locally with openssl ({detail}).")
            }
            Self::MockReadOnly => {
                "Preview mode: account changes are disabled and nothing was modified.".to_string()
            }
        }
    }
}

/// Result of updating or removing the current account's profile photo.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AvatarUpdate {
    /// Local profile photo path written or removed (`~/.face`).
    pub face_path: PathBuf,
    /// Whether AccountsService accepted `SetIconFile`.
    pub service_synced: bool,
    /// Non-fatal fallback explanation when only the local file changed.
    pub notice: Option<String>,
}

/// The minimal AccountsService surface, injectable for fixture tests.
trait AccountService {
    fn list_cached_users(&self) -> Result<Vec<String>, AccountsError>;
    fn find_user_by_name(&self, username: &str) -> Result<String, AccountsError>;
    fn user_record(&self, object_path: &str) -> Result<AccountRecord, AccountsError>;

    fn create_user(
        &self,
        _username: &str,
        _fullname: &str,
        _account_type: i32,
    ) -> Result<String, AccountsError> {
        Err(AccountsError::Other(
            "CreateUser is not supported".to_string(),
        ))
    }

    fn set_account_type(
        &self,
        _object_path: &str,
        _account_type: i32,
    ) -> Result<(), AccountsError> {
        Err(AccountsError::Other(
            "SetAccountType is not supported".to_string(),
        ))
    }

    fn set_real_name(&self, _object_path: &str, _real_name: &str) -> Result<(), AccountsError> {
        Err(AccountsError::Other(
            "SetRealName is not supported".to_string(),
        ))
    }

    fn set_password(
        &self,
        _object_path: &str,
        _password_hash: &str,
        _hint: &str,
    ) -> Result<(), AccountsError> {
        Err(AccountsError::Other(
            "SetPassword is not supported".to_string(),
        ))
    }

    fn set_password_mode(&self, _object_path: &str, _mode: i32) -> Result<(), AccountsError> {
        Err(AccountsError::Other(
            "SetPasswordMode is not supported".to_string(),
        ))
    }

    fn set_icon_file(&self, _object_path: &str, _icon_path: &str) -> Result<(), AccountsError> {
        Err(AccountsError::Other(
            "SetIconFile is not supported".to_string(),
        ))
    }
}

/// Live GIO D-Bus AccountsService client.
struct GioAccountService {
    connection: gio::DBusConnection,
}

impl GioAccountService {
    fn connect() -> Result<Self, AccountsError> {
        let connection = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE)
            .map_err(|_| AccountsError::ServiceUnavailable)?;
        Ok(Self { connection })
    }

    fn call(
        &self,
        object_path: &str,
        interface: &str,
        method: &str,
        parameters: Option<&glib::Variant>,
        reply_type: &str,
    ) -> Result<glib::Variant, AccountsError> {
        self.call_with_timeout(
            object_path,
            interface,
            method,
            parameters,
            reply_type,
            ACCOUNTS_CALL_TIMEOUT_MS,
        )
    }

    fn call_with_timeout(
        &self,
        object_path: &str,
        interface: &str,
        method: &str,
        parameters: Option<&glib::Variant>,
        reply_type: &str,
        timeout_ms: i32,
    ) -> Result<glib::Variant, AccountsError> {
        let reply_type = glib::VariantTy::new(reply_type)
            .map_err(|_| AccountsError::Other("invalid D-Bus reply type".to_string()))?;
        self.connection
            .call_sync(
                Some(ACCOUNTS_BUS_NAME),
                object_path,
                interface,
                method,
                parameters,
                Some(reply_type),
                gio::DBusCallFlags::NONE,
                timeout_ms,
                gio::Cancellable::NONE,
            )
            .map_err(|error| classify_error(&error))
    }

    fn call_unit(
        &self,
        object_path: &str,
        interface: &str,
        method: &str,
        parameters: Option<&glib::Variant>,
    ) -> Result<(), AccountsError> {
        self.call_with_timeout(
            object_path,
            interface,
            method,
            parameters,
            "()",
            ACCOUNTS_MUTATION_TIMEOUT_MS,
        )
        .map(drop)
    }
}

impl AccountService for GioAccountService {
    fn list_cached_users(&self) -> Result<Vec<String>, AccountsError> {
        let reply = self.call(
            ACCOUNTS_OBJECT_PATH,
            ACCOUNTS_INTERFACE,
            "ListCachedUsers",
            None,
            "(ao)",
        )?;
        reply.child_value(0).get::<Vec<String>>().ok_or_else(|| {
            AccountsError::Other("ListCachedUsers returned an invalid list".to_string())
        })
    }

    fn find_user_by_name(&self, username: &str) -> Result<String, AccountsError> {
        let parameters = (username,).to_variant();
        let reply = self.call(
            ACCOUNTS_OBJECT_PATH,
            ACCOUNTS_INTERFACE,
            "FindUserByName",
            Some(&parameters),
            "(o)",
        )?;
        reply.child_value(0).get::<String>().ok_or_else(|| {
            AccountsError::Other("FindUserByName returned an invalid path".to_string())
        })
    }

    fn user_record(&self, object_path: &str) -> Result<AccountRecord, AccountsError> {
        let parameters = (USER_INTERFACE,).to_variant();
        let reply = self.call(
            object_path,
            PROPERTIES_INTERFACE,
            "GetAll",
            Some(&parameters),
            "(a{sv})",
        )?;
        Ok(parse_user_properties(&reply.child_value(0)))
    }

    fn create_user(
        &self,
        username: &str,
        fullname: &str,
        account_type: i32,
    ) -> Result<String, AccountsError> {
        let parameters = (username, fullname, account_type).to_variant();
        let reply = self.call_with_timeout(
            ACCOUNTS_OBJECT_PATH,
            ACCOUNTS_INTERFACE,
            "CreateUser",
            Some(&parameters),
            "(o)",
            ACCOUNTS_MUTATION_TIMEOUT_MS,
        )?;
        reply
            .child_value(0)
            .get::<String>()
            .ok_or_else(|| AccountsError::Other("CreateUser returned an invalid path".to_string()))
    }

    fn set_account_type(&self, object_path: &str, account_type: i32) -> Result<(), AccountsError> {
        let parameters = (account_type,).to_variant();
        self.call_unit(
            object_path,
            USER_INTERFACE,
            "SetAccountType",
            Some(&parameters),
        )
    }

    fn set_real_name(&self, object_path: &str, real_name: &str) -> Result<(), AccountsError> {
        let parameters = (real_name,).to_variant();
        self.call_unit(
            object_path,
            USER_INTERFACE,
            "SetRealName",
            Some(&parameters),
        )
    }

    fn set_password(
        &self,
        object_path: &str,
        password_hash: &str,
        hint: &str,
    ) -> Result<(), AccountsError> {
        let parameters = (password_hash, hint).to_variant();
        self.call_unit(
            object_path,
            USER_INTERFACE,
            "SetPassword",
            Some(&parameters),
        )
    }

    fn set_password_mode(&self, object_path: &str, mode: i32) -> Result<(), AccountsError> {
        let parameters = (mode,).to_variant();
        self.call_unit(
            object_path,
            USER_INTERFACE,
            "SetPasswordMode",
            Some(&parameters),
        )
    }

    fn set_icon_file(&self, object_path: &str, icon_path: &str) -> Result<(), AccountsError> {
        let parameters = (icon_path,).to_variant();
        self.call_unit(
            object_path,
            USER_INTERFACE,
            "SetIconFile",
            Some(&parameters),
        )
    }
}

/// Parses an `org.freedesktop.Accounts.User` `GetAll` reply dictionary.
#[must_use]
pub fn parse_user_properties(properties: &glib::Variant) -> AccountRecord {
    let dict = glib::VariantDict::new(Some(properties));
    let username = dict
        .lookup::<String>("UserName")
        .ok()
        .flatten()
        .unwrap_or_default();
    let real_name = dict
        .lookup::<String>("RealName")
        .ok()
        .flatten()
        .unwrap_or_default();
    let display_name = if real_name.trim().is_empty() {
        username.clone()
    } else {
        real_name
    };
    let uid = dict.lookup::<u64>("Uid").ok().flatten();
    let account_type = dict
        .lookup::<i32>("AccountType")
        .ok()
        .flatten()
        .map(AccountType::from_raw);
    let avatar_path = dict
        .lookup::<String>("IconFile")
        .ok()
        .flatten()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from);
    let system_account = dict.lookup::<bool>("SystemAccount").ok().flatten();
    let local_account = dict.lookup::<bool>("LocalAccount").ok().flatten();
    AccountRecord {
        username,
        display_name,
        uid,
        account_type,
        avatar_path,
        system_account,
        local_account,
    }
}

/// Classifies a GIO error from an AccountsService call.
fn classify_error(error: &glib::Error) -> AccountsError {
    let remote = gio::DBusError::remote_error(error);
    let remote = remote.as_ref().map_or("", |name| name.as_str());
    let message = error.message();
    let permission = error.matches(gio::DBusError::AccessDenied)
        || remote.contains("PermissionDenied")
        || remote.contains("AccessDenied")
        || message.contains("PermissionDenied")
        || message.contains("AccessDenied");
    if permission {
        return AccountsError::PermissionDenied;
    }
    let unavailable = error.matches(gio::DBusError::ServiceUnknown)
        || error.matches(gio::DBusError::NameHasNoOwner)
        || error.matches(gio::DBusError::NoServer)
        || remote.contains("ServiceUnknown")
        || remote.contains("NameHasNoOwner")
        || remote.contains("NoServer");
    if unavailable {
        return AccountsError::ServiceUnavailable;
    }
    let failed = remote.ends_with(".Failed") || remote.contains("Error.Failed");
    if failed {
        let prefix = format!("GDBus.Error:{remote}: ");
        let detail = message.strip_prefix(&prefix).unwrap_or(message);
        return AccountsError::Failed(detail.to_string());
    }
    AccountsError::Other(message.to_string())
}

/// Converts a read failure into the notice shown above the account list.
fn notice_for_error(error: &AccountsError) -> AccountNotice {
    match error {
        AccountsError::ServiceUnavailable => AccountNotice::ServiceUnavailable,
        AccountsError::PermissionDenied => AccountNotice::PermissionDenied,
        AccountsError::Failed(detail) | AccountsError::Other(detail) => {
            AccountNotice::ReadFailed(detail.clone())
        }
    }
}

/// Adds a notice once so multiple failed users do not repeat the same line.
fn push_notice(notices: &mut Vec<AccountNotice>, notice: AccountNotice) {
    if !notices.contains(&notice) {
        notices.push(notice);
    }
}

/// Reads the current login name and GECOS real name.
fn current_user() -> CurrentUser {
    let username = glib::user_name().to_string_lossy().into_owned();
    let real_name = glib::real_name().to_string_lossy().into_owned();
    CurrentUser {
        username,
        real_name,
    }
}

/// Local human accounts from `/etc/passwd`, used as a read-only fallback.
fn local_human_records() -> Vec<AccountRecord> {
    delima_greeter::users::discover_users()
        .into_iter()
        .map(|user| AccountRecord {
            username: user.username,
            display_name: user.display_name,
            uid: Some(u64::from(user.uid)),
            account_type: None,
            avatar_path: local_avatar_in(Path::new(&user.home)),
            system_account: Some(false),
            local_account: Some(true),
        })
        .collect()
}

/// Local avatar candidates shared with the shell profile card.
fn local_avatar_in(home: &Path) -> Option<PathBuf> {
    [home.join(FACE_FILE_NAME), home.join(AVATAR_CACHE_RELATIVE)]
        .into_iter()
        .find(|candidate| candidate.is_file())
}

/// Builds the page snapshot from raw records, current identity, and notices.
///
/// System accounts are filtered, duplicate usernames keep the first (service)
/// record, and the current account is always present even when the backend
/// omitted it.
fn snapshot_from_records(
    records: Vec<AccountRecord>,
    current: &CurrentUser,
    source: AccountsSource,
    notices: Vec<AccountNotice>,
) -> AccountsSnapshot {
    let mut by_username: BTreeMap<String, AccountRecord> = BTreeMap::new();
    for record in records {
        if !record.is_human() {
            continue;
        }
        by_username.entry(record.username.clone()).or_insert(record);
    }
    if !current.username.trim().is_empty() && !by_username.contains_key(&current.username) {
        let display_name = if current.real_name.trim().is_empty() {
            current.username.clone()
        } else {
            current.real_name.clone()
        };
        by_username.insert(
            current.username.clone(),
            AccountRecord {
                username: current.username.clone(),
                display_name,
                uid: None,
                account_type: None,
                avatar_path: None,
                system_account: Some(false),
                local_account: Some(true),
            },
        );
    }
    let mut accounts: Vec<Account> = by_username
        .into_values()
        .map(|record| Account {
            is_current: record.username == current.username,
            username: record.username,
            display_name: record.display_name,
            uid: record.uid,
            account_type: record.account_type,
            avatar_path: record.avatar_path,
        })
        .collect();
    if !matches!(source, AccountsSource::Fixture)
        && let Some(account) = accounts.iter_mut().find(|account| account.is_current)
        && let Some(local) = local_avatar_in(&glib::home_dir())
    {
        account.avatar_path = Some(local);
    }
    accounts.sort_by(|left, right| {
        right
            .is_current
            .cmp(&left.is_current)
            .then_with(|| {
                left.display_name
                    .to_ascii_lowercase()
                    .cmp(&right.display_name.to_ascii_lowercase())
            })
            .then_with(|| left.username.cmp(&right.username))
    });
    AccountsSnapshot {
        current_username: current.username.clone(),
        accounts,
        source,
        notices,
    }
}

/// Fallback snapshot built only from local `/etc/passwd` human accounts.
fn fallback_snapshot(
    current: &CurrentUser,
    local: &[AccountRecord],
    notices: Vec<AccountNotice>,
) -> AccountsSnapshot {
    snapshot_from_records(
        local.to_vec(),
        current,
        AccountsSource::LocalFallback,
        notices,
    )
}

/// Fetches one user by name and records any permission/detail failure.
fn find_and_fetch(
    service: &impl AccountService,
    username: &str,
    notices: &mut Vec<AccountNotice>,
) -> Result<Option<AccountRecord>, AccountsError> {
    let path = match service.find_user_by_name(username) {
        Ok(path) => path,
        Err(AccountsError::ServiceUnavailable) => return Err(AccountsError::ServiceUnavailable),
        Err(AccountsError::PermissionDenied) => {
            push_notice(notices, AccountNotice::PermissionDenied);
            return Ok(None);
        }
        Err(AccountsError::Failed(_) | AccountsError::Other(_)) => {
            push_notice(notices, AccountNotice::PartialDetails);
            return Ok(None);
        }
    };
    match service.user_record(&path) {
        Ok(record) => Ok(Some(record)),
        Err(AccountsError::ServiceUnavailable) => Err(AccountsError::ServiceUnavailable),
        Err(AccountsError::PermissionDenied) => {
            push_notice(notices, AccountNotice::PermissionDenied);
            Ok(None)
        }
        Err(AccountsError::Failed(_) | AccountsError::Other(_)) => {
            push_notice(notices, AccountNotice::PartialDetails);
            Ok(None)
        }
    }
}

/// Loads accounts from a service implementation, merging local human accounts
/// when the cached list is incomplete.
fn load_with_service(
    service: &impl AccountService,
    current: &CurrentUser,
    local: &[AccountRecord],
) -> AccountsSnapshot {
    let cached_paths = match service.list_cached_users() {
        Ok(paths) => paths,
        Err(error) => return fallback_snapshot(current, local, vec![notice_for_error(&error)]),
    };

    let mut notices = Vec::new();
    let mut records = Vec::new();
    let mut seen_usernames: HashMap<String, ()> = HashMap::new();
    let mut incomplete = false;

    for path in cached_paths {
        match service.user_record(&path) {
            Ok(record) => {
                if !record.username.trim().is_empty() {
                    seen_usernames.insert(record.username.clone(), ());
                }
                records.push(record);
            }
            Err(AccountsError::ServiceUnavailable) => {
                return fallback_snapshot(current, local, vec![AccountNotice::ServiceUnavailable]);
            }
            Err(AccountsError::PermissionDenied) => {
                push_notice(&mut notices, AccountNotice::PermissionDenied);
                incomplete = true;
            }
            Err(AccountsError::Failed(_) | AccountsError::Other(_)) => {
                push_notice(&mut notices, AccountNotice::PartialDetails);
                incomplete = true;
            }
        }
    }

    // `ListCachedUsers` is explicitly not exhaustive. Resolve the current
    // account when the daemon left it out.
    if !current.username.trim().is_empty() && !seen_usernames.contains_key(&current.username) {
        match find_and_fetch(service, &current.username, &mut notices) {
            Ok(Some(record)) => {
                seen_usernames.insert(record.username.clone(), ());
                records.push(record);
                incomplete = true;
            }
            Ok(None) => {}
            Err(AccountsError::ServiceUnavailable) => {
                return fallback_snapshot(current, local, vec![AccountNotice::ServiceUnavailable]);
            }
            Err(AccountsError::PermissionDenied)
            | Err(AccountsError::Failed(_))
            | Err(AccountsError::Other(_)) => {}
        }
    }

    // Other local human accounts may exist without having logged in yet, so
    // they can be absent from the cached list. Ask for them by name and fall
    // back to the passwd record when AccountsService cannot describe them.
    for local_record in local {
        if local_record.username.trim().is_empty()
            || seen_usernames.contains_key(&local_record.username)
        {
            continue;
        }
        match find_and_fetch(service, &local_record.username, &mut notices) {
            Ok(Some(record)) => {
                seen_usernames.insert(record.username.clone(), ());
                records.push(record);
                incomplete = true;
            }
            Ok(None) => {
                records.push(local_record.clone());
                incomplete = true;
            }
            Err(AccountsError::ServiceUnavailable) => {
                return fallback_snapshot(current, local, vec![AccountNotice::ServiceUnavailable]);
            }
            Err(AccountsError::PermissionDenied)
            | Err(AccountsError::Failed(_))
            | Err(AccountsError::Other(_)) => {}
        }
    }

    if incomplete {
        push_notice(&mut notices, AccountNotice::IncompleteList);
    }
    snapshot_from_records(records, current, AccountsSource::AccountsService, notices)
}

/// Discovers the current account and other human accounts.
///
/// This is the live entry point used by the Settings page. It performs only
/// read-only D-Bus calls and never mutates system account files.
#[must_use]
pub fn load_accounts() -> AccountsSnapshot {
    let current = current_user();
    let local = local_human_records();
    match GioAccountService::connect() {
        Ok(service) => load_with_service(&service, &current, &local),
        Err(error) => fallback_snapshot(&current, &local, vec![notice_for_error(&error)]),
    }
}

fn op_error(error: AccountsError) -> AccountOpError {
    match error {
        AccountsError::ServiceUnavailable => AccountOpError::ServiceUnavailable,
        AccountsError::PermissionDenied => AccountOpError::PermissionDenied,
        AccountsError::Failed(detail) | AccountsError::Other(detail) => {
            AccountOpError::Failed(detail)
        }
    }
}

/// Validates a POSIX-style lowercase login name.
///
/// Pattern: `[a-z_][a-z0-9_-]*`.
pub fn validate_username(username: &str) -> Result<(), String> {
    if username.is_empty() {
        return Err("Username is required.".to_string());
    }
    let mut chars = username.chars();
    let first = chars.next().unwrap_or(' ');
    if !(first.is_ascii_lowercase() || first == '_') {
        return Err(
            "Username must start with a lowercase letter or underscore (a-z, _).".to_string(),
        );
    }
    if !username
        .chars()
        .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-'))
    {
        return Err(
            "Username may contain only lowercase letters, digits, underscores and hyphens \
             (pattern [a-z_][a-z0-9_-]*)."
                .to_string(),
        );
    }
    Ok(())
}

/// Validates and trims a display name for `CreateUser`/`SetRealName`.
pub fn validate_display_name(display_name: &str) -> Result<String, String> {
    let trimmed = display_name.trim();
    if trimmed.is_empty() {
        return Err("Display name is required.".to_string());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Display name must not contain control characters.".to_string());
    }
    Ok(trimmed.to_string())
}

/// Hashes a password locally with `openssl passwd -6 -stdin`.
///
/// The password goes only through the child's stdin pipe: zero bytes in argv,
/// no shell, no logs. The returned bytes are a SHA-512 crypt hash (`$6$…`).
pub fn hash_password_sha512(password: &[u8]) -> Result<Vec<u8>, String> {
    if password.is_empty() {
        return Err("password must not be empty".to_string());
    }
    if password
        .iter()
        .any(|byte| matches!(byte, b'\n' | b'\r' | 0))
    {
        return Err("password must be a single line without control bytes".to_string());
    }
    let mut child = Command::new("openssl")
        .args(["passwd", "-6", "-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start openssl: {error}"))?;
    {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "openssl stdin pipe unavailable".to_string())?;
        stdin
            .write_all(password)
            .and_then(|()| stdin.write_all(b"\n"))
            .map_err(|error| format!("cannot write password to openssl stdin: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("cannot wait for openssl: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            format!("openssl exited with {}", output.status)
        } else {
            detail
        });
    }
    let end = output
        .stdout
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(0, |index| index + 1);
    let hash = output.stdout[..end].to_vec();
    if !hash.starts_with(b"$6$") || !hash.iter().all(u8::is_ascii_graphic) {
        return Err("openssl returned an unexpected password hash".to_string());
    }
    Ok(hash)
}

fn create_account_with_service(
    service: &impl AccountService,
    username: &str,
    display_name: &str,
    account_type: &AccountType,
    mut password: Option<Vec<u8>>,
    password_at_next_login: bool,
) -> Result<String, AccountOpError> {
    let prepared = (|| -> Result<(String, i32, Option<Vec<u8>>), AccountOpError> {
        validate_username(username).map_err(AccountOpError::InvalidInput)?;
        let display_name =
            validate_display_name(display_name).map_err(AccountOpError::InvalidInput)?;
        let account_code = match account_type {
            AccountType::Standard => 0,
            AccountType::Administrator => 1,
            AccountType::Other(raw) => {
                return Err(AccountOpError::InvalidInput(format!(
                    "Unsupported account type ({raw}); choose Standard or Administrator."
                )));
            }
        };
        let hash = if password_at_next_login {
            None
        } else {
            let bytes = password.as_deref().ok_or_else(|| {
                AccountOpError::InvalidInput(
                    "Enter a password or choose to set it at next login.".to_string(),
                )
            })?;
            if bytes.is_empty() {
                return Err(AccountOpError::InvalidInput(
                    "The password must not be empty.".to_string(),
                ));
            }
            Some(hash_password_sha512(bytes).map_err(AccountOpError::PasswordHashFailed)?)
        };
        Ok((display_name, account_code, hash))
    })();
    let (display_name, account_code, mut hash) = match prepared {
        Ok(values) => values,
        Err(error) => {
            if let Some(bytes) = password.as_mut() {
                bytes.fill(0);
            }
            return Err(error);
        }
    };
    if let Some(bytes) = password.as_mut() {
        bytes.fill(0);
    }
    let outcome = (|| -> Result<String, AccountOpError> {
        let path = service
            .create_user(username, &display_name, account_code)
            .map_err(op_error)?;
        if password_at_next_login {
            service.set_password_mode(&path, 1).map_err(op_error)?;
        } else if let Some(bytes) = hash.as_deref() {
            let hash_text = std::str::from_utf8(bytes).map_err(|_| {
                AccountOpError::PasswordHashFailed(
                    "the generated password hash was not valid UTF-8".to_string(),
                )
            })?;
            service
                .set_password(&path, hash_text, "")
                .map_err(op_error)?;
        }
        Ok(path)
    })();
    if let Some(bytes) = hash.as_mut() {
        bytes.fill(0);
    }
    outcome
}

/// Creates a local account through AccountsService.
///
/// With `password_at_next_login == true`, calls `SetPasswordMode(1)`; otherwise
/// hashes `password` locally and calls `SetPassword(hash, "")`. The password
/// vector is zeroed in place before the D-Bus call and the hash after it.
pub fn create_account(
    username: &str,
    display_name: &str,
    account_type: AccountType,
    password: Option<Vec<u8>>,
    password_at_next_login: bool,
) -> Result<String, AccountOpError> {
    if delima_system::mock() {
        if let Some(mut bytes) = password {
            bytes.fill(0);
        }
        return Err(AccountOpError::MockReadOnly);
    }
    let service = match GioAccountService::connect() {
        Ok(service) => service,
        Err(error) => {
            if let Some(mut bytes) = password {
                bytes.fill(0);
            }
            return Err(op_error(error));
        }
    };
    create_account_with_service(
        &service,
        username,
        display_name,
        &account_type,
        password,
        password_at_next_login,
    )
}

fn set_display_name_with_service(
    service: &impl AccountService,
    username: &str,
    display_name: &str,
) -> Result<(), AccountOpError> {
    let display_name = validate_display_name(display_name).map_err(AccountOpError::InvalidInput)?;
    let path = service.find_user_by_name(username).map_err(op_error)?;
    service
        .set_real_name(&path, &display_name)
        .map_err(op_error)
}

/// Changes the current account's display name (`SetRealName`).
pub fn set_display_name(username: &str, display_name: &str) -> Result<(), AccountOpError> {
    if delima_system::mock() {
        return Err(AccountOpError::MockReadOnly);
    }
    let service = GioAccountService::connect().map_err(op_error)?;
    set_display_name_with_service(&service, username, display_name)
}

fn set_account_type_with_service(
    service: &impl AccountService,
    username: &str,
    account_type: &AccountType,
) -> Result<(), AccountOpError> {
    let code = match account_type {
        AccountType::Standard => 0,
        AccountType::Administrator => 1,
        AccountType::Other(raw) => {
            return Err(AccountOpError::InvalidInput(format!(
                "Unsupported account type ({raw}); choose Standard or Administrator."
            )));
        }
    };
    let path = service.find_user_by_name(username).map_err(op_error)?;
    service.set_account_type(&path, code).map_err(op_error)
}

/// Changes an account's type (`SetAccountType(0|1)`).
pub fn set_account_type(username: &str, account_type: AccountType) -> Result<(), AccountOpError> {
    if delima_system::mock() {
        return Err(AccountOpError::MockReadOnly);
    }
    let service = GioAccountService::connect().map_err(op_error)?;
    set_account_type_with_service(&service, username, &account_type)
}

fn square_avatar_pixbuf(source: &Path) -> Result<Pixbuf, String> {
    let pixbuf =
        Pixbuf::from_file(source).map_err(|error| format!("cannot read the image ({error})"))?;
    let width = pixbuf.width();
    let height = pixbuf.height();
    if width <= 0 || height <= 0 {
        return Err("the image has no pixels".to_string());
    }
    let side = width.min(height);
    let square = pixbuf.new_subpixbuf((width - side) / 2, (height - side) / 2, side, side);
    square
        .scale_simple(AVATAR_SIZE, AVATAR_SIZE, InterpType::Bilinear)
        .ok_or_else(|| "the image could not be scaled".to_string())
}

fn save_png_atomic(pixbuf: &Pixbuf, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {} ({error})", parent.display()))?;
    }
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "invalid avatar destination".to_string())?;
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let temp = target.with_file_name(format!(".{name}.{}.{unique}.tmp", std::process::id()));
    if let Err(error) = pixbuf.savev(&temp, "png", &[]) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot write {} ({error})", target.display()));
    }
    if let Err(error) = std::fs::rename(&temp, target) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot replace {} ({error})", target.display()));
    }
    Ok(())
}

/// Square-crops and stages `source` into `~/.config/delima/avatar.png` and
/// `~/.face` under `home`. Pure local file operation (used by tests).
pub fn stage_avatar_from_file(source: &Path, home: &Path) -> Result<(PathBuf, PathBuf), String> {
    let scaled = square_avatar_pixbuf(source)?;
    let face_path = home.join(FACE_FILE_NAME);
    let cache_path = home.join(AVATAR_CACHE_RELATIVE);
    save_png_atomic(&scaled, &cache_path)?;
    save_png_atomic(&scaled, &face_path)?;
    Ok((face_path, cache_path))
}

fn sync_icon_with_service(
    service: &impl AccountService,
    username: &str,
    icon_path: &str,
) -> Result<(), AccountsError> {
    let path = service.find_user_by_name(username)?;
    service.set_icon_file(&path, icon_path)
}

fn avatar_service_notice(
    action: &str,
    face_path: &Path,
    service_synced: bool,
    result: Result<(), AccountsError>,
) -> Option<String> {
    if service_synced {
        return Some(format!(
            "Profile photo {action}; AccountsService icon updated so the login screen shows it."
        ));
    }
    match result {
        Err(AccountsError::ServiceUnavailable) => Some(format!(
            "Profile photo {action}; AccountsService is unavailable, so the login screen will use the local photo at {}.",
            face_path.display()
        )),
        Err(AccountsError::PermissionDenied) => Some(format!(
            "Profile photo {action}; AccountsService authorization was denied, so the login screen may keep the previous icon."
        )),
        Err(AccountsError::Failed(detail) | AccountsError::Other(detail)) => Some(format!(
            "Profile photo {action}; AccountsService could not update the icon ({detail})."
        )),
        Ok(()) => None,
    }
}

/// Stages the selected photo locally and updates AccountsService when possible.
///
/// A denied or absent AccountsService is a non-fatal fallback: the photo is
/// still written to `~/.face` and `~/.config/delima/avatar.png`.
pub fn update_current_avatar(
    source: &Path,
    username: &str,
) -> Result<AvatarUpdate, AccountOpError> {
    if delima_system::mock() {
        return Err(AccountOpError::MockReadOnly);
    }
    let home = glib::home_dir();
    let (face_path, cache_path) = stage_avatar_from_file(source, &home).map_err(|error| {
        AccountOpError::InvalidInput(format!("Could not use the selected photo: {error}"))
    })?;
    let mut update = AvatarUpdate {
        face_path,
        service_synced: false,
        notice: None,
    };
    match GioAccountService::connect() {
        Ok(service) => {
            let cache_text = cache_path.to_string_lossy().into_owned();
            let result = sync_icon_with_service(&service, username, &cache_text);
            update.service_synced = result.is_ok();
            update.notice = avatar_service_notice(
                &format!("saved to {}", update.face_path.display()),
                &update.face_path,
                update.service_synced,
                result,
            );
        }
        Err(error) => {
            update.notice = avatar_service_notice(
                &format!("saved to {}", update.face_path.display()),
                &update.face_path,
                false,
                Err(error),
            );
        }
    }
    Ok(update)
}

/// Removes the local profile photo and clears the AccountsService icon when
/// available.
pub fn remove_current_avatar(username: &str) -> Result<AvatarUpdate, AccountOpError> {
    if delima_system::mock() {
        return Err(AccountOpError::MockReadOnly);
    }
    let home = glib::home_dir();
    let face_path = home.join(FACE_FILE_NAME);
    let cache_path = home.join(AVATAR_CACHE_RELATIVE);
    for path in [&face_path, &cache_path] {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AccountOpError::Failed(format!(
                    "Could not remove {} ({error})",
                    path.display()
                )));
            }
        }
    }
    let mut update = AvatarUpdate {
        face_path,
        service_synced: false,
        notice: None,
    };
    match GioAccountService::connect() {
        Ok(service) => {
            let result = sync_icon_with_service(&service, username, "");
            update.service_synced = result.is_ok();
            update.notice =
                avatar_service_notice("removed", &update.face_path, update.service_synced, result);
        }
        Err(error) => {
            update.notice = avatar_service_notice("removed", &update.face_path, false, Err(error));
        }
    }
    Ok(update)
}

/// Fixture records with two human accounts and one system account to filter.
#[must_use]
pub fn fixture_records() -> Vec<AccountRecord> {
    vec![
        AccountRecord {
            username: "alice".to_string(),
            display_name: "Alice Example".to_string(),
            uid: Some(1000),
            account_type: Some(AccountType::Administrator),
            avatar_path: None,
            system_account: Some(false),
            local_account: Some(true),
        },
        AccountRecord {
            username: "bob".to_string(),
            display_name: "Bob Example".to_string(),
            uid: Some(1001),
            account_type: Some(AccountType::Standard),
            avatar_path: None,
            system_account: Some(false),
            local_account: Some(true),
        },
        AccountRecord {
            username: "greeter".to_string(),
            display_name: "Greeter Service".to_string(),
            uid: Some(969),
            account_type: None,
            avatar_path: None,
            system_account: Some(true),
            local_account: Some(true),
        },
    ]
}

/// Static sample snapshot for mocked runs and widget tests.
#[must_use]
pub fn fixture_snapshot() -> AccountsSnapshot {
    let current = CurrentUser {
        username: "alice".to_string(),
        real_name: "Alice Example".to_string(),
    };
    snapshot_from_records(
        fixture_records(),
        &current,
        AccountsSource::Fixture,
        Vec::new(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockService {
        cached: Result<Vec<String>, AccountsError>,
        find: HashMap<String, Result<String, AccountsError>>,
        records: HashMap<String, Result<AccountRecord, AccountsError>>,
    }

    impl AccountService for MockService {
        fn list_cached_users(&self) -> Result<Vec<String>, AccountsError> {
            self.cached.clone()
        }

        fn find_user_by_name(&self, username: &str) -> Result<String, AccountsError> {
            self.find
                .get(username)
                .cloned()
                .unwrap_or_else(|| Err(AccountsError::Other("not found".to_string())))
        }

        fn user_record(&self, object_path: &str) -> Result<AccountRecord, AccountsError> {
            self.records
                .get(object_path)
                .cloned()
                .unwrap_or_else(|| Err(AccountsError::Other("missing record".to_string())))
        }
    }

    fn current_alice() -> CurrentUser {
        CurrentUser {
            username: "alice".to_string(),
            real_name: "Alice Example".to_string(),
        }
    }

    fn human(
        username: &str,
        display_name: &str,
        account_type: Option<AccountType>,
    ) -> AccountRecord {
        AccountRecord {
            username: username.to_string(),
            display_name: display_name.to_string(),
            uid: Some(1000),
            account_type,
            avatar_path: None,
            system_account: Some(false),
            local_account: Some(true),
        }
    }

    fn user_properties() -> glib::Variant {
        let dict = glib::VariantDict::new(None);
        dict.insert("Uid", 1000u64);
        dict.insert("UserName", "alice");
        dict.insert("RealName", "Alice Example");
        dict.insert("AccountType", 1i32);
        dict.insert("IconFile", "/var/lib/AccountsService/icons/alice");
        dict.insert("SystemAccount", false);
        dict.insert("LocalAccount", true);
        dict.end()
    }

    #[test]
    fn parses_user_properties_and_missing_optional_fields() {
        let record = parse_user_properties(&user_properties());
        assert_eq!(record.username, "alice");
        assert_eq!(record.display_name, "Alice Example");
        assert_eq!(record.uid, Some(1000));
        assert_eq!(record.account_type, Some(AccountType::Administrator));
        assert_eq!(
            record.avatar_path.as_deref(),
            Some(std::path::Path::new("/var/lib/AccountsService/icons/alice"))
        );
        assert_eq!(record.system_account, Some(false));
        assert_eq!(record.local_account, Some(true));

        let minimal = glib::VariantDict::new(None);
        minimal.insert("UserName", "bob");
        let record = parse_user_properties(&minimal.end());
        assert_eq!(record.username, "bob");
        assert_eq!(record.display_name, "bob");
        assert_eq!(record.uid, None);
        assert_eq!(record.account_type, None);
        assert_eq!(record.avatar_path, None);
    }

    #[test]
    fn fixture_has_two_human_accounts_and_filters_the_system_account() {
        let records = fixture_records();
        assert_eq!(records.len(), 3);
        assert!(
            records
                .iter()
                .any(|record| record.system_account == Some(true))
        );

        let snapshot = fixture_snapshot();
        assert_eq!(snapshot.source, AccountsSource::Fixture);
        assert_eq!(snapshot.accounts.len(), 2);
        assert_eq!(snapshot.current().unwrap().username, "alice");
        assert_eq!(snapshot.current().unwrap().initials(), "AE");
        assert_eq!(
            snapshot.current().unwrap().account_type_label().as_deref(),
            Some("Administrator")
        );
        let bob = snapshot.others().next().expect("second human account");
        assert_eq!(bob.username, "bob");
        assert_eq!(bob.initials(), "BE");
        assert_eq!(bob.account_type_label().as_deref(), Some("Standard"));
        assert!(
            snapshot
                .accounts
                .iter()
                .all(|account| account.username != "greeter"),
            "the system account must be filtered out"
        );
    }

    #[test]
    fn current_account_is_added_when_the_cached_list_is_incomplete() {
        let service = MockService {
            cached: Ok(vec!["/org/freedesktop/Accounts/User1001".to_string()]),
            find: HashMap::from([(
                "alice".to_string(),
                Ok("/org/freedesktop/Accounts/User1000".to_string()),
            )]),
            records: HashMap::from([
                (
                    "/org/freedesktop/Accounts/User1001".to_string(),
                    Ok(human("bob", "Bob Example", Some(AccountType::Standard))),
                ),
                (
                    "/org/freedesktop/Accounts/User1000".to_string(),
                    Ok(human(
                        "alice",
                        "Alice Example",
                        Some(AccountType::Administrator),
                    )),
                ),
            ]),
        };
        let snapshot = load_with_service(
            &service,
            &current_alice(),
            &[human("alice", "Alice Example", None)],
        );
        assert_eq!(snapshot.source, AccountsSource::AccountsService);
        assert!(snapshot.notices.contains(&AccountNotice::IncompleteList));
        assert_eq!(snapshot.accounts.len(), 2);
        assert_eq!(snapshot.current().unwrap().username, "alice");
        assert_eq!(snapshot.others().count(), 1);
    }

    #[test]
    fn service_absence_falls_back_with_an_explicit_notice() {
        let service = MockService {
            cached: Err(AccountsError::ServiceUnavailable),
            find: HashMap::new(),
            records: HashMap::new(),
        };
        let local = vec![
            human("alice", "Alice Example", None),
            human("bob", "Bob Example", None),
        ];
        let snapshot = load_with_service(&service, &current_alice(), &local);
        assert_eq!(snapshot.source, AccountsSource::LocalFallback);
        assert_eq!(snapshot.notices, vec![AccountNotice::ServiceUnavailable]);
        assert_eq!(snapshot.accounts.len(), 2);
        assert!(snapshot.current().unwrap().is_current);
        assert!(snapshot.notices.iter().any(|notice| {
            notice
                .message()
                .contains("AccountsService is not available")
        }));
    }

    #[test]
    fn permission_denied_falls_back_with_an_explicit_notice() {
        let service = MockService {
            cached: Err(AccountsError::PermissionDenied),
            find: HashMap::new(),
            records: HashMap::new(),
        };
        let local = vec![human("alice", "Alice Example", None)];
        let snapshot = load_with_service(&service, &current_alice(), &local);
        assert_eq!(snapshot.source, AccountsSource::LocalFallback);
        assert_eq!(snapshot.notices, vec![AccountNotice::PermissionDenied]);
        assert!(snapshot.current().is_some());
        assert!(
            snapshot
                .notices
                .iter()
                .any(|notice| notice.message().contains("Permission denied"))
        );
    }

    #[test]
    fn permission_denied_on_one_user_record_is_explicit_and_keeps_local_data() {
        let service = MockService {
            cached: Ok(vec!["/org/freedesktop/Accounts/User1000".to_string()]),
            find: HashMap::new(),
            records: HashMap::from([(
                "/org/freedesktop/Accounts/User1000".to_string(),
                Err(AccountsError::PermissionDenied),
            )]),
        };
        let local = vec![human("alice", "Alice Example", None)];
        let snapshot = load_with_service(&service, &current_alice(), &local);
        assert_eq!(snapshot.source, AccountsSource::AccountsService);
        assert!(snapshot.notices.contains(&AccountNotice::PermissionDenied));
        assert!(snapshot.notices.contains(&AccountNotice::IncompleteList));
        assert_eq!(snapshot.accounts.len(), 1);
        assert_eq!(snapshot.accounts[0].username, "alice");
    }

    #[test]
    fn system_account_property_filters_the_parsed_record() {
        let dict = glib::VariantDict::new(None);
        dict.insert("UserName", "greeter");
        dict.insert("RealName", "Greeter Service");
        dict.insert("Uid", 969u64);
        dict.insert("SystemAccount", true);
        let record = parse_user_properties(&dict.end());
        assert_eq!(record.system_account, Some(true));
        assert!(!record.is_human());
    }

    #[test]
    fn classifies_dbus_service_and_permission_errors() {
        let permission = gio::DBusError::new_for_dbus_error(
            "org.freedesktop.Accounts.Error.PermissionDenied",
            "not authorized",
        );
        assert_eq!(classify_error(&permission), AccountsError::PermissionDenied);

        let absent = gio::DBusError::new_for_dbus_error(
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "service unknown",
        );
        assert_eq!(classify_error(&absent), AccountsError::ServiceUnavailable);

        let denied =
            gio::DBusError::new_for_dbus_error("org.freedesktop.DBus.Error.AccessDenied", "denied");
        assert_eq!(classify_error(&denied), AccountsError::PermissionDenied);
    }

    #[test]
    fn account_type_maps_standard_administrator_and_unknown_values() {
        assert_eq!(AccountType::from_raw(0), AccountType::Standard);
        assert_eq!(AccountType::from_raw(1), AccountType::Administrator);
        assert_eq!(AccountType::from_raw(7), AccountType::Other(7));
        assert_eq!(AccountType::Other(7).label(), "Unknown type (7)");
        assert_eq!(AccountType::Standard.raw(), 0);
        assert_eq!(AccountType::Administrator.raw(), 1);
        assert_eq!(AccountType::Other(7).raw(), 7);
    }

    #[derive(Default)]
    struct RecordingService {
        calls: std::cell::RefCell<Vec<String>>,
        fail_step: Option<&'static str>,
    }

    impl RecordingService {
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl AccountService for RecordingService {
        fn list_cached_users(&self) -> Result<Vec<String>, AccountsError> {
            Ok(Vec::new())
        }

        fn find_user_by_name(&self, username: &str) -> Result<String, AccountsError> {
            self.calls
                .borrow_mut()
                .push(format!("FindUserByName:{username}"));
            if self.fail_step == Some("find") {
                return Err(AccountsError::PermissionDenied);
            }
            Ok("/org/freedesktop/Accounts/User1001".to_string())
        }

        fn user_record(&self, _object_path: &str) -> Result<AccountRecord, AccountsError> {
            Ok(AccountRecord::default())
        }

        fn create_user(
            &self,
            username: &str,
            fullname: &str,
            account_type: i32,
        ) -> Result<String, AccountsError> {
            self.calls
                .borrow_mut()
                .push(format!("CreateUser:{username}:{fullname}:{account_type}"));
            if self.fail_step == Some("create") {
                return Err(AccountsError::PermissionDenied);
            }
            Ok("/org/freedesktop/Accounts/User1002".to_string())
        }

        fn set_account_type(
            &self,
            object_path: &str,
            account_type: i32,
        ) -> Result<(), AccountsError> {
            self.calls
                .borrow_mut()
                .push(format!("SetAccountType:{object_path}:{account_type}"));
            if self.fail_step == Some("type") {
                return Err(AccountsError::Failed("boom".to_string()));
            }
            Ok(())
        }

        fn set_real_name(&self, object_path: &str, real_name: &str) -> Result<(), AccountsError> {
            self.calls
                .borrow_mut()
                .push(format!("SetRealName:{object_path}:{real_name}"));
            Ok(())
        }

        fn set_password(
            &self,
            object_path: &str,
            password_hash: &str,
            hint: &str,
        ) -> Result<(), AccountsError> {
            self.calls
                .borrow_mut()
                .push(format!("SetPassword:{object_path}:{password_hash}:{hint}"));
            Ok(())
        }

        fn set_password_mode(&self, object_path: &str, mode: i32) -> Result<(), AccountsError> {
            self.calls
                .borrow_mut()
                .push(format!("SetPasswordMode:{object_path}:{mode}"));
            Ok(())
        }

        fn set_icon_file(&self, object_path: &str, icon_path: &str) -> Result<(), AccountsError> {
            self.calls
                .borrow_mut()
                .push(format!("SetIconFile:{object_path}:{icon_path}"));
            Ok(())
        }
    }

    #[test]
    fn validates_usernames_and_display_names() {
        assert!(validate_username("alice").is_ok());
        assert!(validate_username("_svc-1").is_ok());
        assert!(validate_username("a").is_ok());
        assert!(validate_username("").is_err());
        assert!(validate_username("1alice").is_err());
        assert!(validate_username("Alice").is_err());
        assert!(validate_username("bad name").is_err());
        assert!(validate_username("alice!").is_err());

        assert_eq!(
            validate_display_name("  Alice Example  ").unwrap(),
            "Alice Example"
        );
        assert!(validate_display_name("   ").is_err());
        assert!(validate_display_name("Bad\nName").is_err());
    }

    #[test]
    fn hashes_passwords_with_openssl_stdin_only() {
        let hash = hash_password_sha512(b"correct horse").expect("openssl passwd -6 -stdin");
        assert!(hash.starts_with(b"$6$"));
        assert!(hash.iter().all(u8::is_ascii_graphic));
        assert!(!hash.windows(12).any(|window| window == b"correct horse"));
        assert!(hash_password_sha512(b"").is_err());
        assert!(hash_password_sha512(b"line\nbreak").is_err());
    }

    #[test]
    fn creates_account_with_next_login_password_mode() {
        let service = RecordingService::default();
        let path = create_account_with_service(
            &service,
            "alice",
            "Alice Example",
            &AccountType::Administrator,
            None,
            true,
        )
        .expect("create");
        assert_eq!(path, "/org/freedesktop/Accounts/User1002");
        assert_eq!(
            service.calls(),
            vec![
                "CreateUser:alice:Alice Example:1".to_string(),
                "SetPasswordMode:/org/freedesktop/Accounts/User1002:1".to_string(),
            ]
        );
    }

    #[test]
    fn creates_account_with_hashed_password_and_zeroes_plaintext() {
        let service = RecordingService::default();
        let mut password = b"secret-password".to_vec();
        let path = create_account_with_service(
            &service,
            "alice",
            "Alice Example",
            &AccountType::Standard,
            Some(std::mem::take(&mut password)),
            false,
        )
        .expect("create");
        assert_eq!(path, "/org/freedesktop/Accounts/User1002");
        let calls = service.calls();
        assert_eq!(calls[0], "CreateUser:alice:Alice Example:0");
        assert!(calls[1].starts_with("SetPassword:/org/freedesktop/Accounts/User1002:$6$"));
        assert!(calls[1].ends_with(":"));
        assert!(!calls.iter().any(|call| call.contains("secret-password")));
    }

    #[test]
    fn invalid_create_input_and_permission_errors_are_explicit() {
        let service = RecordingService::default();
        let error = create_account_with_service(
            &service,
            "Bad Name",
            "Bad",
            &AccountType::Standard,
            None,
            true,
        )
        .expect_err("invalid username");
        assert!(matches!(error, AccountOpError::InvalidInput(_)));
        assert!(service.calls().is_empty());

        let denied = RecordingService {
            fail_step: Some("create"),
            ..Default::default()
        };
        let error = create_account_with_service(
            &denied,
            "alice",
            "Alice",
            &AccountType::Standard,
            None,
            true,
        )
        .expect_err("permission denied");
        assert_eq!(error, AccountOpError::PermissionDenied);
        assert!(error.message().contains("authorization was denied"));

        let missing_password = create_account_with_service(
            &service,
            "alice",
            "Alice",
            &AccountType::Standard,
            None,
            false,
        )
        .expect_err("password required");
        assert!(matches!(missing_password, AccountOpError::InvalidInput(_)));
    }

    #[test]
    fn display_name_and_account_type_mutations_use_user_path() {
        let service = RecordingService::default();
        set_display_name_with_service(&service, "alice", "  Alice Renamed  ").expect("rename");
        set_account_type_with_service(&service, "alice", &AccountType::Standard).expect("standard");
        set_account_type_with_service(&service, "alice", &AccountType::Administrator)
            .expect("administrator");
        assert_eq!(
            service.calls(),
            vec![
                "FindUserByName:alice".to_string(),
                "SetRealName:/org/freedesktop/Accounts/User1001:Alice Renamed".to_string(),
                "FindUserByName:alice".to_string(),
                "SetAccountType:/org/freedesktop/Accounts/User1001:0".to_string(),
                "FindUserByName:alice".to_string(),
                "SetAccountType:/org/freedesktop/Accounts/User1001:1".to_string(),
            ]
        );
    }

    #[test]
    fn failed_dbus_errors_map_to_failed_and_permission_denied() {
        let failed = gio::DBusError::new_for_dbus_error(
            "org.freedesktop.Accounts.Error.Failed",
            "user already exists",
        );
        assert_eq!(
            classify_error(&failed),
            AccountsError::Failed("user already exists".to_string())
        );
        let denied = RecordingService {
            fail_step: Some("find"),
            ..Default::default()
        };
        assert_eq!(
            set_display_name_with_service(&denied, "alice", "Alice").unwrap_err(),
            AccountOpError::PermissionDenied
        );
        let failed_type = RecordingService {
            fail_step: Some("type"),
            ..Default::default()
        };
        let error =
            set_account_type_with_service(&failed_type, "alice", &AccountType::Administrator)
                .unwrap_err();
        assert_eq!(error, AccountOpError::Failed("boom".to_string()));
    }

    #[test]
    fn avatar_staging_square_crops_and_writes_both_files() {
        let base = std::env::temp_dir().join(format!(
            "delima-settings-avatar-stage-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let source = base.join("source.png");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let pixbuf = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 300, 180)
            .expect("source pixbuf");
        pixbuf.fill(0x336699ff);
        pixbuf.savev(&source, "png", &[]).expect("source png");

        let (face, cache) = stage_avatar_from_file(&source, &home).expect("stage avatar");
        assert_eq!(face, home.join(FACE_FILE_NAME));
        assert_eq!(cache, home.join(AVATAR_CACHE_RELATIVE));
        for path in [&face, &cache] {
            let staged = Pixbuf::from_file(path).expect("staged png");
            assert_eq!(staged.width(), AVATAR_SIZE);
            assert_eq!(staged.height(), AVATAR_SIZE);
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
