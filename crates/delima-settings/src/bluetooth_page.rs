//! Bluetooth page: BlueZ adapters, pairing, connections and nearby devices.
//!
//! Live state comes from `org.bluez` over the system bus through GIO. The
//! page exports an `org.bluez.Agent1` object, registers it with
//! `org.bluez.AgentManager1` and shows pairing confirmations / PIN / passkey
//! prompts through [`TupaiDialog`]. Audio devices are left to
//! PipeWire/WirePlumber: [`Device1.Connect`] is enough for WirePlumber to
//! create the A2DP/HFP endpoints, and a shortcut points at the Audio page.
//!
//! Mock runs render realistic sample data and never touch `org.bluez`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

use delima_system::bluetooth::{
    self, ADAPTER_INTERFACE, AGENT_INTERFACE, AGENT_MANAGER_INTERFACE, AGENT_MANAGER_PATH,
    BLUEZ_SERVICE, BluetoothDevice, BluetoothObject, BluetoothSnapshot, BluetoothStatus,
    BluetoothValue, DEVICE_INTERFACE, OBJECT_MANAGER_INTERFACE, PROPERTIES_INTERFACE,
    PropertyMap, RadioBlock,
};
use gtk::gio;
use gtk::glib::{self, prelude::ToVariant};
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Entry, Image, Orientation, Stack, Spinner};
use tupai::{style, TupaiCard, TupaiDialog, TupaiHeaderBar, TupaiSwitch, TupaiWindow};

use crate::ui::{card, heading, label, padded, row};

/// Timeout for quick adapter/device calls.
const PAGE_CALL_TIMEOUT_MS: i32 = 10_000;
/// Pairing can wait for the user to type a code on the remote device.
const PAIR_TIMEOUT_MS: i32 = 120_000;
/// Connecting can take a few seconds while profiles settle.
const CONNECT_TIMEOUT_MS: i32 = 60_000;
/// Object path of the agent this process exports on the system bus.
const AGENT_PATH: &str = "/io/delima/DelimaSettings/BluetoothAgent";

/// `org.bluez.Agent1` interface exported for BlueZ pairing prompts.
const AGENT_XML: &str = r#"
<node>
  <interface name="org.bluez.Agent1">
    <method name="Release"/>
    <method name="RequestPinCode">
      <arg type="o" name="device" direction="in"/>
      <arg type="s" name="pincode" direction="out"/>
    </method>
    <method name="DisplayPinCode">
      <arg type="o" name="device" direction="in"/>
      <arg type="s" name="pincode" direction="in"/>
    </method>
    <method name="RequestPasskey">
      <arg type="o" name="device" direction="in"/>
      <arg type="u" name="passkey" direction="out"/>
    </method>
    <method name="DisplayPasskey">
      <arg type="o" name="device" direction="in"/>
      <arg type="u" name="passkey" direction="in"/>
      <arg type="q" name="entered" direction="in"/>
    </method>
    <method name="RequestConfirmation">
      <arg type="o" name="device" direction="in"/>
      <arg type="u" name="passkey" direction="in"/>
    </method>
    <method name="RequestAuthorization">
      <arg type="o" name="device" direction="in"/>
    </method>
    <method name="AuthorizeService">
      <arg type="o" name="device" direction="in"/>
      <arg type="s" name="uuid" direction="in"/>
    </method>
    <method name="Cancel"/>
  </interface>
</node>
"#;

/// Builds the Bluetooth page.
pub(crate) fn build(window: &TupaiWindow, stack: &Stack) -> GtkBox {
    let status = Rc::new(RefCell::new(BluetoothStatus::Ready));
    let backend = Backend::detect(window, Rc::clone(&status));
    let audio_nav = Some((stack.clone(), window.header().clone()));
    let parent: &gtk::Window = window.window().upcast_ref();
    let (root, page) = build_page(backend, status, parent.downgrade(), audio_nav);
    retain_page_state_until_destroy(&root, &page.inner);
    if let Backend::Live(live) = &page.inner.backend {
        let live = Rc::clone(live);
        window.window().connect_close_request(move |_| {
            live.cleanup();
            glib::Propagation::Proceed
        });
    }
    root
}

/// What this host can do, decided once when the page is built.
enum Backend {
    /// Live `org.bluez` over the system bus.
    Live(Rc<LiveBackend>),
    /// Mocked run: sample data and no host mutation.
    Fixture(&'static str),
    /// The system bus itself could not be reached.
    Unavailable(String),
}

impl Backend {
    fn detect(window: &TupaiWindow, status: Rc<RefCell<BluetoothStatus>>) -> Self {
        if delima_system::mock() {
            return Self::Fixture("Mocked run: no org.bluez D-Bus call is sent to the host.");
        }
        match gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
            Ok(connection) => {
                let parent: &gtk::Window = window.window().upcast_ref();
                Self::Live(LiveBackend::new(connection, status, parent.downgrade()))
            }
            Err(error) => Self::Unavailable(format!(
                "Could not connect to the system bus: {error}"
            )),
        }
    }
}

/// Objects cached from `org.bluez` plus local availability flags.
#[derive(Default)]
struct LiveModel {
    objects: BTreeMap<String, BluetoothObject>,
    radio_block: RadioBlock,
    loaded: bool,
    needs_reload: bool,
    service_missing: bool,
    load_error: Option<String>,
}

impl LiveModel {
    fn snapshot(&self) -> BluetoothSnapshot {
        BluetoothSnapshot::from_objects(self.objects.values())
    }

    fn replace_objects(&mut self, objects: BTreeMap<String, BTreeMap<String, PropertyMap>>) {
        self.objects = objects
            .into_iter()
            .map(|(path, interfaces)| {
                let object = BluetoothObject {
                    path: path.clone(),
                    interfaces,
                };
                (path, object)
            })
            .collect();
    }

    fn add_interfaces(&mut self, path: &str, interfaces: BTreeMap<String, PropertyMap>) {
        let object = self
            .objects
            .entry(path.to_string())
            .or_insert_with(|| BluetoothObject {
                path: path.to_string(),
                interfaces: BTreeMap::new(),
            });
        for (interface, properties) in interfaces {
            object.interfaces.insert(interface, properties);
        }
    }

    fn remove_interfaces(&mut self, path: &str, interfaces: &[String]) {
        let empty = if let Some(object) = self.objects.get_mut(path) {
            for interface in interfaces {
                object.interfaces.remove(interface);
            }
            object.interfaces.is_empty()
        } else {
            false
        };
        if empty {
            self.objects.remove(path);
        }
        if interfaces
            .iter()
            .any(|interface| interface == ADAPTER_INTERFACE)
        {
            let prefix = format!("{path}/");
            self.objects
                .retain(|candidate, _| !candidate.starts_with(&prefix));
        }
    }

    fn update_properties(&mut self, path: &str, interface: &str, changed: &PropertyMap) -> bool {
        let Some(object) = self.objects.get_mut(path) else {
            return false;
        };
        let Some(properties) = object.interfaces.get_mut(interface) else {
            return false;
        };
        bluetooth::apply_property_changes(properties, changed);
        true
    }
}

/// Live BlueZ backend: D-Bus connection, subscriptions and agent state.
struct LiveBackend {
    connection: gio::DBusConnection,
    model: Rc<RefCell<LiveModel>>,
    status: Rc<RefCell<BluetoothStatus>>,
    parent: glib::WeakRef<gtk::Window>,
    on_change: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    subscriptions: RefCell<Vec<gio::SignalSubscription>>,
    agent: Rc<RefCell<Option<AgentHandle>>>,
    active_prompt: Rc<RefCell<Option<ActivePrompt>>>,
    in_flight: Cell<bool>,
    agent_registering: Cell<bool>,
    agent_attempted: Cell<bool>,
}

impl LiveBackend {
    fn new(
        connection: gio::DBusConnection,
        status: Rc<RefCell<BluetoothStatus>>,
        parent: glib::WeakRef<gtk::Window>,
    ) -> Rc<Self> {
        let backend = Rc::new(Self {
            connection,
            model: Rc::new(RefCell::new(LiveModel::default())),
            status,
            parent,
            on_change: Rc::new(RefCell::new(None)),
            subscriptions: RefCell::new(Vec::new()),
            agent: Rc::new(RefCell::new(None)),
            active_prompt: Rc::new(RefCell::new(None)),
            in_flight: Cell::new(false),
            agent_registering: Cell::new(false),
            agent_attempted: Cell::new(false),
        });
        backend.subscribe();
        backend
    }

    fn subscribe(&self) {
        let model = Rc::clone(&self.model);
        let notify = Rc::clone(&self.on_change);

        let added = self.connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(OBJECT_MANAGER_INTERFACE),
            Some("InterfacesAdded"),
            Some("/"),
            None,
            gio::DBusSignalFlags::NONE,
            {
                let model = Rc::clone(&model);
                let notify = Rc::clone(&notify);
                move |signal| {
                    if let Some((path, interfaces)) = parse_interfaces_added(signal.parameters) {
                        model.borrow_mut().add_interfaces(&path, interfaces);
                        fire(&notify);
                    }
                }
            },
        );
        self.subscriptions.borrow_mut().push(added);

