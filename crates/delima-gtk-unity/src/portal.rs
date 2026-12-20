//! `org.freedesktop.impl.portal.Settings` backend.
//!
//! The same bus name and object path also export
//! `org.freedesktop.impl.portal.ScreenCast` from [`crate::screencast`].
//! The portal is how sandboxed GTK applications ask the desktop about the
//! color scheme and accent color. This module serves the two namespaces the
//! desktop owns:
//!
//! - `org.freedesktop.appearance` (`color-scheme: u`, `accent-color: (ddd)`,
//!   `contrast: u`), the cross-desktop standard;
//! - `org.gnome.desktop.interface` (`color-scheme: s`, `accent-color: s`), the
//!   GNOME spelling used by unported applications.
//!
//! The value logic is pure and unit-tested; [`PortalService`] only adds the
//! GDBus object registration and `SettingChanged` emission.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::glib::prelude::ToVariant;
use tupai::{AccentColor, Appearance};

/// Well-known bus name owned by the backend.
pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.delima";
/// Object path required by the portal specification.
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
/// Interface exported at [`OBJECT_PATH`].
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Settings";
/// Cross-desktop appearance namespace.
pub const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
/// GNOME's own appearance namespace.
pub const GNOME_NAMESPACE: &str = "org.gnome.desktop.interface";

/// Introspection data for the exported interface.
pub const XML: &str = r#"<node>
  <interface name="org.freedesktop.impl.portal.Settings">
    <method name="Read">
      <arg type="s" name="namespace" direction="in"/>
      <arg type="s" name="key" direction="in"/>
      <arg type="v" name="value" direction="out"/>
    </method>
    <method name="ReadOne">
      <arg type="s" name="namespace" direction="in"/>
      <arg type="s" name="key" direction="in"/>
      <arg type="v" name="value" direction="out"/>
    </method>
    <method name="ReadAll">
      <arg type="as" name="namespaces" direction="in"/>
      <arg type="a{sa{sv}}" name="values" direction="out"/>
    </method>
    <signal name="SettingChanged">
      <arg type="s" name="namespace"/>
      <arg type="s" name="key"/>
      <arg type="v" name="value"/>
    </signal>
  </interface>
</node>"#;

/// Snapshot of the values the portal serves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortalSettings {
    /// `1` = dark, `2` = light (the portal never has "no preference" because
    /// the desktop always resolves a concrete palette).
    color_scheme: u32,
    /// Resolved accent.
    accent: AccentColor,
    /// Contrast preference. DELIMA ships one contrast level.
    contrast: u32,
}

impl PortalSettings {
    /// Builds the portal values from a resolved appearance.
    #[must_use]
    pub fn from_appearance(appearance: &Appearance, dark: bool) -> Self {
        Self {
            color_scheme: if dark { 1 } else { 2 },
            accent: appearance.accent,
            contrast: 0,
        }
    }

    /// Portal `color-scheme` value: `1` dark, `2` light, `0` no preference.
    #[must_use]
    pub fn color_scheme(&self) -> u32 {
        self.color_scheme
    }

    /// Resolved accent.
    #[must_use]
    pub fn accent(&self) -> AccentColor {
        self.accent
    }

    /// `(r, g, b)` in `0.0..=1.0`, the portal's accent representation.
    #[must_use]
    pub fn accent_rgb(&self) -> (f64, f64, f64) {
        (
            f64::from(self.accent.r) / 255.0,
            f64::from(self.accent.g) / 255.0,
            f64::from(self.accent.b) / 255.0,
        )
    }

