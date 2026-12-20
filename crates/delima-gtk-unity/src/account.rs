//! `org.freedesktop.impl.portal.Account` backend.
//!
//! `GetUserInformation` resolves the current session user's login name, real
//! name and optional avatar. `org.freedesktop.Accounts` on the system bus is
//! preferred; `/etc/passwd` (and `$HOME/.face`) are the read-only fallback.
//!
//! When the caller supplies a `reason`, a lightweight Tupai confirmation
//! dialog shows the identity that would be shared. Headless calls — or calls
//! without a reason — fulfill the request directly, matching the portal's
//! results contract (`id`, `name`, and optional `image` URI).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gio;
use gtk::gio::prelude::FileExt;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;
use tupai::TupaiDialog;

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Account";
/// Request interface exported while the confirmation dialog is open.
pub const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";
/// Response code: information fulfilled/shared.
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: user cancelled or the request was closed.
pub const RESPONSE_CANCELLED: u32 = 1;
/// Response code: the information could not be produced.
pub const RESPONSE_ERROR: u32 = 2;

/// AccountsService bus name.
const ACCOUNTS_BUS_NAME: &str = "org.freedesktop.Accounts";
/// AccountsService object path.
const ACCOUNTS_OBJECT_PATH: &str = "/org/freedesktop/Accounts";
/// AccountsService manager interface.
const ACCOUNTS_INTERFACE: &str = "org.freedesktop.Accounts";
/// Per-user interface.
const USER_INTERFACE: &str = "org.freedesktop.Accounts.User";
/// Properties interface.
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// Short timeout so a missing AccountsService never stalls the portal.
const ACCOUNTS_TIMEOUT_MS: i32 = 600;

/// Introspection data for `org.freedesktop.impl.portal.Account`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Account">
    <method name="GetUserInformation">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="window" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
  </interface>
</node>"#;

/// Introspection data for `org.freedesktop.impl.portal.Request`.
pub const REQUEST_XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Request">
    <method name="Close"/>
  </interface>
</node>"#;

/// Resolved portal identity for the current user.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserInfo {
    /// Login/user id (`id` result).
    pub id: String,
    /// Real/display name (`name` result).
    pub name: String,
    /// Optional avatar image path (`image` result as a file URI).
    pub image: Option<PathBuf>,
}

/// One parsed `/etc/passwd` entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PasswdEntry {
    /// Login name.
    pub username: String,
    /// Numeric uid.
    pub uid: u32,
    /// GECOS full name (first comma-separated field), empty when absent.
    pub full_name: String,
    /// Home directory, when present.
    pub home: Option<PathBuf>,
}

/// Parses a `/etc/passwd` entry for `username`.
#[must_use]
pub fn parse_passwd_entry(passwd: &str, username: &str) -> Option<PasswdEntry> {
    for line in passwd.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 6 || fields[0] != username {
            continue;
        }
        let uid = fields[2].parse::<u32>().ok()?;
        let full_name = fields[4].split(',').next().unwrap_or("").trim().to_string();
        let home = if fields[5].trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(fields[5].trim()))
        };
        return Some(PasswdEntry {
            username: fields[0].to_string(),
            uid,
            full_name,
            home,
        });
    }
    None
}

/// Parses `org.freedesktop.Accounts.User` `GetAll` properties.
#[must_use]
pub fn parse_accounts_user(properties: &glib::Variant) -> (String, Option<PathBuf>) {
    let dict = glib::VariantDict::new(Some(properties));
    let real_name = dict
        .lookup::<String>("RealName")
        .ok()
        .flatten()
        .unwrap_or_default();
    let image = dict
        .lookup::<String>("IconFile")
        .ok()
        .flatten()
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty() && path.is_file());
    (real_name, image)
}