        let removed = self.connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(OBJECT_MANAGER_INTERFACE),
            Some("InterfacesRemoved"),
            Some("/"),
            None,
            gio::DBusSignalFlags::NONE,
            {
                let model = Rc::clone(&model);
                let notify = Rc::clone(&notify);
                move |signal| {
                    if let Some((path, interfaces)) = parse_interfaces_removed(signal.parameters) {
                        model.borrow_mut().remove_interfaces(&path, &interfaces);
                        fire(&notify);
                    }
                }
            },
        );
        self.subscriptions.borrow_mut().push(removed);

        let changed = self.connection.subscribe_to_signal(
            Some(BLUEZ_SERVICE),
            Some(PROPERTIES_INTERFACE),
            Some("PropertiesChanged"),
            None,
            None,
            gio::DBusSignalFlags::NONE,
            {
                let model = Rc::clone(&model);
                let notify = Rc::clone(&notify);
                move |signal| {
                    if let Some((interface, properties)) = parse_properties_changed(signal.parameters) {
                        let updated = model.borrow_mut().update_properties(
                            signal.object_path,
                            &interface,
                            &properties,
                        );
                        if !updated {
                            model.borrow_mut().needs_reload = true;
                        }
                        fire(&notify);
                    }
                }
            },
        );
        self.subscriptions.borrow_mut().push(changed);

        let owner = self.connection.subscribe_to_signal(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            Some(BLUEZ_SERVICE),
            gio::DBusSignalFlags::NONE,
            {
                let model = Rc::clone(&model);
                let notify = Rc::clone(&notify);
                let agent = Rc::clone(&self.agent);
                let active = Rc::clone(&self.active_prompt);
                move |signal| {
                    cancel_active(&active, AgentReply::Canceled);
                    let old_agent = agent.borrow_mut().take();
                    if let Some(old_agent) = old_agent {
                        let _ = signal.connection.unregister_object(old_agent.registration);
                    }
                    {
                        let mut model = model.borrow_mut();
                        model.objects.clear();
                        model.loaded = true;
                        model.needs_reload = true;
                        model.service_missing = false;
                        model.load_error = None;
                    }
                    fire(&notify);
                }
            },
        );
        self.subscriptions.borrow_mut().push(owner);
    }

    fn snapshot(&self) -> BluetoothSnapshot {
        self.model.borrow().snapshot()
    }

    fn radio_block(&self) -> RadioBlock {
        self.model.borrow().radio_block
    }

    fn set_radio_block(&self, block: RadioBlock) {
        self.model.borrow_mut().radio_block = block;
    }

    fn loaded(&self) -> bool {
        self.model.borrow().loaded
    }

    fn load_error(&self) -> Option<String> {
        self.model.borrow().load_error.clone()
    }

    fn take_needs_reload(&self) -> bool {
        let mut model = self.model.borrow_mut();
        let needs = model.needs_reload;
        model.needs_reload = false;
        needs
    }

    fn should_retry(&self) -> bool {
        if self.in_flight.get() {
            return false;
        }
        let model = self.model.borrow();
        !model.loaded || model.service_missing
    }

    fn reset_agent_attempt(&self) {
        self.agent_attempted.set(false);
    }

    fn set_on_change(&self, callback: impl Fn() + 'static) {
        *self.on_change.borrow_mut() = Some(Rc::new(callback));
    }

    fn refresh(self: &Rc<Self>) {
        if self.in_flight.replace(true) {
            // A signal arrived while GetManagedObjects was in flight. Keep the
            // dirty flag so the completion handler runs another read instead
            // of discarding it (e.g. BlueZ name appears mid-call).
            self.model.borrow_mut().needs_reload = true;
            return;
        }
        let connection = self.connection.clone();
        let model = Rc::clone(&self.model);
        let notify = Rc::clone(&self.on_change);
        let weak_self = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let reply_type = glib::VariantTy::new("(a{oa{sa{sv}}})").ok();
            let result = connection
                .call_future(
                    Some(BLUEZ_SERVICE),
                    "/",
                    OBJECT_MANAGER_INTERFACE,
                    "GetManagedObjects",
                    None,
                    reply_type,
                    gio::DBusCallFlags::NONE,
                    5_000,
                )
                .await;
            let block = bluetooth::probe_rfkill_block();
            let reload = {
                let mut model = model.borrow_mut();
                model.loaded = true;
                model.radio_block = block;
                match result {
                    Ok(reply) => {
                        model.load_error = None;
                        model.service_missing = false;
                        let objects = parse_managed_objects(&reply);
                        model.replace_objects(objects);
                    }
                    Err(error) => {
                        let missing = error.matches(gio::DBusError::ServiceUnknown)
                            || error.matches(gio::DBusError::NameHasNoOwner)
                            || error.matches(gio::DBusError::NoServer);
                        if missing {
                            model.objects.clear();
                            model.load_error = None;
                            model.service_missing = true;
                        } else {
                            model.service_missing = false;
                            model.load_error = Some(format!(
                                "Could not read Bluetooth state: {}",
                                describe_error(&error)
                            ));
                        }
                    }
                }
                std::mem::take(&mut model.needs_reload)
            };
            if let Some(live) = weak_self.upgrade() {
                live.in_flight.set(false);
                if reload {
                    live.refresh();
                }
            }
            fire(&notify);
        });
    }

    fn ensure_agent(self: &Rc<Self>) {
        if self.agent_registering.get() || self.agent.borrow().is_some() || self.agent_attempted.get()
        {
            return;
        }
        let has_adapter = {
            let model = self.model.borrow();
            model
                .objects
                .values()
                .any(|object| object.interfaces.contains_key(ADAPTER_INTERFACE))
        };
        if !has_adapter || self.radio_block().is_blocked() {
            return;
        }
        self.agent_attempted.set(true);
        self.agent_registering.set(true);
        let backend = Rc::clone(self);
        glib::spawn_future_local(async move {
            let task = Rc::clone(&backend);
            Self::register_agent_task(task).await;
            backend.agent_registering.set(false);
        });
    }

    async fn register_agent_task(backend: Rc<Self>) {
        let node = match gio::DBusNodeInfo::for_xml(AGENT_XML) {
            Ok(node) => node,
            Err(error) => {
                backend.report_agent_failure(&format!("invalid agent description: {error}"));
                return;
            }
        };
        let Some(interface) = node.lookup_interface(AGENT_INTERFACE) else {
            backend.report_agent_failure("agent interface missing");
            return;
        };
        let active = Rc::clone(&backend.active_prompt);
        let status = Rc::clone(&backend.status);
        let notify = Rc::clone(&backend.on_change);
        let model = Rc::clone(&backend.model);
        let parent = backend.parent.clone();
        let registration = match backend
            .connection
            .register_object(AGENT_PATH, &interface)
            .method_call(
                move |_connection,
                      _sender,
                      _object_path,
                      interface_name,
                      method,
                      params,
                      invocation| {
                    if interface_name != Some(AGENT_INTERFACE) {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownInterface",
                            "Unknown interface",
                        );
                        return;
                    }
                    handle_agent_method(
                        method,
                        &params,
                        invocation,
                        &model,
                        &status,
                        &notify,
                        &active,
                        &parent,
                    );
                },
            )
            .build()
        {
            Ok(registration) => registration,
            Err(error) => {
                backend.report_agent_failure(&format!("could not export pairing agent: {error}"));
                return;
            }
        };

        let Ok(agent_path) = glib::variant::ObjectPath::try_from(AGENT_PATH) else {
            let _ = backend.connection.unregister_object(registration);
            backend.report_agent_failure("invalid agent object path");
            return;
        };
        let params = (agent_path, "KeyboardDisplay").to_variant();
        if let Err(message) = call_bluez(
            &backend.connection,
            AGENT_MANAGER_PATH,
            AGENT_MANAGER_INTERFACE,
            "RegisterAgent",
            Some(&params),
            None,
            5_000,
        )
        .await
        {
            let _ = backend.connection.unregister_object(registration);
            backend.report_agent_failure(&message);
            return;
        }
        let Ok(agent_path) = glib::variant::ObjectPath::try_from(AGENT_PATH) else {
            let _ = backend.connection.unregister_object(registration);
            backend.report_agent_failure("invalid agent object path");
            return;
        };
        let params = (agent_path,).to_variant();
        if let Err(message) = call_bluez(
            &backend.connection,
            AGENT_MANAGER_PATH,
            AGENT_MANAGER_INTERFACE,
            "RequestDefaultAgent",
            Some(&params),
            None,
            5_000,
        )
        .await
        {
            if let Ok(agent_path) = glib::variant::ObjectPath::try_from(AGENT_PATH) {
                let params = (agent_path,).to_variant();
                let _ = call_bluez(
                    &backend.connection,
                    AGENT_MANAGER_PATH,
                    AGENT_MANAGER_INTERFACE,
                    "UnregisterAgent",
                    Some(&params),
                    None,
                    2_000,
                )
                .await;
            }
            let _ = backend.connection.unregister_object(registration);
            backend.report_agent_failure(&format!(
                "could not become the default pairing agent: {message}"
            ));
            return;
        }
        *backend.agent.borrow_mut() = Some(AgentHandle {
            path: AGENT_PATH.to_string(),
            registration,
            _node: node,
        });
    }

    fn report_agent_failure(&self, message: &str) {
        *self.status.borrow_mut() =
            BluetoothStatus::Failed(format!("Bluetooth pairing agent unavailable: {message}"));
        fire(&self.on_change);
    }

    fn cleanup(&self) {
        cancel_active(&self.active_prompt, AgentReply::Canceled);
        if let Some(agent) = self.agent.borrow_mut().take() {
            if let Ok(path) = glib::variant::ObjectPath::try_from(agent.path.as_str()) {
                let params = (path,).to_variant();
                let _ = self.connection.call_sync(
                    Some(BLUEZ_SERVICE),
                    AGENT_MANAGER_PATH,
                    AGENT_MANAGER_INTERFACE,
                    "UnregisterAgent",
                    Some(&params),
                    None,
                    gio::DBusCallFlags::NONE,
                    1_000,
                    gio::Cancellable::NONE,
                );
            }
            let _ = self.connection.unregister_object(agent.registration);
        }
        self.subscriptions.borrow_mut().clear();
        self.on_change.borrow_mut().take();
    }
}

/// Keeps the exported agent object and `DBusNodeInfo` alive while registered.
struct AgentHandle {
    path: String,
    registration: gio::RegistrationId,
    _node: gio::DBusNodeInfo,
}

/// A pairing prompt currently shown to the user.
struct ActivePrompt {
    dialog: TupaiDialog,
    abort: Rc<dyn Fn(AgentReply)>,
}

/// Reply shape sent back to BlueZ for an agent request.
enum AgentReply {
    Unit,
    Text(String),
    Passkey(u32),
    Rejected,
    Canceled,
}

/// Input requested by a pairing prompt.
#[derive(Clone, Copy)]
enum PromptInput {
    None,
    PinCode,
    Passkey,
}

fn fire(slot: &Rc<RefCell<Option<Rc<dyn Fn()>>>>) {
    let callback = slot.borrow().clone();
    if let Some(callback) = callback {
        callback();
    }
}

fn property_set_params(interface: &str, name: &str, value: glib::Variant) -> glib::Variant {
    // `ToVariant` boxes a `Variant` into the `v` slot of `(ssv)`.
    (interface, name, value).to_variant()
}

