//! `org.freedesktop.impl.portal.Email` backend.
//!
//! Builds a strict RFC 6068 `mailto:` URI from the portal options and hands it
//! to the user's default `x-scheme-handler/mailto` application. Fields with
//! control characters (including newlines) are rejected before any URI is
//! produced, so an option value cannot smuggle extra headers.
//!
//! The launcher is injectable so unit and D-Bus tests never start a real mail
//! client. When no handler is configured, a Tupai error notice is shown and
//! the request answers `2` (or `2` immediately on a headless host).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use gtk::prelude::*;
use tupai::TupaiDialog;

use crate::portal::OBJECT_PATH as PORTAL_OBJECT_PATH;

/// Backend interface implemented here.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Email";
/// Interface version matching the Email portal specification.
pub const VERSION: u32 = 4;

/// Response code: the mail client was launched.
pub const RESPONSE_SUCCESS: u32 = 0;
/// Response code: the request could not be completed.
pub const RESPONSE_ERROR: u32 = 2;

/// Introspection data for `org.freedesktop.impl.portal.Email`.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Email">
    <method name="ComposeEmail">
      <arg type="o" name="handle" direction="in"/>
      <arg type="s" name="app_id" direction="in"/>
      <arg type="s" name="parent_window" direction="in"/>
      <arg type="a{sv}" name="options" direction="in"/>
      <arg type="u" name="response" direction="out"/>
      <arg type="a{sv}" name="results" direction="out"/>
    </method>
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;

/// The email fields extracted from the portal options.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EmailRequest {
    /// Single `address` option.
    pub address: Option<String>,
    /// `addresses` option.
    pub addresses: Vec<String>,
    /// `cc` option.
    pub cc: Vec<String>,
    /// `bcc` option.
    pub bcc: Vec<String>,
    /// `subject` option.
    pub subject: String,
    /// `body` option.
    pub body: String,
    /// `activation_token` option, consumed by the portal frontend for focus.
    pub activation_token: Option<String>,
}

impl EmailRequest {
    /// Parses the options vardict without failing on malformed entries.
    #[must_use]
    pub fn parse(options: &HashMap<String, glib::Variant>) -> Self {
        Self {
            address: option_string(options, "address"),
            addresses: option_string_list(options, "addresses"),
            cc: option_string_list(options, "cc"),
            bcc: option_string_list(options, "bcc"),
            subject: option_string(options, "subject").unwrap_or_default(),
            body: option_string(options, "body").unwrap_or_default(),
            activation_token: option_string(options, "activation_token"),
        }
    }

    /// Every recipient in `address` + `addresses` order, trimmed and non-empty.
    #[must_use]
    pub fn recipients(&self) -> Vec<&str> {
        let mut recipients: Vec<&str> = Vec::new();
        if let Some(address) = &self.address {
            let address = address.trim();
            if !address.is_empty() {
                recipients.push(address);
            }
        }
        for address in &self.addresses {
            let address = address.trim();
            if !address.is_empty() {
                recipients.push(address);
            }
        }
        recipients
    }

    /// Builds the `mailto:` URI, or explains why a field is unsafe.
    pub fn mailto_uri(&self) -> Result<String, String> {
        let recipients = self.recipients();
        let cc: Vec<&str> = self
            .cc
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|address| !address.is_empty())
            .collect();
        let bcc: Vec<&str> = self
            .bcc
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|address| !address.is_empty())
            .collect();

        for address in recipients.iter().chain(cc.iter()).chain(bcc.iter()) {
            validate_address(address)?;
        }
        validate_query_value("subject", &self.subject)?;
        validate_query_value("body", &self.body)?;

        let mut uri = String::from("mailto:");
        for (index, address) in recipients.iter().enumerate() {
            if index > 0 {
                uri.push(',');
            }
            push_address(&mut uri, address);
        }

        let mut query: Vec<String> = Vec::new();
        if !cc.is_empty() {
            query.push(format!("cc={}", encoded_address_list(&cc)));
        }
        if !bcc.is_empty() {
            query.push(format!("bcc={}", encoded_address_list(&bcc)));
        }
        if !self.subject.is_empty() {
            query.push(format!("subject={}", encoded_value(&self.subject)));
        }
        if !self.body.is_empty() {
            query.push(format!("body={}", encoded_value(&self.body)));
        }
        if !query.is_empty() {
            uri.push('?');
            uri.push_str(&query.join("&"));
        }
        Ok(uri)
    }
}