/// Pure identity assembly from live/system inputs.
///
/// Precedence for the display name: AccountsService `RealName`, `/etc/passwd`
/// GECOS, `glib::real_name`, then the login name. Avatar precedence:
/// AccountsService `IconFile`, then `$HOME/.face` / `$HOME/.face.icon`.
#[must_use]
pub fn build_user_info(
    username: &str,
    real_name: &str,
    passwd: Option<&str>,
    accounts: Option<(&str, Option<&Path>)>,
    home: Option<&Path>,
) -> UserInfo {
    let passwd_entry = passwd.and_then(|text| parse_passwd_entry(text, username));
    let accounts_name = accounts.map(|(name, _)| name.trim()).unwrap_or("");
    let accounts_image = accounts
        .and_then(|(_, image)| image)
        .filter(|path| path.is_file());
    let name = if !accounts_name.is_empty() {
        accounts_name.to_string()
    } else if let Some(entry) = &passwd_entry
        && !entry.full_name.is_empty()
    {
        entry.full_name.clone()
    } else if !real_name.trim().is_empty() {
        real_name.trim().to_string()
    } else {
        username.to_string()
    };
    let home = home
        .map(Path::to_path_buf)
        .or_else(|| passwd_entry.and_then(|entry| entry.home));
    let image = accounts_image.map(Path::to_path_buf).or_else(|| {
        let home = home?;
        [home.join(".face"), home.join(".face.icon")]
            .into_iter()
            .find(|candidate| candidate.is_file())
    });
    UserInfo {
        id: username.to_string(),
        name: if name.is_empty() {
            username.to_string()
        } else {
            name
        },
        image,
    }
}

fn lookup_accounts_service(username: &str) -> Option<(String, Option<PathBuf>)> {
    if username.is_empty() {
        return None;
    }
    let connection = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).ok()?;
    let find_reply_type = glib::VariantTy::new("(o)").ok()?;
    let find_reply = connection
        .call_sync(
            Some(ACCOUNTS_BUS_NAME),
            ACCOUNTS_OBJECT_PATH,
            ACCOUNTS_INTERFACE,
            "FindUserByName",
            Some(&(username,).to_variant()),
            Some(find_reply_type),
            gio::DBusCallFlags::NONE,
            ACCOUNTS_TIMEOUT_MS,
            gio::Cancellable::NONE,
        )
        .ok()?;
    let user_path = find_reply.child_value(0).get::<String>()?;
    let properties_type = glib::VariantTy::new("(a{sv})").ok()?;
    let properties_reply = connection
        .call_sync(
            Some(ACCOUNTS_BUS_NAME),
            &user_path,
            PROPERTIES_INTERFACE,
            "GetAll",
            Some(&(USER_INTERFACE,).to_variant()),
            Some(properties_type),
            gio::DBusCallFlags::NONE,
            ACCOUNTS_TIMEOUT_MS,
            gio::Cancellable::NONE,
        )
        .ok()?;
    Some(parse_accounts_user(&properties_reply.child_value(0)))
}

/// Resolves the current session user's in-memory information.
#[must_use]
pub fn resolve_user_info() -> UserInfo {
    let username = glib::user_name().to_string_lossy().into_owned();
    let real_name = glib::real_name().to_string_lossy().into_owned();
    let passwd = std::fs::read_to_string("/etc/passwd").ok();
    let accounts = lookup_accounts_service(&username);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    build_user_info(
        &username,
        &real_name,
        passwd.as_deref(),
        accounts
            .as_ref()
            .map(|(name, image)| (name.as_str(), image.as_deref())),
        home.as_deref(),
    )
}