fn describe_error(error: &glib::Error) -> String {
    let remote = gio::DBusError::remote_error(error);
    let name = remote.as_ref().map_or("", |name| name.as_str());
    let message = error.message();
    let prefix = format!("GDBus.Error:{name}: ");
    let detail = if name.is_empty() {
        message
    } else {
        message.strip_prefix(&prefix).unwrap_or(message)
    };
    bluetooth::describe_bluez_error(name, detail)
}

async fn call_bluez(
    connection: &gio::DBusConnection,
    object_path: &str,
    interface: &str,
    method: &str,
    parameters: Option<&glib::Variant>,
    reply_type: Option<&glib::VariantTy>,
    timeout_ms: i32,
) -> Result<glib::Variant, String> {
    connection
        .call_future(
            Some(BLUEZ_SERVICE),
            object_path,
            interface,
            method,
            parameters,
            reply_type,
            gio::DBusCallFlags::NONE,
            timeout_ms,
        )
        .await
        .map_err(|error| describe_error(&error))
}

fn property_value_from_variant(value: &glib::Variant) -> BluetoothValue {
    if value.type_().as_str() == "v"
        && let Some(inner) = value.as_variant()
    {
        return property_value_from_variant(&inner);
    }
    if let Some(value) = value.get::<bool>() {
        BluetoothValue::Bool(value)
    } else if let Some(value) = value.str() {
        BluetoothValue::String(value.to_string())
    } else if let Some(value) = value.get::<u8>() {
        BluetoothValue::U8(value)
    } else if let Some(value) = value.get::<i16>() {
        BluetoothValue::I16(value)
    } else if let Some(value) = value.get::<u16>() {
        BluetoothValue::U16(value)
    } else if let Some(value) = value.get::<u32>() {
        BluetoothValue::U32(value)
    } else if let Some(value) = value.get::<u64>() {
        BluetoothValue::U64(value)
    } else if let Some(value) = value.get::<Vec<String>>() {
        BluetoothValue::StringList(value)
    } else {
        BluetoothValue::Other
    }
}

fn parse_properties_dict(dict: &glib::Variant) -> PropertyMap {
    let mut properties = PropertyMap::new();
    for entry in dict.iter() {
        let Some(key) = entry
            .try_child_value(0)
            .and_then(|value| value.str().map(str::to_string))
        else {
            continue;
        };
        let Some(value) = entry.try_child_value(1) else {
            continue;
        };
        properties.insert(key, property_value_from_variant(&value));
    }
    properties
}

fn parse_interface_map(dict: &glib::Variant) -> BTreeMap<String, PropertyMap> {
    let mut interfaces = BTreeMap::new();
    for entry in dict.iter() {
        let Some(name) = entry
            .try_child_value(0)
            .and_then(|value| value.str().map(str::to_string))
        else {
            continue;
        };
        let Some(properties) = entry.try_child_value(1) else {
            continue;
        };
        interfaces.insert(name, parse_properties_dict(&properties));
    }
    interfaces
}

fn parse_managed_objects(reply: &glib::Variant) -> BTreeMap<String, BTreeMap<String, PropertyMap>> {
    let mut objects = BTreeMap::new();
    let Some(root) = reply.try_child_value(0) else {
        return objects;
    };
    for entry in root.iter() {
        let Some(path) = entry
            .try_child_value(0)
            .and_then(|value| value.str().map(str::to_string))
        else {
            continue;
        };
        let Some(interfaces) = entry.try_child_value(1) else {
            continue;
        };
        objects.insert(path, parse_interface_map(&interfaces));
    }
    objects
}

fn parse_interfaces_added(params: &glib::Variant) -> Option<(String, BTreeMap<String, PropertyMap>)> {
    let path = params.try_child_value(0)?.str()?.to_string();
    let interfaces = params.try_child_value(1)?;
    Some((path, parse_interface_map(&interfaces)))
}

fn parse_interfaces_removed(params: &glib::Variant) -> Option<(String, Vec<String>)> {
    let path = params.try_child_value(0)?.str()?.to_string();
    let interfaces = params.try_child_value(1)?;
    Some((
        path,
        interfaces
            .iter()
            .filter_map(|value| value.str().map(str::to_string))
            .collect(),
    ))
}

fn parse_properties_changed(params: &glib::Variant) -> Option<(String, PropertyMap)> {
    let interface = params.try_child_value(0)?.str()?.to_string();
    let changed = params.try_child_value(1)?;
    Some((interface, parse_properties_dict(&changed)))
}

fn param_string(params: &glib::Variant, index: usize) -> String {
    params
        .try_child_value(index)
        .and_then(|value| value.str().map(str::to_string))
        .unwrap_or_default()
}

fn param_u32(params: &glib::Variant, index: usize) -> Option<u32> {
    params.try_child_value(index).and_then(|value| value.get::<u32>())
}

fn param_u16(params: &glib::Variant, index: usize) -> Option<u16> {
    params.try_child_value(index).and_then(|value| value.get::<u16>())
}

fn device_name_from_path(path: &str) -> String {
    let tail = path.rsplit('/').next().unwrap_or(path);
    if let Some(hex) = tail.strip_prefix("dev_") {
        hex.replace('_', ":")
    } else {
        path.to_string()
    }
}

fn device_display_name(model: &Rc<RefCell<LiveModel>>, path: &str) -> String {
    let model = model.borrow();
    if let Some(object) = model.objects.get(path) {
        if let Some(device) = object.device() {
            return device.display_name().to_string();
        }
        if let Some(adapter) = object.adapter() {
            return adapter.display_name().to_string();
        }
    }
    device_name_from_path(path)
}

fn finish_invocation(
    slot: &Rc<RefCell<Option<gio::DBusMethodInvocation>>>,
    reply: AgentReply,
) {
    let Some(invocation) = slot.borrow_mut().take() else {
        return;
    };
    match reply {
        AgentReply::Unit => invocation.return_value(Some(&().to_variant())),
        AgentReply::Text(text) => invocation.return_value(Some(&(text,).to_variant())),
        AgentReply::Passkey(passkey) => invocation.return_value(Some(&(passkey,).to_variant())),
        AgentReply::Rejected => {
            invocation.return_dbus_error("org.bluez.Error.Rejected", "Pairing rejected")
        }
        AgentReply::Canceled => {
            invocation.return_dbus_error("org.bluez.Error.Canceled", "Pairing canceled")
        }
    }
}

fn prompt_active(active: &Rc<RefCell<Option<ActivePrompt>>>) -> bool {
    active.borrow().is_some()
}

fn cancel_active(active: &Rc<RefCell<Option<ActivePrompt>>>, reply: AgentReply) {
    let abort = active
        .borrow()
        .as_ref()
        .map(|prompt| Rc::clone(&prompt.abort));
    if let Some(abort) = abort {
        abort(reply);
    }
}