fn option_string(options: &HashMap<String, glib::Variant>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|value| value.get::<String>())
        .filter(|value| !value.is_empty())
}

fn option_string_list(options: &HashMap<String, glib::Variant>, key: &str) -> Vec<String> {
    options
        .get(key)
        .and_then(|value| value.get::<Vec<String>>())
        .unwrap_or_default()
}

fn has_unsafe_control(value: &str) -> bool {
    value
        .chars()
        .any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}'))
}

fn validate_address(address: &str) -> Result<(), String> {
    if address.is_empty() {
        return Err("email address is empty".to_string());
    }
    if has_unsafe_control(address) {
        return Err("email address contains control characters".to_string());
    }
    if address.chars().any(char::is_whitespace) {
        return Err("email address contains whitespace".to_string());
    }
    Ok(())
}

fn validate_query_value(field: &str, value: &str) -> Result<(), String> {
    if has_unsafe_control(value) {
        return Err(format!("{field} contains control characters"));
    }
    Ok(())
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn push_percent_encoded(output: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    output.push('%');
    output.push(char::from(HEX[usize::from(byte >> 4)]));
    output.push(char::from(HEX[usize::from(byte & 0x0f)]));
}

/// Encodes a query value, keeping only RFC 3986 unreserved characters.
fn encoded_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if is_unreserved(byte) {
            encoded.push(char::from(byte));
        } else {
            push_percent_encoded(&mut encoded, byte);
        }
    }
    encoded
}

/// Encodes one address, keeping the `@` separator literal.
fn push_address(output: &mut String, address: &str) {
    for byte in address.bytes() {
        if is_unreserved(byte) || byte == b'@' {
            output.push(char::from(byte));
        } else {
            push_percent_encoded(output, byte);
        }
    }
}

fn encoded_address_list(addresses: &[&str]) -> String {
    let mut encoded = String::new();
    for (index, address) in addresses.iter().enumerate() {
        if index > 0 {
            encoded.push(',');
        }
        push_address(&mut encoded, address);
    }
    encoded
}

/// Launches a `mailto:` URI with the user's configured handler.
pub trait MailtoLauncher {
    /// Launches `uri`; the error string is shown in the failure dialog.
    fn launch(&self, uri: &str) -> Result<(), String>;
}

/// The production launcher backed by GIO's default URI handler.
pub struct GioMailtoLauncher;

impl MailtoLauncher for GioMailtoLauncher {
    fn launch(&self, uri: &str) -> Result<(), String> {
        if gio::AppInfo::default_for_uri_scheme("mailto").is_none() {
            return Err(
                "No application is configured for mailto: links. Choose a default mail \
                 client in the desktop settings and try again."
                    .to_string(),
            );
        }
        gio::AppInfo::launch_default_for_uri(uri, None::<&gio::AppLaunchContext>)
            .map_err(|error| error.message().to_string())
    }
}

// --------------------------------------------------------------- lifecycle

struct PendingFailure {
    invocation: gio::DBusMethodInvocation,
    dialog: Option<TupaiDialog>,
}

struct Inner {
    pending: HashMap<String, PendingFailure>,
    theme: Option<tupai::ThemeManager>,
}

#[derive(Clone)]
struct Shared {
    inner: Rc<RefCell<Inner>>,
    launcher: Rc<dyn MailtoLauncher>,
}

/// The exported `org.freedesktop.impl.portal.Email` object.
pub struct EmailService {
    connection: gio::DBusConnection,
    shared: Shared,
    _node: gio::DBusNodeInfo,
    registration: Option<gio::RegistrationId>,
}

impl EmailService {
    /// Registers the Email interface with the production launcher.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        Self::register_with_launcher(connection, Rc::new(GioMailtoLauncher))
    }

    /// Registers the Email interface with an injected launcher.
    ///
    /// Bus tests use this so they never start a real mail client.
    pub fn register_with_launcher(
        connection: &gio::DBusConnection,
        launcher: Rc<dyn MailtoLauncher>,
    ) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("Email XML declares its own interface");

        let shared = Shared {
            inner: Rc::new(RefCell::new(Inner {
                pending: HashMap::new(),
                theme: None,
            })),
            launcher,
        };

        let callback = shared.clone();
        let registration = connection
            .register_object(PORTAL_OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    callback.dispatch(method, parameters, invocation);
                },
            )
            .property(|_connection, _sender, _path, _interface, name| match name {
                "version" => VERSION.to_variant(),
                _ => 0u32.to_variant(),
            })
            .build()?;

        Ok(Self {
            connection: connection.clone(),
            shared,
            _node: node,
            registration: Some(registration),
        })
    }

    /// Number of invocations waiting on a failure notice.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.shared.inner.borrow().pending.len()
    }
}