/// Builds the portal `results` vardict for `info`.
#[must_use]
pub fn user_info_results(info: &UserInfo) -> HashMap<String, glib::Variant> {
    let mut results = HashMap::new();
    if !info.id.is_empty() {
        results.insert("id".to_string(), info.id.clone().to_variant());
    }
    results.insert("name".to_string(), info.name.clone().to_variant());
    if let Some(image) = &info.image {
        let uri = gio::File::for_path(image).uri();
        if !uri.is_empty() {
            results.insert("image".to_string(), uri.to_string().to_variant());
        }
    }
    results
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

// --------------------------------------------------------------- lifecycle

struct RequestState {
    invocation: Option<gio::DBusMethodInvocation>,
    registration: gio::RegistrationId,
    dialog: Option<TupaiDialog>,
}

struct Inner {
    requests: HashMap<String, RequestState>,
    theme: Option<tupai::ThemeManager>,
}

#[derive(Clone)]
struct Shared {
    inner: Rc<RefCell<Inner>>,
    connection: gio::DBusConnection,
    request_interface: gio::DBusInterfaceInfo,
}

/// The exported `org.freedesktop.impl.portal.Account` object.
pub struct AccountService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    _request_node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl AccountService {
    /// Registers the Account interface on `connection`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("Account XML declares its own interface");
        let request_node = gio::DBusNodeInfo::for_xml(REQUEST_XML)?;
        let request_interface = request_node
            .lookup_interface(REQUEST_INTERFACE)
            .expect("Request XML declares its own interface");
        let shared = Shared {
            inner: Rc::new(RefCell::new(Inner {
                requests: HashMap::new(),
                theme: None,
            })),
            connection: connection.clone(),
            request_interface,
        };
        let callback = shared.clone();
        let registration = connection
            .register_object(PORTAL_OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    callback.dispatch(method, parameters, invocation);
                },
            )
            .build()?;
        Ok(Self {
            connection: connection.clone(),
            shared,
            _node: node,
            _request_node: request_node,
            registration: Some(registration),
        })
    }

    /// Number of pending confirmation requests (for tests and diagnostics).
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.shared.inner.borrow().requests.len()
    }

    /// Cancels every pending confirmation request.
    pub fn shutdown(&self) {
        self.shared.shutdown_all();
    }
}

impl Drop for AccountService {
    fn drop(&mut self) {
        self.shared.shutdown_all();
        if let Some(registration) = self.registration.take() {
            let _ = self.connection.unregister_object(registration);
        }
    }
}