    /// GNOME's string spelling of the scheme.
    #[must_use]
    pub fn gnome_color_scheme(&self) -> &'static str {
        if self.color_scheme == 1 {
            "prefer-dark"
        } else {
            "default"
        }
    }

    fn entries(&self) -> [(&'static str, &'static str, glib::Variant); 5] {
        [
            (
                APPEARANCE_NAMESPACE,
                "color-scheme",
                glib::Variant::from(self.color_scheme),
            ),
            (
                APPEARANCE_NAMESPACE,
                "accent-color",
                self.accent_rgb().to_variant(),
            ),
            (
                APPEARANCE_NAMESPACE,
                "contrast",
                glib::Variant::from(self.contrast),
            ),
            (
                GNOME_NAMESPACE,
                "color-scheme",
                self.gnome_color_scheme().to_variant(),
            ),
            (
                GNOME_NAMESPACE,
                "accent-color",
                self.accent.to_hex().to_variant(),
            ),
        ]
    }

    /// `Read`/`ReadOne` logic. `None` means the key does not exist.
    #[must_use]
    pub fn read(&self, namespace: &str, key: &str) -> Option<glib::Variant> {
        self.entries()
            .into_iter()
            .find(|(candidate_namespace, candidate_key, _)| {
                *candidate_namespace == namespace && *candidate_key == key
            })
            .map(|(_, _, value)| value)
    }

    /// `ReadAll` logic. An empty `namespaces` list means every namespace.
    #[must_use]
    pub fn read_all(
        &self,
        namespaces: &[String],
    ) -> HashMap<String, HashMap<String, glib::Variant>> {
        let mut values: HashMap<String, HashMap<String, glib::Variant>> = HashMap::new();
        for (namespace, key, value) in self.entries() {
            if namespaces.is_empty() || namespaces.iter().any(|requested| requested == namespace) {
                values
                    .entry(namespace.to_string())
                    .or_default()
                    .insert(key.to_string(), value);
            }
        }
        values
    }

    /// Keys whose value differs from `previous`, for `SettingChanged`.
    #[must_use]
    pub fn changed_from(
        &self,
        previous: &Self,
    ) -> Vec<(&'static str, &'static str, glib::Variant)> {
        let mut changed = Vec::new();
        for (namespace, key, value) in self.entries() {
            if previous.read(namespace, key).as_ref() != Some(&value) {
                changed.push((namespace, key, value));
            }
        }
        changed
    }
}

impl std::fmt::Display for PortalSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} (color-scheme {}, accent {}, contrast {})",
            self.gnome_color_scheme(),
            self.color_scheme,
            self.accent.to_hex(),
            self.contrast
        )
    }
}

enum SettingsReply {
    Value(glib::Variant),
    NotFound(String),
    ReadAll(glib::Variant),
    UnknownMethod,
}

/// The exported GDBus object.
pub struct PortalService {
    connection: gio::DBusConnection,
    /// Owns the introspection data the registration points into.
    _node: gio::DBusNodeInfo,
    settings: Rc<RefCell<PortalSettings>>,
    /// Dropping this unregisters the object.
    _registration: gio::RegistrationId,
}