#[allow(clippy::too_many_arguments)]
fn present_prompt(
    parent: &glib::WeakRef<gtk::Window>,
    title: &str,
    message: &str,
    highlight: Option<&str>,
    input: PromptInput,
    confirm_label: &str,
    reject_label: &str,
    raw_finish: Option<Rc<dyn Fn(AgentReply)>>,
    status: &Rc<RefCell<BluetoothStatus>>,
    notify: &Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    active: &Rc<RefCell<Option<ActivePrompt>>>,
    prompt_status: BluetoothStatus,
) {
    let parent_window = parent.upgrade();
    let dialog = TupaiDialog::new(parent_window.as_ref(), title, 440, 280);
    let body = GtkBox::new(Orientation::Vertical, 10);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);
    body.append(&label(message, None));
    if let Some(highlight) = highlight {
        let code = label(highlight, Some("tupai-card-title"));
        code.set_wrap(false);
        code.set_selectable(true);
        body.append(&code);
    }
    let (entry, hint) = match input {
        PromptInput::None => (None, None),
        PromptInput::PinCode => {
            let entry = Entry::new();
            entry.set_placeholder_text(Some("PIN code"));
            entry.set_max_length(16);
            entry.set_hexpand(true);
            body.append(&entry);
            let hint = label("", Some("tupai-caption"));
            body.append(&hint);
            (Some(entry), Some(hint))
        }
        PromptInput::Passkey => {
            let entry = Entry::new();
            entry.set_placeholder_text(Some("Passkey (000000–999999)"));
            entry.set_max_length(6);
            entry.set_input_purpose(gtk::InputPurpose::Digits);
            entry.set_hexpand(true);
            body.append(&entry);
            let hint = label("", Some("tupai-caption"));
            body.append(&hint);
            (Some(entry), Some(hint))
        }
    };
    dialog.content().append(&body);

    let restore = status.borrow().clone();
    let settled = Rc::new(Cell::new(false));
    let has_finish = raw_finish.is_some();
    let finish_prompt: Rc<dyn Fn(AgentReply)> = {
        let settled = Rc::clone(&settled);
        let active = Rc::clone(active);
        let status = Rc::clone(status);
        let notify = Rc::clone(notify);
        let raw_finish = raw_finish.clone();
        let restore = restore.clone();
        Rc::new(move |reply: AgentReply| {
            if settled.replace(true) {
                return;
            }
            if let Some(raw_finish) = &raw_finish {
                raw_finish(reply);
            }
            let prompt = active.borrow_mut().take();
            if prompt.is_some() {
                *status.borrow_mut() = restore.clone();
                fire(&notify);
            }
            if let Some(prompt) = prompt {
                prompt.dialog.close();
            }
        })
    };

    *active.borrow_mut() = Some(ActivePrompt {
        dialog: dialog.clone(),
        abort: Rc::clone(&finish_prompt),
    });
    *status.borrow_mut() = prompt_status;
    fire(notify);

    {
        let close_finish = Rc::clone(&finish_prompt);
        dialog.window().connect_close_request(move |_| {
            close_finish(AgentReply::Rejected);
            glib::Propagation::Proceed
        });
    }

    if has_finish {
        let reject = Button::with_label(reject_label);
        reject.add_css_class(style::SECONDARY);
        {
            let finish = Rc::clone(&finish_prompt);
            reject.connect_clicked(move |_| finish(AgentReply::Rejected));
        }
        dialog.add_action(&reject);

        let confirm = Button::with_label(confirm_label);
        confirm.add_css_class(style::PRIMARY);
        {
            let finish = Rc::clone(&finish_prompt);
            let entry = entry.clone();
            let hint = hint.clone();
            confirm.connect_clicked(move |_| {
                let reply = match (input, entry.as_ref()) {
                    (PromptInput::None, _) => AgentReply::Unit,
                    (PromptInput::PinCode, Some(entry)) => {
                        let text = entry.text().trim().to_string();
                        if text.is_empty() {
                            if let Some(hint) = &hint {
                                hint.set_label("Enter a PIN code (1–16 characters).");
                            }
                            return;
                        }
                        AgentReply::Text(text)
                    }
                    (PromptInput::Passkey, Some(entry)) => {
                        let text = entry.text().trim().to_string();
                        match text.parse::<u32>() {
                            Ok(code) if code <= 999_999 => AgentReply::Passkey(code),
                            _ => {
                                if let Some(hint) = &hint {
                                    hint.set_label("Enter a number from 000000 to 999999.");
                                }
                                return;
                            }
                        }
                    }
                    _ => AgentReply::Unit,
                };
                finish(reply);
            });
        }
        dialog.add_action(&confirm);
        if let Some(entry) = &entry {
            let confirm = confirm.clone();
            entry.connect_activate(move |_| confirm.emit_clicked());
        }
        dialog.window().set_default_widget(Some(&confirm));
    } else {
        let close = Button::with_label(confirm_label);
        close.add_css_class(style::SECONDARY);
        {
            let finish = Rc::clone(&finish_prompt);
            close.connect_clicked(move |_| finish(AgentReply::Rejected));
        }
        dialog.add_action(&close);
        dialog.window().set_default_widget(Some(&close));
    }

    dialog.present();
    if let Some(entry) = &entry {
        entry.grab_focus();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_agent_method(
    method: &str,
    params: &glib::Variant,
    invocation: gio::DBusMethodInvocation,
    model: &Rc<RefCell<LiveModel>>,
    status: &Rc<RefCell<BluetoothStatus>>,
    notify: &Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    active: &Rc<RefCell<Option<ActivePrompt>>>,
    parent: &glib::WeakRef<gtk::Window>,
) {
    match method {
        "Release" | "Cancel" => {
            cancel_active(active, AgentReply::Canceled);
            invocation.return_value(Some(&().to_variant()));
        }
        "RequestConfirmation" => {
            let device_path = param_string(params, 0);
            let Some(passkey) = param_u32(params, 1) else {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "invalid passkey",
                );
                return;
            };
            if device_path.is_empty() {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "invalid device path",
                );
                return;
            }
            if prompt_active(active) {
                invocation.return_dbus_error(
                    "org.bluez.Error.Busy",
                    "Another pairing prompt is open",
                );
                return;
            }
            let device = device_display_name(model, &device_path);
            let passkey_text = bluetooth::format_passkey(passkey);
            let slot = Rc::new(RefCell::new(Some(invocation)));
            let raw: Rc<dyn Fn(AgentReply)> =
                Rc::new(move |reply| finish_invocation(&slot, reply));
            let prompt_status = BluetoothStatus::PairingPrompt {
                device: device.clone(),
                passkey: Some(passkey),
            };
            present_prompt(
                parent,
                "Confirm Bluetooth Pairing",
                &format!("Confirm this passkey matches the one shown on “{device}”."),
                Some(&passkey_text),
                PromptInput::None,
                "Confirm",
                "Reject",
                Some(raw),
                status,
                notify,
                active,
                prompt_status,
            );
        }
        "RequestPinCode" => {
            let device_path = param_string(params, 0);
            if device_path.is_empty() {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "invalid device path",
                );
                return;
            }
            if prompt_active(active) {
                invocation.return_dbus_error(
                    "org.bluez.Error.Busy",
                    "Another pairing prompt is open",
                );
                return;
            }
            let device = device_display_name(model, &device_path);
            let slot = Rc::new(RefCell::new(Some(invocation)));
            let raw: Rc<dyn Fn(AgentReply)> =
                Rc::new(move |reply| finish_invocation(&slot, reply));
            let prompt_status = BluetoothStatus::PairingPrompt {
                device: device.clone(),
                passkey: None,
            };
            present_prompt(
                parent,
                "Bluetooth PIN Code",
                &format!("Enter the PIN code for “{device}”."),
                None,
                PromptInput::PinCode,
                "Pair",
                "Cancel",
                Some(raw),
                status,
                notify,
                active,
                prompt_status,
            );
        }
        "RequestPasskey" => {
            let device_path = param_string(params, 0);
            if device_path.is_empty() {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "invalid device path",
                );
                return;
            }
            if prompt_active(active) {
                invocation.return_dbus_error(
                    "org.bluez.Error.Busy",
                    "Another pairing prompt is open",
                );
                return;
            }
            let device = device_display_name(model, &device_path);
            let slot = Rc::new(RefCell::new(Some(invocation)));
            let raw: Rc<dyn Fn(AgentReply)> =
                Rc::new(move |reply| finish_invocation(&slot, reply));
            let prompt_status = BluetoothStatus::PairingPrompt {
                device: device.clone(),
                passkey: None,
            };
            present_prompt(
                parent,
                "Bluetooth Passkey",
                &format!("Enter the passkey for “{device}”."),
                None,
                PromptInput::Passkey,
                "Pair",
                "Cancel",
                Some(raw),
                status,
                notify,
                active,
                prompt_status,
            );
        }
        "DisplayPasskey" => {
            let device_path = param_string(params, 0);
            let passkey = param_u32(params, 1).unwrap_or(0);
            let entered = param_u16(params, 2).unwrap_or(0);
            let device = device_display_name(model, &device_path);
            invocation.return_value(Some(&().to_variant()));
            cancel_active(active, AgentReply::Canceled);
            let passkey_text = bluetooth::format_passkey(passkey);
            present_prompt(
                parent,
                "Bluetooth Passkey",
                &format!("Enter this passkey on “{device}” ({entered} digits entered so far)."),
                Some(&passkey_text),
                PromptInput::None,
                "Close",
                "Close",
                None,
                status,
                notify,
                active,
                BluetoothStatus::PairingPrompt {
                    device,
                    passkey: Some(passkey),
                },
            );
        }
        "DisplayPinCode" => {
            let device_path = param_string(params, 0);
            let pincode = param_string(params, 1);
            let device = device_display_name(model, &device_path);
            invocation.return_value(Some(&().to_variant()));
            cancel_active(active, AgentReply::Canceled);
            present_prompt(
                parent,
                "Bluetooth PIN Code",
                &format!("Enter this PIN code on “{device}”."),
                if pincode.is_empty() {
                    None
                } else {
                    Some(pincode.as_str())
                },
                PromptInput::None,
                "Close",
                "Close",
                None,
                status,
                notify,
                active,
                BluetoothStatus::PairingPrompt {
                    device,
                    passkey: None,
                },
            );
        }
        "RequestAuthorization" => {
            let device_path = param_string(params, 0);
            if device_path.is_empty() {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "invalid device path",
                );
                return;
            }
            if prompt_active(active) {
                invocation.return_dbus_error(
                    "org.bluez.Error.Busy",
                    "Another pairing prompt is open",
                );
                return;
            }
            let device = device_display_name(model, &device_path);
            let slot = Rc::new(RefCell::new(Some(invocation)));
            let raw: Rc<dyn Fn(AgentReply)> =
                Rc::new(move |reply| finish_invocation(&slot, reply));
            let prompt_status = BluetoothStatus::PairingPrompt {
                device: device.clone(),
                passkey: None,
            };
            present_prompt(
                parent,
                "Allow Bluetooth Connection",
                &format!("Allow “{device}” to connect?"),
                None,
                PromptInput::None,
                "Allow",
                "Reject",
                Some(raw),
                status,
                notify,
                active,
                prompt_status,
            );
        }
        "AuthorizeService" => {
            let device_path = param_string(params, 0);
            let uuid = param_string(params, 1);
            if device_path.is_empty() {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "invalid device path",
                );
                return;
            }
            if prompt_active(active) {
                invocation.return_dbus_error(
                    "org.bluez.Error.Busy",
                    "Another pairing prompt is open",
                );
                return;
            }
            let device = device_display_name(model, &device_path);
            let message = if uuid.is_empty() {
                format!("Allow “{device}” to use a Bluetooth service?")
            } else {
                format!("Allow “{device}” to use service {uuid}?")
            };
            let slot = Rc::new(RefCell::new(Some(invocation)));
            let raw: Rc<dyn Fn(AgentReply)> =
                Rc::new(move |reply| finish_invocation(&slot, reply));
            let prompt_status = BluetoothStatus::PairingPrompt {
                device,
                passkey: None,
            };
            present_prompt(
                parent,
                "Authorize Bluetooth Service",
                &message,
                None,
                PromptInput::None,
                "Allow",
                "Reject",
                Some(raw),
                status,
                notify,
                active,
                prompt_status,
            );
        }
        other => {
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("Unknown agent method {other}"),
            );
        }
    }
}

/// Shared page state and widgets.
struct PageInner {
    backend: Backend,
    status: Rc<RefCell<BluetoothStatus>>,
    notice: RefCell<String>,
    snapshot: RefCell<BluetoothSnapshot>,
    parent: glib::WeakRef<gtk::Window>,
    banner_card: TupaiCard,
    banner_icon: Image,
    banner_label: gtk::Label,
    adapter_name: gtk::Label,
    adapter_detail: gtk::Label,
    power: TupaiSwitch,
    scan: TupaiSwitch,
    scan_spinner: Spinner,
    syncing: Rc<Cell<bool>>,
    busy: Rc<Cell<bool>>,
    adapter_status: gtk::Label,
    status_spinner: Spinner,
    audio_line: GtkBox,
    audio_label: gtk::Label,
    paired_rows: GtkBox,
    nearby_rows: GtkBox,
    nearby_status: gtk::Label,
    nearby_spinner: Spinner,
}

#[derive(Clone)]
struct Page {
    inner: Rc<PageInner>,
}

/// Callbacks and timers only hold `Weak<PageInner>`; keep one strong reference
/// alive for as long as the root widget exists so they can upgrade while the
/// page is on screen, and release it when the root is destroyed.
fn retain_page_state_until_destroy(root: &GtkBox, inner: &Rc<PageInner>) {
    let keep_alive = RefCell::new(Some(Rc::clone(inner)));
    root.connect_destroy(move |_| {
        keep_alive.borrow_mut().take();
    });
}