impl Drop for EmailService {
    fn drop(&mut self) {
        let pending: Vec<PendingFailure> = self
            .shared
            .inner
            .borrow_mut()
            .pending
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        for PendingFailure { invocation, dialog } in pending {
            if let Some(dialog) = dialog {
                dialog.close();
            }
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
        }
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
            "ComposeEmail" => self.compose(&parameters, invocation),
            other => invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("{other} is not implemented"),
            ),
        }
    }

    fn compose(&self, parameters: &glib::Variant, invocation: gio::DBusMethodInvocation) {
        let handle = parameters
            .child_value(0)
            .get::<String>()
            .unwrap_or_default();
        let _app_id = parameters.child_value(1).get::<String>();
        let _parent_window = parameters.child_value(2).get::<String>();
        let options = parameters
            .child_value(3)
            .get::<HashMap<String, glib::Variant>>()
            .unwrap_or_default();

        let request = EmailRequest::parse(&options);
        let uri = match request.mailto_uri() {
            Ok(uri) => uri,
            Err(error) => {
                eprintln!("xdg-desktop-portal-delima: refusing unsafe email request: {error}");
                invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
                return;
            }
        };
        match self.launcher.launch(&uri) {
            Ok(()) => {
                invocation.return_value(Some(&(RESPONSE_SUCCESS, empty_results()).to_variant()));
            }
            Err(error) => self.show_failure(&handle, &error, invocation),
        }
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

    fn show_failure(&self, handle: &str, message: &str, invocation: gio::DBusMethodInvocation) {
        if !self.ensure_gtk() {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }
        if self.inner.borrow().pending.contains_key(handle) {
            invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
            return;
        }

        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Could not open Mail", 420, 260);
        dialog.window().set_modal(true);
        dialog.set_min_size(360, 200);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.set_margin_top(16);
        content.set_margin_bottom(16);
        content.set_margin_start(16);
        content.set_margin_end(16);
        let heading = gtk::Label::new(Some("No mail application is available"));
        heading.set_halign(gtk::Align::Start);
        heading.set_wrap(true);
        heading.add_css_class("heading");
        content.append(&heading);
        let body = gtk::Label::new(Some(message));
        body.set_halign(gtk::Align::Start);
        body.set_wrap(true);
        body.set_xalign(0.0);
        body.set_selectable(true);
        content.append(&body);
        dialog.content().append(&content);

        let close = gtk::Button::with_label("Close");
        close.add_css_class("tupai-secondary");
        dialog.add_action(&close);

        self.inner.borrow_mut().pending.insert(
            handle.to_string(),
            PendingFailure {
                invocation,
                dialog: Some(dialog.clone()),
            },
        );

        let callback = self.clone();
        let path = handle.to_string();
        let click_dialog = dialog.clone();
        close.connect_clicked(move |_| {
            click_dialog.close();
            callback.finish_failure(&path);
        });
        let close_callback = self.clone();
        let close_path = handle.to_string();
        dialog.window().connect_close_request(move |_| {
            close_callback.finish_failure(&close_path);
            glib::Propagation::Proceed
        });
        dialog.present();
    }

    fn finish_failure(&self, handle: &str) {
        let pending = self.inner.borrow_mut().pending.remove(handle);
        let Some(PendingFailure { invocation, dialog }) = pending else {
            return;
        };
        if let Some(dialog) = dialog {
            dialog.close();
        }
        invocation.return_value(Some(&(RESPONSE_ERROR, empty_results()).to_variant()));
    }
}