impl PortalService {
    /// Registers the Settings interface on `connection`.
    pub fn register(connection: &gio::DBusConnection) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let interface = node
            .lookup_interface(INTERFACE)
            .expect("the Settings XML declares its own interface");
        let settings = Rc::new(RefCell::new(PortalSettings::from_appearance(
            &Appearance::default(),
            true,
        )));
        let for_calls = settings.clone();
        let registration = connection
            .register_object(OBJECT_PATH, &interface)
            .method_call(
                move |_connection, _sender, _path, _interface, method, parameters, invocation| {
                    let settings = for_calls.borrow();
                    let reply = match method {
                        "Read" | "ReadOne" => {
                            let namespace = parameters
                                .child_value(0)
                                .get::<String>()
                                .unwrap_or_default();
                            let key = parameters
                                .child_value(1)
                                .get::<String>()
                                .unwrap_or_default();
                            match settings.read(&namespace, &key) {
                                Some(value) => SettingsReply::Value(value),
                                None => SettingsReply::NotFound(format!(
                                    "no such setting: {namespace}.{key}"
                                )),
                            }
                        }
                        "ReadAll" => {
                            let namespaces = parameters
                                .child_value(0)
                                .get::<Vec<String>>()
                                .unwrap_or_default();
                            let values = settings.read_all(&namespaces);
                            // A one-element tuple of the map itself, not of a
                            // boxed `v`: `ReadAll` returns `(a{sa{sv}})`.
                            SettingsReply::ReadAll(glib::Variant::tuple_from_iter([
                                values.to_variant()
                            ]))
                        }
                        _ => SettingsReply::UnknownMethod,
                    };
                    // Never hold the RefCell borrow across a D-Bus reply: a
                    // nested dispatch must be able to read the snapshot.
                    drop(settings);
                    match reply {
                        SettingsReply::Value(value) => {
                            invocation.return_value(Some(&(value,).to_variant()));
                        }
                        SettingsReply::NotFound(message) => {
                            invocation.return_dbus_error(
                                "org.freedesktop.portal.Error.NotFound",
                                &message,
                            );
                        }
                        SettingsReply::ReadAll(parameters) => {
                            invocation.return_value(Some(&parameters));
                        }
                        SettingsReply::UnknownMethod => {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.UnknownMethod",
                                "unknown method",
                            );
                        }
                    }
                },
            )
            .build()?;
        Ok(Self {
            connection: connection.clone(),
            _node: node,
            settings,
            _registration: registration,
        })
    }

    /// Current portal values.
    #[must_use]
    pub fn snapshot(&self) -> PortalSettings {
        self.settings.borrow().clone()
    }

    /// Replaces the served values and emits `SettingChanged` per changed key.
    ///
    /// Returns the `(namespace, key)` pairs that changed.
    pub fn apply(&self, appearance: &Appearance, dark: bool) -> Vec<(String, String)> {
        let next = PortalSettings::from_appearance(appearance, dark);
        let changed = next.changed_from(&self.settings.borrow());
        *self.settings.borrow_mut() = next;
        let mut emitted = Vec::with_capacity(changed.len());
        for (namespace, key, value) in changed {
            let parameters = (namespace, key, value).to_variant();
            if let Err(error) = self.connection.emit_signal(
                None,
                OBJECT_PATH,
                INTERFACE,
                "SettingChanged",
                Some(&parameters),
            ) {
                eprintln!("xdg-desktop-portal-delima: could not emit SettingChanged: {error}");
            }
            emitted.push((namespace.to_string(), key.to_string()));
        }
        emitted
    }
}

#[cfg(test)]
mod tests {
    use super::{APPEARANCE_NAMESPACE, GNOME_NAMESPACE, PortalSettings};
    use gtk::glib::prelude::ToVariant;
    use tupai::{AccentColor, Appearance, ColorScheme};

    fn settings(scheme: ColorScheme, accent: AccentColor, system_dark: bool) -> PortalSettings {
        PortalSettings::from_appearance(
            &Appearance {
                accent,
                color_scheme: scheme,
                ..Appearance::default()
            },
            match scheme {
                ColorScheme::Dark => true,
                ColorScheme::Light => false,
                ColorScheme::System => system_dark,
            },
        )
    }

    #[test]
    fn color_scheme_maps_to_the_portal_enum() {
        assert_eq!(
            settings(ColorScheme::Dark, AccentColor::OCEAN, false).color_scheme(),
            1
        );
        assert_eq!(
            settings(ColorScheme::Light, AccentColor::OCEAN, true).color_scheme(),
            2
        );
        assert_eq!(
            settings(ColorScheme::System, AccentColor::OCEAN, true).color_scheme(),
            1
        );
        assert_eq!(
            settings(ColorScheme::System, AccentColor::OCEAN, false).color_scheme(),
            2
        );
    }

    #[test]
    fn appearance_namespace_uses_portal_types() {
        let values = settings(ColorScheme::Dark, AccentColor::DELIMA, true);
        let scheme = values
            .read(APPEARANCE_NAMESPACE, "color-scheme")
            .expect("color-scheme");
        assert_eq!(scheme.type_().as_str(), "u");
        assert_eq!(scheme.get::<u32>(), Some(1));

        let accent = values
            .read(APPEARANCE_NAMESPACE, "accent-color")
            .expect("accent-color");
        assert_eq!(accent.type_().as_str(), "(ddd)");
        let (r, g, b) = accent.get::<(f64, f64, f64)>().expect("tuple");
        assert!((r - f64::from(0xe1) / 255.0).abs() < f64::EPSILON);
        assert!((g - f64::from(0x1d) / 255.0).abs() < f64::EPSILON);
        assert!((b - f64::from(0x48) / 255.0).abs() < f64::EPSILON);
        assert!((0.0..=1.0).contains(&r));

        let contrast = values
            .read(APPEARANCE_NAMESPACE, "contrast")
            .expect("contrast");
        assert_eq!(contrast.type_().as_str(), "u");
        assert_eq!(contrast.get::<u32>(), Some(0));
    }