fn build_page(
    backend: Backend,
    status: Rc<RefCell<BluetoothStatus>>,
    parent: glib::WeakRef<gtk::Window>,
    audio_nav: Option<(Stack, TupaiHeaderBar)>,
) -> (GtkBox, Page) {
    let root = padded();
    heading(
        &root,
        "Adapters, pairing, connections and nearby devices through BlueZ.",
    );

    let banner_card = TupaiCard::new();
    banner_card.widget().set_hexpand(true);
    banner_card.widget().set_valign(Align::Start);
    let banner_row = row(8);
    banner_row.set_halign(Align::Fill);
    let banner_icon = Image::from_icon_name("dialog-information-symbolic");
    banner_icon.set_valign(Align::Start);
    let banner_label = label("", Some("tupai-caption"));
    banner_label.set_hexpand(true);
    banner_row.append(&banner_icon);
    banner_row.append(&banner_label);
    banner_card.add(&banner_row);
    banner_card.widget().set_visible(false);
    root.append(banner_card.widget());

    let adapter_card = card(
        "Adapter",
        Some("Bluetooth controller state, power and discovery."),
    );
    let adapter_row = row(12);
    adapter_row.set_halign(Align::Fill);
    let adapter_icon = Image::from_icon_name("bluetooth-symbolic");
    adapter_icon.set_pixel_size(20);
    adapter_icon.set_valign(Align::Center);
    adapter_icon.add_css_class("tupai-dim");
    let adapter_text = GtkBox::new(Orientation::Vertical, 2);
    adapter_text.set_hexpand(true);
    adapter_text.set_valign(Align::Center);
    let adapter_name = label("No Bluetooth adapter", Some("tupai-value"));
    adapter_name.set_wrap(false);
    let adapter_detail = label("", Some("tupai-caption"));
    adapter_detail.set_wrap(false);
    adapter_detail.set_visible(false);
    adapter_text.append(&adapter_name);
    adapter_text.append(&adapter_detail);
    adapter_row.append(&adapter_icon);
    adapter_row.append(&adapter_text);
    adapter_card.add(&adapter_row);

    let power_row = row(8);
    power_row.set_halign(Align::Fill);
    let power_label = label("Power", None);
    power_label.set_wrap(false);
    power_label.set_hexpand(true);
    let power = TupaiSwitch::new();
    power_row.append(&power_label);
    power_row.append(power.widget());
    adapter_card.add(&power_row);

    let scan_row = row(8);
    scan_row.set_halign(Align::Fill);
    let scan_label = label("Scan for Devices", None);
    scan_label.set_wrap(false);
    scan_label.set_hexpand(true);
    let scan_spinner = Spinner::new();
    scan_spinner.set_visible(false);
    scan_spinner.set_valign(Align::Center);
    let scan = TupaiSwitch::new();
    scan_row.append(&scan_label);
    scan_row.append(&scan_spinner);
    scan_row.append(scan.widget());
    adapter_card.add(&scan_row);

    let status_row = row(8);
    status_row.set_halign(Align::Fill);
    let status_spinner = Spinner::new();
    status_spinner.set_visible(false);
    status_spinner.set_valign(Align::Center);
    let adapter_status = label("", Some("tupai-caption"));
    adapter_status.set_hexpand(true);
    status_row.append(&status_spinner);
    status_row.append(&adapter_status);
    adapter_card.add(&status_row);

    let audio_line = row(8);
    audio_line.set_halign(Align::Fill);
    audio_line.set_visible(false);
    let audio_label = label("", Some("tupai-caption"));
    audio_label.set_hexpand(true);
    let audio_button = Button::with_label("Audio Settings");
    audio_button.add_css_class(style::SECONDARY);
    audio_button.set_tooltip_text(Some("Open the Audio page to choose the Bluetooth output"));
    if let Some((stack, header)) = audio_nav {
        audio_button.connect_clicked(move |_| {
            stack.set_visible_child_name("audio");
            header.set_title("Audio");
        });
    }
    audio_line.append(&audio_label);
    audio_line.append(&audio_button);
    adapter_card.add(&audio_line);
    root.append(adapter_card.widget());

    let paired_card = card(
        "My Devices",
        Some("Paired devices. Connect, disconnect, trust or forget them here."),
    );
    let paired_rows = GtkBox::new(Orientation::Vertical, 8);
    paired_card.add(&paired_rows);
    root.append(paired_card.widget());

    let nearby_card = card(
        "Nearby Devices",
        Some("Devices discovered while scanning. Pairing prompts open in a dialog."),
    );
    let nearby_status_row = row(8);
    nearby_status_row.set_halign(Align::Fill);
    let nearby_spinner = Spinner::new();
    nearby_spinner.set_visible(false);
    nearby_spinner.set_valign(Align::Center);
    let nearby_status = label("", Some("tupai-caption"));
    nearby_status.set_hexpand(true);
    nearby_status_row.append(&nearby_spinner);
    nearby_status_row.append(&nearby_status);
    nearby_card.add(&nearby_status_row);
    let nearby_rows = GtkBox::new(Orientation::Vertical, 8);
    nearby_card.add(&nearby_rows);
    root.append(nearby_card.widget());

    let inner = Rc::new(PageInner {
        backend,
        status,
        notice: RefCell::new(String::new()),
        snapshot: RefCell::new(BluetoothSnapshot::default()),
        parent,
        banner_card,
        banner_icon,
        banner_label,
        adapter_name,
        adapter_detail,
        power,
        scan,
        scan_spinner,
        syncing: Rc::new(Cell::new(false)),
        busy: Rc::new(Cell::new(false)),
        adapter_status,
        status_spinner,
        audio_line,
        audio_label,
        paired_rows,
        nearby_rows,
        nearby_status,
        nearby_spinner,
    });
    let page = Page { inner };
    page.connect_power();
    page.connect_scan();
    if let Backend::Live(live) = &page.inner.backend {
        let weak = Rc::downgrade(&page.inner);
        live.set_on_change(move || {
            if let Some(inner) = weak.upgrade() {
                Page { inner }.refresh_view();
            }
        });
    }
    page.refresh_view();
    if let Backend::Live(live) = &page.inner.backend {
        // Kick the initial read on the main loop after construction finishes:
        // spawning the D-Bus future from inside the build pass can run before
        // the GTK main context wakes, leaving the page on "Reading…".
        let live_start = Rc::clone(live);
        glib::idle_add_local_once(move || live_start.refresh());
        let weak_timer = Rc::downgrade(&page.inner);
        let live_timer = Rc::clone(live);
        glib::timeout_add_seconds_local(2, move || {
            let Some(inner) = weak_timer.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let block = bluetooth::probe_rfkill_block();
            if block != live_timer.radio_block() {
                live_timer.set_radio_block(block);
                let page = Page { inner };
                let was_blocked = matches!(
                    *page.inner.status.borrow(),
                    BluetoothStatus::RadioBlocked
                );
                if was_blocked {
                    *page.inner.status.borrow_mut() = BluetoothStatus::Ready;
                }
                page.refresh_view();
            }
            // BlueZ may acquire its bus name or expose hci0 slightly after the
            // page opens; retry a missing service instead of waiting forever.
            if live_timer.should_retry() {
                live_timer.refresh();
            }
            glib::ControlFlow::Continue
        });
    }
    (root, page)
}