fn empty_results() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(pairs: &[(&str, glib::Variant)]) -> HashMap<String, glib::Variant> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect()
    }

    #[test]
    fn builds_a_plain_mailto_uri() {
        let request = EmailRequest {
            address: Some("alice@example.com".to_string()),
            ..EmailRequest::default()
        };
        assert_eq!(
            request.mailto_uri().expect("uri"),
            "mailto:alice@example.com"
        );
    }

    #[test]
    fn joins_recipients_and_encodes_cc_bcc_subject_and_body() {
        let request = EmailRequest {
            address: Some(" alice@example.com ".to_string()),
            addresses: vec![
                "bob@example.com".to_string(),
                String::new(),
                "carol+tag@example.com".to_string(),
            ],
            cc: vec!["dave@example.com".to_string()],
            bcc: vec!["eve@example.com".to_string()],
            subject: "Lunch & learn: 100% ready?".to_string(),
            body: "Hello world\nSecond line".to_string(),
            activation_token: Some("token-that-must-not-leak".to_string()),
        };
        let error = request.mailto_uri().expect_err("newlines are rejected");
        assert!(error.contains("body"));

        let request = EmailRequest {
            body: "Hello world".to_string(),
            ..request
        };
        assert_eq!(
            request.mailto_uri().expect("uri"),
            "mailto:alice@example.com,bob@example.com,carol%2Btag@example.com\
             ?cc=dave@example.com&bcc=eve@example.com\
             &subject=Lunch%20%26%20learn%3A%20100%25%20ready%3F\
             &body=Hello%20world"
        );
    }

    #[test]
    fn empty_recipients_and_fields_produce_no_query() {
        let request = EmailRequest::default();
        assert_eq!(request.mailto_uri().expect("uri"), "mailto:");

        let request = EmailRequest {
            address: Some("   ".to_string()),
            addresses: vec!["  ".to_string()],
            ..EmailRequest::default()
        };
        assert_eq!(request.mailto_uri().expect("uri"), "mailto:");
    }

    #[test]
    fn unsafe_control_characters_are_rejected_everywhere() {
        let address = EmailRequest {
            address: Some("alice@example.com\r\nBcc: attacker@example.com".to_string()),
            ..EmailRequest::default()
        };
        assert!(address.mailto_uri().is_err());

        let cc = EmailRequest {
            cc: vec!["ok@example.com\nX-Evil: 1".to_string()],
            ..EmailRequest::default()
        };
        assert!(cc.mailto_uri().is_err());

        let subject = EmailRequest {
            subject: "hello\u{7f}".to_string(),
            ..EmailRequest::default()
        };
        assert!(subject.mailto_uri().is_err());

        let body = EmailRequest {
            body: "line\r\nline".to_string(),
            ..EmailRequest::default()
        };
        assert!(body.mailto_uri().is_err());
    }

    #[test]
    fn whitespace_in_addresses_is_rejected() {
        let request = EmailRequest {
            address: Some("Alice <alice@example.com>".to_string()),
            ..EmailRequest::default()
        };
        assert!(request.mailto_uri().is_err());
    }

    #[test]
    fn encodes_raw_percent_and_non_ascii_bytes() {
        let request = EmailRequest {
            address: Some("alice@example.com".to_string()),
            subject: "100% naïve".to_string(),
            ..EmailRequest::default()
        };
        let uri = request.mailto_uri().expect("uri");
        assert!(uri.contains("subject=100%25%20na%C3%AFve"), "{uri}");
    }

    #[test]
    fn parses_options_including_activation_token() {
        let raw = options(&[
            ("address", "alice@example.com".to_variant()),
            (
                "addresses",
                vec!["bob@example.com".to_string()].to_variant(),
            ),
            ("cc", vec!["cc@example.com".to_string()].to_variant()),
            ("bcc", vec!["bcc@example.com".to_string()].to_variant()),
            ("subject", "Hello".to_variant()),
            ("body", "Body".to_variant()),
            ("activation_token", "abc".to_variant()),
        ]);
        let request = EmailRequest::parse(&raw);
        assert_eq!(request.address.as_deref(), Some("alice@example.com"));
        assert_eq!(request.addresses, vec!["bob@example.com"]);
        assert_eq!(request.cc, vec!["cc@example.com"]);
        assert_eq!(request.bcc, vec!["bcc@example.com"]);
        assert_eq!(request.subject, "Hello");
        assert_eq!(request.body, "Body");
        assert_eq!(request.activation_token.as_deref(), Some("abc"));
        assert_eq!(
            request.recipients(),
            vec!["alice@example.com", "bob@example.com"]
        );
    }

    #[test]
    fn malformed_options_do_not_panic() {
        let raw = options(&[
            ("address", 42u32.to_variant()),
            ("addresses", "not-a-list".to_variant()),
        ]);
        let request = EmailRequest::parse(&raw);
        assert!(request.address.is_none());
        assert!(request.addresses.is_empty());
    }
}