impl Shared {
    fn dispatch(
        &self,
        method: &str,
        parameters: glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        match method {
            "GetUserInformation" => self.get_user_information(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn get_user_information(
        &self,
        parameters: &glib::Variant,
        invocation: gio::DBusMethodInvocation,
    ) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let app_id = parameters
            .child_value(1)
            .get::<String>()
            .unwrap_or_default();
        let _window = parameters.child_value(2).get::<String>();
        let options = parameters
            .child_value(3)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();
        if !glib::Variant::is_object_path(&handle) {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }
        let reason = options
            .get("reason")
            .and_then(|value| value.get::<String>())
            .unwrap_or_default();
        let modal = options
            .get("modal")
            .and_then(|value| value.get::<bool>())
            .unwrap_or(true);
        let info = resolve_user_info();
        if info.id.is_empty() {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }
        if reason.trim().is_empty() || !self.ensure_gtk() {
            invocation.return_value(Some(
                &(RESPONSE_SUCCESS, user_info_results(&info)).to_variant(),
            ));
            return;
        }
        if self.inner.borrow().requests.contains_key(&handle) {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }
        let registration = match self.register_request_object(&handle) {
            Ok(registration) => registration,
            Err(error) => {
                invocation.return_dbus_error(
                    "org.freedesktop.portal.Error.Failed",
                    &format!("could not export request: {error}"),
                );
                return;
            }
        };
        self.inner.borrow_mut().requests.insert(
            handle.clone(),
            RequestState {
                invocation: Some(invocation),
                registration,
                dialog: None,
            },
        );
        self.present_confirmation(&handle, &app_id, &reason, modal, &info);
    }

    fn register_request_object(
        &self,
        request_path: &str,
    ) -> Result<gio::RegistrationId, glib::Error> {
        let callback = self.clone();
        let path = request_path.to_string();
        self.connection
            .register_object(request_path, &self.request_interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, _parameters, invocation| {
                    match method {
                        "Close" => {
                            invocation.return_value(None);
                            callback.close_request(&path);
                        }
                        other => invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            &format!("{other} is not implemented"),
                        ),
                    }
                },
            )
            .build()
    }

    fn ensure_gtk(&self) -> bool {
        if self.inner.borrow().theme.is_none() {
            let Ok(theme) = crate::gtk_runtime::ensure_theme() else {
                return false;
            };
            let mut inner = self.inner.borrow_mut();
            if inner.theme.is_none() {
                inner.theme = Some(theme);
            }
        }
        gtk::gdk::Display::default().is_some()
    }

    fn present_confirmation(
        &self,
        request_path: &str,
        app_id: &str,
        reason: &str,
        modal: bool,
        info: &UserInfo,
    ) {
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Share Your Information", 460, 320);
        dialog.window().set_modal(modal);
        dialog.set_min_size(360, 240);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.set_margin_top(16);
        content.set_margin_bottom(16);
        content.set_margin_start(16);
        content.set_margin_end(16);
        let heading = gtk::Label::new(Some(&format!("Share {app_id} your identity?")));
        heading.add_css_class("tupai-h2");
        heading.set_halign(gtk::Align::Start);
        heading.set_wrap(true);
        content.append(&heading);
        if !reason.trim().is_empty() {
            let reason_label = gtk::Label::new(Some(reason));
            reason_label.set_halign(gtk::Align::Start);
            reason_label.set_wrap(true);
            reason_label.set_selectable(true);
            content.append(&reason_label);
        }
        if let Some(image) = &info.image {
            let picture = gtk::Picture::for_filename(image);
            picture.set_content_fit(gtk::ContentFit::Contain);
            picture.set_size_request(72, 72);
            picture.set_halign(gtk::Align::Start);
            content.append(&picture);
        }
        let identity = gtk::Label::new(Some(&format!("{} ({})", info.name, info.id)));
        identity.set_halign(gtk::Align::Start);
        identity.set_wrap(true);
        identity.set_selectable(true);
        content.append(&identity);
        dialog.content().append(&content);

        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("tupai-secondary");
        let share = gtk::Button::with_label("Share");
        share.add_css_class("tupai-primary");
        dialog.add_action(&cancel);
        dialog.add_action(&share);

        let cancel_callback = self.clone();
        let cancel_path = request_path.to_string();
        cancel.connect_clicked(move |_| {
            cancel_callback.finish_request(&cancel_path, RESPONSE_CANCELLED, empty_results(), true);
        });
        let share_callback = self.clone();
        let share_path = request_path.to_string();
        let results = user_info_results(info);
        share.connect_clicked(move |_| {
            share_callback.finish_request(&share_path, RESPONSE_SUCCESS, results.clone(), true);
        });
        let close_callback = self.clone();
        let close_path = request_path.to_string();
        dialog.window().connect_close_request(move |_| {
            close_callback.finish_request(&close_path, RESPONSE_CANCELLED, empty_results(), false);
            glib::Propagation::Proceed
        });
        let key_callback = self.clone();
        let key_path = request_path.to_string();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_controller, key, _code, _state| {
            if key == gtk::gdk::Key::Escape {
                key_callback.finish_request(&key_path, RESPONSE_CANCELLED, empty_results(), true);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.window().add_controller(keys);

        let stored = {
            let mut inner = self.inner.borrow_mut();
            if let Some(request) = inner.requests.get_mut(request_path) {
                request.dialog = Some(dialog.clone());
                true
            } else {
                false
            }
        };
        if stored {
            dialog.present();
        } else {
            dialog.close();
        }
    }

    fn close_request(&self, request_path: &str) {
        self.finish_request(request_path, RESPONSE_CANCELLED, empty_results(), true);
    }

    fn finish_request(
        &self,
        request_path: &str,
        response: u32,
        results: HashMap<String, glib::Variant>,
        close_ui: bool,
    ) {
        let request = {
            let mut inner = self.inner.borrow_mut();
            inner.requests.remove(request_path)
        };
        let Some(request) = request else {
            return;
        };
        if close_ui && let Some(dialog) = &request.dialog {
            dialog.close();
        }
        let _ = self.connection.unregister_object(request.registration);
        if let Some(invocation) = request.invocation {
            invocation.return_value(Some(&(response, results).to_variant()));
        }
    }

    fn shutdown_all(&self) {
        let requests: Vec<String> = self.inner.borrow().requests.keys().cloned().collect();
        for request in requests {
            self.finish_request(&request, RESPONSE_CANCELLED, empty_results(), true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_path(name: &str) -> PathBuf {
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "delima-account-test-{}-{name}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    #[test]
    fn passwd_entry_parses_gecos_and_home() {
        let passwd = "\
root:x:0:0:root:/root:/bin/bash
alice:x:1000:1000:Alice Example,Office,+1-555:/home/alice:/bin/zsh
";
        let alice = parse_passwd_entry(passwd, "alice").expect("alice");
        assert_eq!(alice.username, "alice");
        assert_eq!(alice.uid, 1000);
        assert_eq!(alice.full_name, "Alice Example");
        assert_eq!(alice.home.as_deref(), Some(Path::new("/home/alice")));
        assert!(parse_passwd_entry(passwd, "missing").is_none());

        let root = parse_passwd_entry(passwd, "root").expect("root");
        assert_eq!(root.full_name, "root");
    }

    #[test]
    fn build_user_info_prefers_accounts_then_passwd_then_real_name() {
        let passwd = "alice:x:1000:1000:Alice Gecos:/home/alice:/bin/sh\n";
        let with_accounts = build_user_info(
            "alice",
            "GLib Name",
            Some(passwd),
            Some(("Accounts Name", None)),
            Some(Path::new("/home/alice")),
        );
        assert_eq!(with_accounts.id, "alice");
        assert_eq!(with_accounts.name, "Accounts Name");

        let with_passwd = build_user_info(
            "alice",
            "GLib Name",
            Some(passwd),
            Some(("", None)),
            Some(Path::new("/home/alice")),
        );
        assert_eq!(with_passwd.name, "Alice Gecos");

        let with_real_name = build_user_info(
            "alice",
            "GLib Name",
            None,
            None,
            Some(Path::new("/home/alice")),
        );
        assert_eq!(with_real_name.name, "GLib Name");

        let fallback = build_user_info("alice", "", None, None, None);
        assert_eq!(fallback.name, "alice");
    }

    #[test]
    fn user_info_results_carry_id_name_and_optional_image_uri() {
        let avatar = temporary_path("avatar.png");
        std::fs::write(&avatar, b"\x89PNG\r\n\x1a\n").expect("write avatar");
        let info = UserInfo {
            id: "alice".to_string(),
            name: "Alice Example".to_string(),
            image: Some(avatar.clone()),
        };
        let results = user_info_results(&info);
        assert_eq!(
            results.get("id").and_then(|value| value.get::<String>()),
            Some("alice".to_string())
        );
        assert_eq!(
            results.get("name").and_then(|value| value.get::<String>()),
            Some("Alice Example".to_string())
        );
        let image = results
            .get("image")
            .and_then(|value| value.get::<String>())
            .expect("image uri");
        assert!(image.starts_with("file://"));
        assert_eq!(
            gio::File::for_uri(&image).path().as_deref(),
            Some(avatar.as_path())
        );

        let no_image = user_info_results(&UserInfo {
            id: "bob".to_string(),
            name: "Bob".to_string(),
            image: None,
        });
        assert!(!no_image.contains_key("image"));

        let _ = std::fs::remove_file(avatar);
    }

    #[test]
    fn face_file_is_used_as_avatar_fallback() {
        let home = temporary_path("home");
        std::fs::create_dir_all(&home).expect("home");
        let face = home.join(".face");
        std::fs::write(&face, b"\x89PNG\r\n\x1a\n").expect("face");
        let info = build_user_info("alice", "Alice", None, None, Some(&home));
        assert_eq!(info.image.as_deref(), Some(face.as_path()));
        let _ = std::fs::remove_dir_all(&home);
    }
}