impl Page {
    fn connect_power(&self) {
        let weak = Rc::downgrade(&self.inner);
        let syncing = Rc::clone(&self.inner.syncing);
        self.inner.power.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let page = Page { inner };
            let live = match &page.inner.backend {
                Backend::Live(live) => Rc::clone(live),
                _ => return,
            };
            let adapter_path = page
                .inner
                .snapshot
                .borrow()
                .primary_adapter()
                .map(|adapter| adapter.path.clone());
            let Some(adapter_path) = adapter_path else {
                return;
            };
            page.start_power(live, adapter_path, enabled);
        });
    }

    fn connect_scan(&self) {
        let weak = Rc::downgrade(&self.inner);
        let syncing = Rc::clone(&self.inner.syncing);
        self.inner.scan.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let page = Page { inner };
            let live = match &page.inner.backend {
                Backend::Live(live) => Rc::clone(live),
                _ => return,
            };
            let adapter_path = page
                .inner
                .snapshot
                .borrow()
                .primary_adapter()
                .map(|adapter| adapter.path.clone());
            let Some(adapter_path) = adapter_path else {
                return;
            };
            page.start_scan(live, adapter_path, enabled);
        });
    }

    fn current_snapshot(&self) -> BluetoothSnapshot {
        match &self.inner.backend {
            Backend::Live(live) => live.snapshot(),
            Backend::Fixture(_) => bluetooth::mock_snapshot(),
            Backend::Unavailable(_) => BluetoothSnapshot::default(),
        }
    }

    fn refresh_view(&self) {
        let snapshot = self.current_snapshot();
        let live = match &self.inner.backend {
            Backend::Live(live) => Some(Rc::clone(live)),
            _ => None,
        };
        let status_now = self.inner.status.borrow().clone();
        let adapter_blocked = live.as_ref().is_some_and(|live| live.radio_block().is_blocked())
            || matches!(status_now, BluetoothStatus::RadioBlocked);
        let loaded = live.as_ref().is_none_or(|live| live.loaded());
        let adapter = snapshot.primary_adapter().cloned();
        let adapter_powered = adapter.as_ref().is_some_and(|adapter| adapter.powered);
        let busy = self.inner.busy.get();
        let can_power = live.is_some()
            && adapter.is_some()
            && !adapter_blocked
            && !busy;
        let can_scan = can_power && adapter_powered;
        let can_act = can_power && adapter_powered;

        match &adapter {
            Some(adapter) => {
                self.inner.adapter_name.set_label(adapter.display_name());
                let state = if adapter.discovering {
                    "Discovering"
                } else if adapter.powered {
                    "Powered on"
                } else {
                    "Powered off"
                };
                let detail = format!("{} · {state}", adapter.address);
                self.inner.adapter_detail.set_label(&detail);
                self.inner.adapter_detail.set_visible(!detail.is_empty());
            }
            None => {
                if live.is_some() && !loaded {
                    self.inner.adapter_name.set_label("Reading Bluetooth adapter…");
                    self.inner.adapter_detail.set_label("");
                    self.inner.adapter_detail.set_visible(false);
                } else {
                    self.inner.adapter_name.set_label("No Bluetooth adapter");
                    let detail = "Plug in a USB Bluetooth dongle to enable Bluetooth.";
                    self.inner.adapter_detail.set_label(detail);
                    self.inner.adapter_detail.set_visible(!detail.is_empty());
                }
            }
        }
        self.inner.syncing.set(true);
        self.inner.power.set_active(adapter_powered);
        self.inner
            .scan
            .set_active(adapter.as_ref().is_some_and(|adapter| adapter.discovering));
        self.inner.syncing.set(false);
        self.inner.power.widget().set_sensitive(can_power);
        self.inner.scan.widget().set_sensitive(can_scan);

        let adapter_path = adapter.as_ref().map(|adapter| adapter.path.clone());
        let loading = live.is_some() && !loaded;
        clear(&self.inner.paired_rows);
        let paired = snapshot.paired_devices();
        if paired.is_empty() {
            let message = if loading {
                "Checking paired devices…"
            } else if adapter.is_none() {
                "No Bluetooth adapter detected."
            } else {
                "No paired devices yet. Pair a device from Nearby Devices below."
            };
            self.inner
                .paired_rows
                .append(&label(message, Some("tupai-caption")));
        } else {
            for device in paired {
                let row = self.paired_row(
                    device,
                    live.as_ref(),
                    adapter_path.as_deref(),
                    can_act,
                );
                self.inner.paired_rows.append(&row);
            }
        }

        clear(&self.inner.nearby_rows);
        let nearby = snapshot.nearby_devices();
        if nearby.is_empty() {
            let message = if loading {
                "Checking nearby devices…"
            } else if adapter.is_none() {
                "No Bluetooth adapter detected."
            } else if adapter
                .as_ref()
                .is_some_and(|adapter| adapter.discovering)
            {
                "Scanning for nearby devices…"
            } else {
                "No nearby devices discovered yet."
            };
            self.inner
                .nearby_rows
                .append(&label(message, Some("tupai-caption")));
        } else {
            for device in nearby {
                let row = self.nearby_row(device, live.as_ref(), can_act);
                self.inner.nearby_rows.append(&row);
            }
        }

        let has_adapter = snapshot.has_adapter();
        *self.inner.snapshot.borrow_mut() = snapshot;
        self.update_status();

        if let Some(live) = live {
            if has_adapter {
                live.ensure_agent();
            } else {
                live.reset_agent_attempt();
            }
            if live.take_needs_reload() {
                live.refresh();
            }
        }
    }

    fn update_banner(&self, snapshot: &BluetoothSnapshot) {
        let status = self.inner.status.borrow().clone();
        let (text, warning) = match &self.inner.backend {
            Backend::Fixture(reason) => (Some((*reason).to_string()), false),
            Backend::Unavailable(message) => (Some(message.clone()), true),
            Backend::Live(live) => {
                let blocked =
                    live.radio_block().is_blocked() || matches!(status, BluetoothStatus::RadioBlocked);
                if !live.loaded() {
                    (Some("Reading Bluetooth adapter state…".to_string()), false)
                } else if !snapshot.has_adapter() {
                    let message = if matches!(status, BluetoothStatus::NoAdapter) {
                        BluetoothStatus::NoAdapter.banner().unwrap_or_default()
                    } else {
                        live.load_error().unwrap_or_else(|| {
                            BluetoothStatus::NoAdapter.banner().unwrap_or_default()
                        })
                    };
                    (Some(message), true)
                } else if blocked {
                    (
                        Some(BluetoothStatus::RadioBlocked.banner().unwrap_or_default()),
                        true,
                    )
                } else if let Some(error) = live.load_error() {
                    (Some(error), true)
                } else {
                    (None, false)
                }
            }
        };
        match text {
            Some(text) => {
                self.inner.banner_card.widget().set_visible(true);
                self.inner.banner_label.set_label(&text);
                if warning {
                    self.inner.banner_icon.add_css_class("warning");
                } else {
                    self.inner.banner_icon.remove_css_class("warning");
                }
                self.inner.banner_icon.set_icon_name(Some(if warning {
                    "dialog-warning-symbolic"
                } else {
                    "dialog-information-symbolic"
                }));
            }
            None => self.inner.banner_card.widget().set_visible(false),
        }
    }

    fn update_status(&self) {
        let snapshot = self.inner.snapshot.borrow().clone();
        let status = self.inner.status.borrow().clone();
        let notice = self.inner.notice.borrow().clone();
        self.update_banner(&snapshot);

        let has_adapter = snapshot.has_adapter();
        let scanning = snapshot
            .primary_adapter()
            .is_some_and(|adapter| adapter.discovering);
        let action_text = match &status {
            BluetoothStatus::Ready => {
                if !notice.is_empty() {
                    notice.clone()
                } else if has_adapter && scanning {
                    "Scanning for nearby devices…".to_string()
                } else {
                    String::new()
                }
            }
            other => other.banner().unwrap_or_default(),
        };
        self.inner.adapter_status.set_label(&action_text);
        let busy_status = matches!(
            status,
            BluetoothStatus::Connecting { .. } | BluetoothStatus::PairingPrompt { .. }
        );
        self.inner.status_spinner.set_visible(busy_status);
        if busy_status {
            self.inner.status_spinner.start();
        } else {
            self.inner.status_spinner.stop();
        }
        self.inner.scan_spinner.set_visible(scanning);
        if scanning {
            self.inner.scan_spinner.start();
        } else {
            self.inner.scan_spinner.stop();
        }

        let nearby_count = snapshot.nearby_devices().len();
        let loading = matches!(&self.inner.backend, Backend::Live(live) if !live.loaded());
        let nearby_text = match &status {
            BluetoothStatus::NoAdapter
            | BluetoothStatus::RadioBlocked
            | BluetoothStatus::Connecting { .. }
            | BluetoothStatus::PairingPrompt { .. }
            | BluetoothStatus::Failed(_) => status.banner().unwrap_or_default(),
            _ => {
                if loading {
                    "Checking nearby devices…".to_string()
                } else if !has_adapter {
                    "No Bluetooth adapter detected.".to_string()
                } else if scanning {
                    "Scanning for nearby devices…".to_string()
                } else if nearby_count == 0 {
                    "Turn on Scan to look for nearby devices.".to_string()
                } else {
                    format!(
                        "{nearby_count} nearby device{} available to pair.",
                        if nearby_count == 1 { "" } else { "s" }
                    )
                }
            }
        };
        self.inner.nearby_status.set_label(&nearby_text);
        let nearby_busy = scanning || busy_status || loading;
        self.inner.nearby_spinner.set_visible(nearby_busy);
        if nearby_busy {
            self.inner.nearby_spinner.start();
        } else {
            self.inner.nearby_spinner.stop();
        }

        if let Some(device) = snapshot.connected_audio_device() {
            self.inner.audio_label.set_label(&format!(
                "{} connected over Bluetooth audio — PipeWire/WirePlumber routes it.",
                device.display_name()
            ));
            self.inner.audio_line.set_visible(true);
        } else {
            self.inner.audio_line.set_visible(false);
        }
    }

    fn set_status(&self, status: BluetoothStatus) {
        *self.inner.status.borrow_mut() = status;
        self.update_status();
    }

    fn set_notice(&self, text: &str) {
        *self.inner.notice.borrow_mut() = text.to_string();
        self.update_status();
    }

    fn clear_notice(&self) {
        self.inner.notice.borrow_mut().clear();
    }

    fn paired_row(
        &self,
        device: &BluetoothDevice,
        live: Option<&Rc<LiveBackend>>,
        adapter_path: Option<&str>,
        can_act: bool,
    ) -> GtkBox {
        let block = GtkBox::new(Orientation::Vertical, 4);
        block.add_css_class("tupai-card");

        let header = row(8);
        header.set_halign(Align::Fill);
        header.append(&Image::from_icon_name(device.category_icon()));
        let name = label(device.display_name(), Some("tupai-value"));
        name.set_wrap(false);
        name.set_hexpand(true);
        header.append(&name);
        header.append(&label(
            if device.connected {
                "Connected"
            } else {
                "Paired"
            },
            Some("tupai-caption"),
        ));
        if let Some(percentage) = device.battery_percentage {
            header.append(&label(
                &format!("Battery {percentage}%"),
                Some("tupai-caption"),
            ));
        }
        block.append(&header);

        let mut detail = device.address.clone();
        if device.trusted {
            detail.push_str(" · Trusted");
        }
        if let Some(rssi) = device.rssi {
            detail.push_str(&format!(" · RSSI {rssi} dBm"));
        }
        block.append(&label(&detail, Some("tupai-caption")));

        let actions = row(8);
        let connect = Button::with_label(if device.connected {
            "Disconnect"
        } else {
            "Connect"
        });
        if device.connected {
            connect.add_css_class(style::DESTRUCTIVE);
            connect.set_tooltip_text(Some("Disconnect this Bluetooth device"));
        } else {
            connect.add_css_class(style::SECONDARY);
            connect.set_tooltip_text(Some("Connect this paired Bluetooth device"));
        }
        connect.set_sensitive(can_act);
        actions.append(&connect);
        {
            let weak = Rc::downgrade(&self.inner);
            let live = live.cloned();
            let device = device.clone();
            connect.connect_clicked(move |_| {
                let Some(live) = live.clone() else {
                    return;
                };
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let page = Page { inner };
                if device.connected {
                    page.disconnect_device(live, device.clone());
                } else {
                    page.connect_device(live, device.clone());
                }
            });
        }

        let trust = Button::with_label(if device.trusted { "Untrust" } else { "Trust" });
        trust.add_css_class(style::FLAT);
        trust.set_tooltip_text(Some("Allow or stop this device from connecting automatically"));
        trust.set_sensitive(can_act);
        actions.append(&trust);
        {
            let weak = Rc::downgrade(&self.inner);
            let live = live.cloned();
            let device = device.clone();
            trust.connect_clicked(move |_| {
                let Some(live) = live.clone() else {
                    return;
                };
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let page = Page { inner };
                page.set_trusted(live, device.clone(), !device.trusted);
            });
        }

        let forget = Button::with_label("Forget");
        forget.add_css_class(style::FLAT);
        forget.set_tooltip_text(Some("Remove the pairing keys for this device"));
        let can_forget = can_act && adapter_path.is_some();
        forget.set_sensitive(can_forget);
        actions.append(&forget);
        if let Some(adapter_path) = adapter_path.map(str::to_string) {
            let weak = Rc::downgrade(&self.inner);
            let live = live.cloned();
            let device = device.clone();
            forget.connect_clicked(move |_| {
                let Some(live) = live.clone() else {
                    return;
                };
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let page = Page { inner };
                page.prompt_forget(live, adapter_path.clone(), device.clone());
            });
        }
        block.append(&actions);
        block
    }

    fn nearby_row(
        &self,
        device: &BluetoothDevice,
        live: Option<&Rc<LiveBackend>>,
        can_act: bool,
    ) -> GtkBox {
        let block = GtkBox::new(Orientation::Vertical, 4);
        block.add_css_class("tupai-card");

        let header = row(8);
        header.set_halign(Align::Fill);
        header.append(&Image::from_icon_name(device.category_icon()));
        let name = label(device.display_name(), Some("tupai-value"));
        name.set_wrap(false);
        name.set_hexpand(true);
        header.append(&name);
        if let Some(percentage) = device.battery_percentage {
            header.append(&label(
                &format!("Battery {percentage}%"),
                Some("tupai-caption"),
            ));
        }
        block.append(&header);

        let mut detail = device.address.clone();
        if let Some(rssi) = device.rssi {
            detail.push_str(&format!(" · RSSI {rssi} dBm"));
        }
        block.append(&label(&detail, Some("tupai-caption")));

        let actions = row(8);
        let pair = Button::with_label("Pair & Connect");
        pair.add_css_class(style::SECONDARY);
        pair.set_tooltip_text(Some("Pair this device, then connect to it"));
        pair.set_sensitive(can_act);
        actions.append(&pair);
        {
            let weak = Rc::downgrade(&self.inner);
            let live = live.cloned();
            let device = device.clone();
            pair.connect_clicked(move |_| {
                let Some(live) = live.clone() else {
                    return;
                };
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let page = Page { inner };
                page.pair_and_connect(live, device.clone());
            });
        }
        block.append(&actions);
        block
    }

    fn start_power(&self, live: Rc<LiveBackend>, adapter_path: String, enabled: bool) {
        if self.inner.busy.replace(true) {
            return;
        }
        self.clear_notice();
        self.set_notice(if enabled {
            "Turning Bluetooth on…"
        } else {
            "Turning Bluetooth off…"
        });
        let weak = Rc::downgrade(&self.inner);
        let live_task = Rc::clone(&live);
        glib::spawn_future_local(async move {
            let params = property_set_params(ADAPTER_INTERFACE, "Powered", enabled.to_variant());
            let result = call_bluez(
                &live_task.connection,
                &adapter_path,
                PROPERTIES_INTERFACE,
                "Set",
                Some(&params),
                None,
                PAGE_CALL_TIMEOUT_MS,
            )
            .await;
            if let Some(inner) = weak.upgrade() {
                let page = Page { inner };
                page.inner.busy.set(false);
                match result {
                    Ok(_) => {
                        page.set_status(BluetoothStatus::Ready);
                        page.set_notice(if enabled {
                            "Bluetooth turned on."
                        } else {
                            "Bluetooth turned off."
                        });
                    }
                    Err(message) => {
                        let block = if enabled {
                            bluetooth::probe_rfkill_block()
                        } else {
                            RadioBlock::None
                        };
                        live_task.set_radio_block(block);
                        if block.is_blocked() {
                            page.set_status(BluetoothStatus::RadioBlocked);
                        } else {
                            page.set_status(BluetoothStatus::Failed(format!(
                                "Could not turn Bluetooth {}: {message}",
                                if enabled { "on" } else { "off" }
                            )));
                        }
                    }
                }
            }
            live_task.refresh();
        });
    }

    fn start_scan(&self, live: Rc<LiveBackend>, adapter_path: String, enabled: bool) {
        if self.inner.busy.replace(true) {
            return;
        }
        self.clear_notice();
        self.set_notice(if enabled {
            "Starting scan…"
        } else {
            "Stopping scan…"
        });
        let weak = Rc::downgrade(&self.inner);
        let live_task = Rc::clone(&live);
        glib::spawn_future_local(async move {
            let method = if enabled {
                "StartDiscovery"
            } else {
                "StopDiscovery"
            };
            let result = call_bluez(
                &live_task.connection,
                &adapter_path,
                ADAPTER_INTERFACE,
                method,
                None,
                None,
                PAGE_CALL_TIMEOUT_MS,
            )
            .await;
            if let Some(inner) = weak.upgrade() {
                let page = Page { inner };
                page.inner.busy.set(false);
                match result {
                    Ok(_) => {
                        page.set_status(BluetoothStatus::Ready);
                        page.set_notice(if enabled {
                            "Scanning for nearby devices…"
                        } else {
                            "Scan stopped."
                        });
                    }
                    Err(message) => {
                        page.set_status(BluetoothStatus::Failed(format!(
                            "Could not {} scanning: {message}",
                            if enabled { "start" } else { "stop" }
                        )));
                    }
                }
            }
            live_task.refresh();
        });
    }

    fn pair_and_connect(&self, live: Rc<LiveBackend>, device: BluetoothDevice) {
        if self.inner.busy.replace(true) {
            return;
        }
        self.clear_notice();
        let name = device.display_name().to_string();
        self.set_status(BluetoothStatus::Connecting {
            device: name.clone(),
        });
        let weak = Rc::downgrade(&self.inner);
        let live_task = Rc::clone(&live);
        glib::spawn_future_local(async move {
            let pair = call_bluez(
                &live_task.connection,
                &device.path,
                DEVICE_INTERFACE,
                "Pair",
                None,
                None,
                PAIR_TIMEOUT_MS,
            )
            .await;
            if let Err(error) = &pair
                && !error.contains("already paired")
            {
                finish_action(
                    &weak,
                    &live_task,
                    Err(format!("Could not pair {name}: {error}")),
                );
                return;
            }
            let trusted = property_set_params(DEVICE_INTERFACE, "Trusted", true.to_variant());
            let _ = call_bluez(
                &live_task.connection,
                &device.path,
                PROPERTIES_INTERFACE,
                "Set",
                Some(&trusted),
                None,
                PAGE_CALL_TIMEOUT_MS,
            )
            .await;
            match call_bluez(
                &live_task.connection,
                &device.path,
                DEVICE_INTERFACE,
                "Connect",
                None,
                None,
                CONNECT_TIMEOUT_MS,
            )
            .await
            {
                Ok(_) => finish_action(&weak, &live_task, Ok(connected_message(&device))),
                Err(error) => finish_action(
                    &weak,
                    &live_task,
                    Err(format!("Paired {name}, but could not connect: {error}")),
                ),
            }
        });
    }

    fn connect_device(&self, live: Rc<LiveBackend>, device: BluetoothDevice) {
        if self.inner.busy.replace(true) {
            return;
        }
        self.clear_notice();
        let name = device.display_name().to_string();
        self.set_status(BluetoothStatus::Connecting {
            device: name.clone(),
        });
        let weak = Rc::downgrade(&self.inner);
        let live_task = Rc::clone(&live);
        glib::spawn_future_local(async move {
            let result = call_bluez(
                &live_task.connection,
                &device.path,
                DEVICE_INTERFACE,
                "Connect",
                None,
                None,
                CONNECT_TIMEOUT_MS,
            )
            .await;
            match result {
                Ok(_) => finish_action(&weak, &live_task, Ok(connected_message(&device))),
                Err(error) => finish_action(
                    &weak,
                    &live_task,
                    Err(format!("Could not connect to {name}: {error}")),
                ),
            }
        });
    }

    fn disconnect_device(&self, live: Rc<LiveBackend>, device: BluetoothDevice) {
        if self.inner.busy.replace(true) {
            return;
        }
        self.clear_notice();
        let name = device.display_name().to_string();
        self.set_notice(&format!("Disconnecting {name}…"));
        let weak = Rc::downgrade(&self.inner);
        let live_task = Rc::clone(&live);
        glib::spawn_future_local(async move {
            let result = call_bluez(
                &live_task.connection,
                &device.path,
                DEVICE_INTERFACE,
                "Disconnect",
                None,
                None,
                PAGE_CALL_TIMEOUT_MS,
            )
            .await;
            match result {
                Ok(_) => finish_action(
                    &weak,
                    &live_task,
                    Ok(format!("Disconnected {name}.")),
                ),
                Err(error) => finish_action(
                    &weak,
                    &live_task,
                    Err(format!("Could not disconnect {name}: {error}")),
                ),
            }
        });
    }

    fn set_trusted(&self, live: Rc<LiveBackend>, device: BluetoothDevice, trusted: bool) {
        if self.inner.busy.replace(true) {
            return;
        }
        self.clear_notice();
        let name = device.display_name().to_string();
        self.set_notice(&format!("Updating trust for {name}…"));
        let weak = Rc::downgrade(&self.inner);
        let live_task = Rc::clone(&live);
        glib::spawn_future_local(async move {
            let params = property_set_params(DEVICE_INTERFACE, "Trusted", trusted.to_variant());
            let result = call_bluez(
                &live_task.connection,
                &device.path,
                PROPERTIES_INTERFACE,
                "Set",
                Some(&params),
                None,
                PAGE_CALL_TIMEOUT_MS,
            )
            .await;
            match result {
                Ok(_) => finish_action(
                    &weak,
                    &live_task,
                    Ok(if trusted {
                        format!("Trusted {name}.")
                    } else {
                        format!("Stopped trusting {name}.")
                    }),
                ),
                Err(error) => finish_action(
                    &weak,
                    &live_task,
                    Err(format!("Could not update trust for {name}: {error}")),
                ),
            }
        });
    }

    fn prompt_forget(&self, live: Rc<LiveBackend>, adapter_path: String, device: BluetoothDevice) {
        let name = device.display_name().to_string();
        let parent = self.inner.parent.upgrade();
        let dialog = TupaiDialog::new(parent.as_ref(), &format!("Forget “{name}”?"), 400, 220);
        let body = GtkBox::new(Orientation::Vertical, 10);
        body.set_margin_top(16);
        body.set_margin_bottom(16);
        body.set_margin_start(16);
        body.set_margin_end(16);
        body.append(&label(
            &format!(
                "Forget “{name}”? This removes the pairing keys; the device must be paired again \
                 to reconnect."
            ),
            Some("tupai-caption"),
        ));
        dialog.content().append(&body);

        let cancel = Button::with_label("Cancel");
        cancel.add_css_class(style::SECONDARY);
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }
        let forget = Button::with_label("Forget");
        forget.add_css_class(style::DESTRUCTIVE);
        {
            let dialog = dialog.clone();
            let weak = Rc::downgrade(&self.inner);
            forget.connect_clicked(move |_| {
                dialog.close();
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let page = Page { inner };
                page.forget_device(
                    Rc::clone(&live),
                    adapter_path.clone(),
                    device.clone(),
                );
            });
        }
        dialog.add_action(&cancel);
        dialog.add_action(&forget);
        dialog.window().set_default_widget(Some(&cancel));
        dialog.present();
    }

    fn forget_device(&self, live: Rc<LiveBackend>, adapter_path: String, device: BluetoothDevice) {
        if self.inner.busy.replace(true) {
            return;
        }
        self.clear_notice();
        let name = device.display_name().to_string();
        self.set_notice(&format!("Forgetting {name}…"));
        let weak = Rc::downgrade(&self.inner);
        let live_task = Rc::clone(&live);
        glib::spawn_future_local(async move {
            let params = match glib::variant::ObjectPath::try_from(device.path.as_str()) {
                Ok(path) => (path,).to_variant(),
                Err(_) => {
                    finish_action(
                        &weak,
                        &live_task,
                        Err("Could not forget device: invalid object path".to_string()),
                    );
                    return;
                }
            };
            let result = call_bluez(
                &live_task.connection,
                &adapter_path,
                ADAPTER_INTERFACE,
                "RemoveDevice",
                Some(&params),
                None,
                PAGE_CALL_TIMEOUT_MS,
            )
            .await;
            match result {
                Ok(_) => finish_action(&weak, &live_task, Ok(format!("Forgot {name}."))),
                Err(error) => finish_action(
                    &weak,
                    &live_task,
                    Err(format!("Could not forget {name}: {error}")),
                ),
            }
        });
    }
}