    #[test]
    fn gnome_namespace_mirrors_strings() {
        let values = settings(ColorScheme::Dark, AccentColor::VIOLET, true);
        let scheme = values
            .read(GNOME_NAMESPACE, "color-scheme")
            .expect("color-scheme");
        assert_eq!(scheme.type_().as_str(), "s");
        assert_eq!(scheme.get::<String>().as_deref(), Some("prefer-dark"));
        let accent = values
            .read(GNOME_NAMESPACE, "accent-color")
            .expect("accent-color");
        assert_eq!(accent.type_().as_str(), "s");
        assert_eq!(
            accent.get::<String>().as_deref(),
            Some(AccentColor::VIOLET.to_hex().as_str())
        );

        let light = settings(ColorScheme::Light, AccentColor::VIOLET, true);
        assert_eq!(
            light
                .read(GNOME_NAMESPACE, "color-scheme")
                .and_then(|value| value.get::<String>())
                .as_deref(),
            Some("default")
        );
    }

    #[test]
    fn unknown_keys_are_absent() {
        let values = settings(ColorScheme::Dark, AccentColor::OCEAN, true);
        assert!(values.read(APPEARANCE_NAMESPACE, "nonsense").is_none());
        assert!(values.read("org.example.unknown", "color-scheme").is_none());
    }

    #[test]
    fn read_all_returns_the_portal_shape() {
        let values = settings(ColorScheme::Dark, AccentColor::OCEAN, true);
        let all = values.read_all(&[]);
        assert_eq!(all.len(), 2);
        assert_eq!(all[APPEARANCE_NAMESPACE].len(), 3);
        assert_eq!(all[GNOME_NAMESPACE].len(), 2);
        let variant = all.to_variant();
        assert_eq!(variant.type_().as_str(), "a{sa{sv}}");
    }

    #[test]
    fn read_all_filters_requested_namespaces() {
        let values = settings(ColorScheme::Dark, AccentColor::OCEAN, true);
        let filtered = values.read_all(&[GNOME_NAMESPACE.to_string()]);
        assert_eq!(filtered.len(), 1);
        assert!(filtered.contains_key(GNOME_NAMESPACE));
        let unknown = values.read_all(&["org.example.unknown".to_string()]);
        assert!(unknown.is_empty());
    }

    #[test]
    fn changed_from_reports_only_the_difference() {
        let dark = settings(ColorScheme::Dark, AccentColor::OCEAN, true);
        assert!(dark.changed_from(&dark).is_empty());

        let light = settings(ColorScheme::Light, AccentColor::OCEAN, true);
        let changed = light.changed_from(&dark);
        let keys: Vec<_> = changed
            .iter()
            .map(|(namespace, key, _)| (*namespace, *key))
            .collect();
        assert!(keys.contains(&(APPEARANCE_NAMESPACE, "color-scheme")));
        assert!(keys.contains(&(GNOME_NAMESPACE, "color-scheme")));
        assert!(!keys.contains(&(APPEARANCE_NAMESPACE, "accent-color")));

        let accent = settings(ColorScheme::Dark, AccentColor::DELIMA, true);
        let changed = accent.changed_from(&dark);
        assert_eq!(changed.len(), 2);
        assert!(changed.iter().all(|(_, key, _)| *key == "accent-color"));
    }

    #[test]
    fn read_all_variant_round_trips_through_dbus_types() {
        let values = settings(ColorScheme::Dark, AccentColor::OCEAN, true);
        let all = values.read_all(&[]);
        let variant = all.to_variant();
        let decoded =
            variant
                .get::<std::collections::HashMap<
                    String,
                    std::collections::HashMap<String, gtk::glib::Variant>,
                >>()
                .expect("decode");
        assert_eq!(
            decoded[APPEARANCE_NAMESPACE]["color-scheme"].get::<u32>(),
            Some(1)
        );
    }
}