fn finish_action(weak: &Weak<PageInner>, live: &Rc<LiveBackend>, result: Result<String, String>) {
    if let Some(inner) = weak.upgrade() {
        let page = Page { inner };
        page.inner.busy.set(false);
        match result {
            Ok(message) => {
                page.set_status(BluetoothStatus::Ready);
                page.set_notice(&message);
            }
            Err(message) => page.set_status(BluetoothStatus::Failed(message)),
        }
    }
    live.refresh();
}

fn connected_message(device: &BluetoothDevice) -> String {
    let name = device.display_name();
    if device.is_audio {
        format!(
            "Connected to {name}. Audio is routed through PipeWire/WirePlumber — open Audio \
             Settings to choose the output."
        )
    } else {
        format!("Connected to {name}.")
    }
}

fn clear(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(widget: &gtk::Widget) -> Vec<String> {
        let mut out = Vec::new();
        collect_texts(widget, &mut out);
        out
    }

    fn collect_texts(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push(label.label().to_string());
        }
        if let Some(button) = widget.downcast_ref::<Button>() {
            if let Some(text) = button.label() {
                out.push(text.to_string());
            }
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_texts(&current, out);
            child = current.next_sibling();
        }
    }

    fn fixture_page() -> (GtkBox, Page) {
        let status = Rc::new(RefCell::new(BluetoothStatus::Ready));
        let backend =
            Backend::Fixture("Mocked run: no org.bluez D-Bus call is sent to the host.");
        let (root, page) = build_page(
            backend,
            status,
            glib::WeakRef::<gtk::Window>::new(),
            None,
        );
        retain_page_state_until_destroy(&root, &page.inner);
        (root, page)
    }

    #[test]
    fn property_variant_conversion_handles_bluez_types() {
        assert_eq!(
            property_value_from_variant(&true.to_variant()),
            BluetoothValue::Bool(true)
        );
        assert_eq!(
            property_value_from_variant(&"QWER".to_variant()),
            BluetoothValue::String("QWER".to_string())
        );
        assert_eq!(
            property_value_from_variant(&(-55i16).to_variant()),
            BluetoothValue::I16(-55)
        );
        assert_eq!(
            property_value_from_variant(&0x0024_0404u32.to_variant()),
            BluetoothValue::U32(0x0024_0404)
        );
        let dict = glib::VariantDict::new(None);
        dict.insert("Address", "AA:BB:CC:DD:EE:FF");
        dict.insert("Powered", true);
        dict.insert("RSSI", -55i16);
        dict.insert("Class", 0x0024_0404u32);
        dict.insert("UUIDs", vec!["0000110b-0000-1000-8000-00805f9b34fb"]);
        let variant: glib::Variant = dict.to_variant();
        let properties = parse_properties_dict(&variant);
        assert_eq!(
            properties.get("Address"),
            Some(&BluetoothValue::String("AA:BB:CC:DD:EE:FF".to_string()))
        );
        assert_eq!(
            properties.get("Powered"),
            Some(&BluetoothValue::Bool(true))
        );
        assert_eq!(properties.get("RSSI"), Some(&BluetoothValue::I16(-55)));
        assert_eq!(
            properties.get("Class"),
            Some(&BluetoothValue::U32(0x0024_0404))
        );
        assert_eq!(
            properties.get("UUIDs"),
            Some(&BluetoothValue::StringList(vec![
                "0000110b-0000-1000-8000-00805f9b34fb".to_string()
            ]))
        );

        let set = property_set_params(DEVICE_INTERFACE, "Trusted", true.to_variant());
        assert_eq!(set.type_().as_str(), "(ssv)");
        assert_eq!(param_string(&set, 0), DEVICE_INTERFACE);
        assert_eq!(param_string(&set, 1), "Trusted");
        let value = set.try_child_value(2).and_then(|value| value.as_variant());
        assert_eq!(value.and_then(|value| value.get::<bool>()), Some(true));

        let path = glib::variant::ObjectPath::try_from("/org/bluez/hci0/dev_AA_BB")
            .expect("valid object path");
        let remove = (path,).to_variant();
        assert_eq!(remove.type_().as_str(), "(o)");
        assert_eq!(param_string(&remove, 0), "/org/bluez/hci0/dev_AA_BB");
    }

    #[test]
    fn device_names_fall_back_to_object_path_addresses() {
        assert_eq!(
            device_name_from_path("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF"),
            "AA:BB:CC:DD:EE:FF"
        );
        assert_eq!(device_name_from_path("/org/bluez/hci0"), "/org/bluez/hci0");
    }

    #[test]
    fn connected_message_mentions_audio_routing_for_audio_devices() {
        let mut device = bluetooth::mock_snapshot()
            .connected_audio_device()
            .cloned()
            .expect("mock audio device");
        assert!(connected_message(&device).contains("PipeWire/WirePlumber"));
        device.is_audio = false;
        assert_eq!(
            connected_message(&device),
            format!("Connected to {}.", device.display_name())
        );
    }

    #[gtk::test]
    fn root_keeps_page_inner_alive_and_refreshes_from_snapshot() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let (root, page) = fixture_page();
        let weak = Rc::downgrade(&page.inner);
        drop(page);
        let inner = weak
            .upgrade()
            .expect("the root widget keeps PageInner alive");
        inner.adapter_name.set_label("stale");
        Page {
            inner: Rc::clone(&inner),
        }
        .refresh_view();
        assert_eq!(inner.adapter_name.label(), "QWER");
        assert!(inner.banner_label.label().contains("Mocked run"));
        drop(inner);
        assert!(weak.upgrade().is_some(), "root still owns the page state");
        drop(root);
        assert!(
            weak.upgrade().is_none(),
            "destroying the root releases PageInner"
        );
    }

    #[gtk::test]
    fn fixture_page_renders_adapter_paired_and_nearby_devices() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let (root, page) = fixture_page();
        let shown = texts(root.upcast_ref());
        assert!(shown.iter().any(|text| text == "QWER"), "adapter missing: {shown:?}");
        assert!(
            shown.iter().any(|text| text == "SoundCore Life Q30"),
            "connected audio device missing"
        );
        assert!(shown.iter().any(|text| text == "MX Master 3"));
        assert!(shown.iter().any(|text| text == "Keychron K3"));
        assert!(shown.iter().any(|text| text == "Battery 75%"));
        assert!(shown.iter().any(|text| text == "Connected"));
        assert!(shown.iter().any(|text| text.contains("Trusted")));
        assert!(shown.iter().any(|text| text == "WH-1000XM4"));
        assert!(shown.iter().any(|text| text == "Pixel 8"));
        assert!(shown.iter().any(|text| text == "Pair & Connect"));
        assert!(
            shown.iter().any(|text| text.contains("Mocked run")),
            "fixture banner missing: {shown:?}"
        );
        assert!(page.inner.audio_line.is_visible());
        assert!(!page.inner.power.widget().is_sensitive());
        assert!(!page.inner.scan.widget().is_sensitive());
    }

    #[gtk::test]
    fn status_updates_show_progress_and_inline_errors() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let (_root, page) = fixture_page();

        page.set_status(BluetoothStatus::Connecting {
            device: "MX Master 3".to_string(),
        });
        assert_eq!(
            page.inner.adapter_status.label().as_str(),
            "Connecting to MX Master 3…"
        );
        assert_eq!(
            page.inner.nearby_status.label().as_str(),
            "Connecting to MX Master 3…"
        );
        assert!(page.inner.status_spinner.is_visible());
        assert!(page.inner.nearby_spinner.is_visible());

        page.set_status(BluetoothStatus::Failed("Pairing rejected by device".to_string()));
        assert_eq!(
            page.inner.adapter_status.label().as_str(),
            "Pairing rejected by device"
        );
        assert_eq!(
            page.inner.nearby_status.label().as_str(),
            "Pairing rejected by device"
        );
        assert!(!page.inner.status_spinner.is_visible());

        page.set_status(BluetoothStatus::NoAdapter);
        assert!(
            page.inner
                .nearby_status
                .label()
                .as_str()
                .contains("No Bluetooth adapter")
        );
    }
}
