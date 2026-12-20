//! X11 side of the bridge: tray-manager selection, XEmbed docking and icons.
//!
//! The manager claims `_NET_SYSTEM_TRAY_S{screen}`, reparents docked tray
//! windows into offscreen containers, and tracks their pixels with the
//! Composite and DAMAGE extensions. All protocol work runs on the GLib main
//! thread; a reader thread only blocks on the X11 socket and forwards owned
//! events through an `async_channel`, so there is no polling.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::sync::Arc;

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::composite::{self, Redirect};
use x11rb::protocol::damage::{self, ReportLevel};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ChangeWindowAttributesAux,
    ClientMessageEvent, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux,
    EventMask, ImageFormat, KeyButMask, PropMode, SetMode, VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Side of the container window used for docked icons. This is the largest
/// size the tray protocol asks clients to render at.
const ICON_SIZE: u16 = 48;
/// Offscreen position; override-redirect containers never enter the desktop.
const OFFSCREEN: i16 = -10_000;
/// `CurrentTime` from the X11 protocol.
const CURRENT_TIME: u32 = 0;

/// `SYSTEM_TRAY_REQUEST_DOCK` from the system tray protocol.
pub const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
/// `SYSTEM_TRAY_BEGIN_MESSAGE`.
pub const SYSTEM_TRAY_BEGIN_MESSAGE: u32 = 1;
/// `SYSTEM_TRAY_CANCEL_MESSAGE`.
pub const SYSTEM_TRAY_CANCEL_MESSAGE: u32 = 2;
/// `XEMBED_EMBEDDED_NOTIFY`.
pub const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
/// `XEMBED_MAPPED` flag in `_XEMBED_INFO`.
pub const XEMBED_MAPPED: u32 = 1;

/// One decoded `_NET_SYSTEM_TRAY_OPCODE` message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayMessage {
    /// A client asks to be embedded.
    Dock(Window),
    /// A balloon message begins; ignored.
    BeginMessage,
    /// A balloon message was cancelled; ignored.
    CancelMessage,
    /// Unknown opcode; ignored.
    Unknown(u32),
}

/// Parses the five 32-bit words of a system tray client message.
#[must_use]
pub fn parse_tray_message(data: &[u32; 5]) -> TrayMessage {
    match data[1] {
        SYSTEM_TRAY_REQUEST_DOCK => TrayMessage::Dock(data[2]),
        SYSTEM_TRAY_BEGIN_MESSAGE => TrayMessage::BeginMessage,
        SYSTEM_TRAY_CANCEL_MESSAGE => TrayMessage::CancelMessage,
        other => TrayMessage::Unknown(other),
    }
}

/// Builds the data words of an `XEMBED_EMBEDDED_NOTIFY` message.
#[must_use]
pub fn xembed_embedded_notify(container: Window) -> [u32; 5] {
    [CURRENT_TIME, XEMBED_EMBEDDED_NOTIFY, container, 0, 0]
}

/// Parses `_XEMBED_INFO` (`version`, `flags`) and returns the flags.
#[must_use]
pub fn xembed_flags(values: &[u32]) -> Option<u32> {
    values.get(1).copied()
}

/// Decodes text from an X11 property.
///
/// `_NET_WM_NAME` is UTF-8; `WM_NAME` is usually Latin-1 `STRING` but may be
/// UTF-8 in practice, so invalid UTF-8 falls back to Latin-1 rather than being
/// replaced wholesale.
#[must_use]
pub fn decode_text(value: &[u8], type_: Atom, utf8_string: Atom, string: Atom) -> String {
    if type_ == utf8_string {
        return String::from_utf8_lossy(value).into_owned();
    }
    if type_ == string {
        return match std::str::from_utf8(value) {
            Ok(text) => text.to_owned(),
            Err(_) => value.iter().map(|&byte| byte as char).collect(),
        };
    }
    String::from_utf8_lossy(value).into_owned()
}

/// Parses `WM_CLASS` into `(instance, class)`.
#[must_use]
pub fn parse_wm_class(value: &[u8]) -> Option<(String, String)> {
    let mut parts = value.split(|&byte| byte == 0);
    let instance = parts.next().filter(|part| !part.is_empty())?;
    let class = parts.next().filter(|part| !part.is_empty())?;
    Some((
        String::from_utf8_lossy(instance).into_owned(),
        String::from_utf8_lossy(class).into_owned(),
    ))
}

/// Colour masks for one X11 visual.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PixelMasks {
    pub red: u32,
    pub green: u32,
    pub blue: u32,
}

/// Converts X11 `ZPixmap` bytes into network-order ARGB32.
///
/// X11 returns each pixel in the server's image byte order, with scanlines
/// padded to 32 bits. The visual's masks identify the channels; the alpha
/// channel is the complement of the RGB masks when the visual has one (32-bit
/// ARGB), otherwise every pixel is opaque.
#[must_use]
pub fn to_argb32(
    width: u16,
    height: u16,
    depth: u8,
    bits_per_pixel: u8,
    lsb_first: bool,
    masks: PixelMasks,
    data: &[u8],
) -> Option<Vec<u8>> {
    let width = usize::from(width);
    let height = usize::from(height);
    if width == 0 || height == 0 {
        return None;
    }
    let bytes_per_pixel = usize::from(bits_per_pixel / 8);
    if !matches!(bytes_per_pixel, 2 | 3 | 4) {
        return None;
    }
    let stride = (width * usize::from(bits_per_pixel) + 31) / 32 * 4;
    if data.len() < stride * height {
        return None;
    }

    let alpha_mask = if depth == 32 {
        !(masks.red | masks.green | masks.blue)
    } else {
        0
    };

    let mut out = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        let start = row * stride;
        for column in 0..width {
            let offset = start + column * bytes_per_pixel;
            let pixel = match bytes_per_pixel {
                4 => u32::from_le_bytes(data[offset..offset + 4].try_into().ok()?),
                3 => u32::from_le_bytes([data[offset], data[offset + 1], data[offset + 2], 0]),
                2 => u32::from_le_bytes([data[offset], data[offset + 1], 0, 0]),
                _ => return None,
            };
            let pixel = if lsb_first {
                pixel
            } else {
                reverse_bytes(pixel, bytes_per_pixel)
            };
            let alpha = if alpha_mask == 0 {
                0xff
            } else {
                channel(pixel, alpha_mask)
            };
            out.push(alpha);
            out.push(channel(pixel, masks.red));
            out.push(channel(pixel, masks.green));
            out.push(channel(pixel, masks.blue));
        }
    }
    Some(out)
}

fn reverse_bytes(value: u32, bytes: usize) -> u32 {
    match bytes {
        4 => value.swap_bytes(),
        3 => ((value & 0x0000_00ff) << 16) | (value & 0x0000_ff00) | ((value >> 16) & 0x0000_00ff),
        2 => ((value & 0x0000_00ff) << 8) | ((value >> 8) & 0x0000_00ff),
        _ => value,
    }
}

fn channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = mask.count_ones().min(8);
    let value = (pixel & mask) >> shift;
    if bits == 8 {
        (value & 0xff) as u8
    } else if bits == 0 {
        0
    } else {
        let maximum = (1u32 << bits) - 1;
        ((value * 255) / maximum).min(255) as u8
    }
}

/// Pixels ready for `org.kde.StatusNotifierItem.IconPixmap`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrayIcon {
    pub width: i32,
    pub height: i32,
    /// Network-order ARGB32, `width * height * 4` bytes.
    pub data: Vec<u8>,
}

/// Everything the D-Bus object needs about one docked item.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TraySnapshot {
    pub id: String,
    pub title: String,
    pub icon: Option<TrayIcon>,
}

/// What the main loop must do after one X11 event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Notification {
    /// A new tray window was docked.
    Docked(Window),
    /// A tray window disappeared or undocked.
    Undocked(Window),
    /// Title or `Id` changed.
    MetadataChanged(Window),
    /// DAMAGE arrived (or a new item needs a first capture).
    IconPending,
    /// The manager lost the selection or the server closed.
    Quit(String),
}

/// Owned events forwarded by the X11 reader thread.
#[derive(Debug)]
pub enum X11Event {
    Event(Event),
    Closed(String),
}

#[derive(Clone, Copy, Debug)]
struct VisualInfo {
    id: u32,
    depth: u8,
    class: VisualClass,
    masks: PixelMasks,
}

struct Atoms {
    selection: Atom,
    manager: Atom,
    opcode: Atom,
    orientation: Atom,
    visual: Atom,
    xembed: Atom,
    xembed_info: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    wm_name: Atom,
    wm_class: Atom,
}

struct TrayItem {
    window: Window,
    container: Window,
    colormap: u32,
    visual: VisualInfo,
    damage: u32,
    pixmap: Option<u32>,
    manual_redirect: bool,
    width: u16,
    height: u16,
    id: String,
    title: String,
    icon: Option<TrayIcon>,
    awaiting_map: bool,
}

/// The XEmbed tray manager.
pub struct X11Manager {
    conn: Arc<RustConnection>,
    root: Window,
    root_visual: VisualInfo,
    visuals: Vec<VisualInfo>,
    pixmap_formats: Vec<(u8, u8)>,
    image_lsb_first: bool,
    atoms: Atoms,
    manager: Window,
    items: BTreeMap<Window, TrayItem>,
    pending: BTreeSet<Window>,
}

impl X11Manager {
    /// Connects to `$DISPLAY`, claims the system tray selection and publishes
    /// the manager window properties.
    pub fn connect() -> Result<Self, Box<dyn Error>> {
        let (connection, screen_number) = RustConnection::connect(None)?;
        let connection = Arc::new(connection);
        let setup = connection.setup();
        let screen = setup
            .roots
            .get(screen_number)
            .ok_or("X11 screen number out of range")?
            .clone();

        let visuals = collect_visuals(&screen);
        let root_visual = visuals
            .iter()
            .find(|visual| visual.id == screen.root_visual)
            .copied()
            .unwrap_or(VisualInfo {
                id: screen.root_visual,
                depth: screen.root_depth,
                class: VisualClass::TRUE_COLOR,
                masks: PixelMasks {
                    red: 0x00ff_0000,
                    green: 0x0000_ff00,
                    blue: 0x0000_00ff,
                },
            });
        let tray_visual = visuals
            .iter()
            .find(|visual| visual.depth == 32 && visual.class == VisualClass::TRUE_COLOR)
            .copied()
            .unwrap_or(root_visual);

        let selection_name = format!("_NET_SYSTEM_TRAY_S{screen_number}");
        let intern = |name: &str| -> Result<Atom, Box<dyn Error>> {
            Ok(connection
                .intern_atom(false, name.as_bytes())?
                .reply()?
                .atom)
        };
        let atoms = Atoms {
            selection: intern(&selection_name)?,
            manager: intern("MANAGER")?,
            opcode: intern("_NET_SYSTEM_TRAY_OPCODE")?,
            orientation: intern("_NET_SYSTEM_TRAY_ORIENTATION")?,
            visual: intern("_NET_SYSTEM_TRAY_VISUAL")?,
            xembed: intern("_XEMBED")?,
            xembed_info: intern("_XEMBED_INFO")?,
            net_wm_name: intern("_NET_WM_NAME")?,
            utf8_string: intern("UTF8_STRING")?,
            wm_name: u32::from(AtomEnum::WM_NAME),
            wm_class: u32::from(AtomEnum::WM_CLASS),
        };

        let pixmap_formats = setup
            .pixmap_formats
            .iter()
            .map(|format| (format.depth, format.bits_per_pixel))
            .collect();
        let image_lsb_first =
            setup.image_byte_order == x11rb::protocol::xproto::ImageOrder::LSB_FIRST;

        let create_manager = |visual: VisualInfo| -> Result<(Window, u32), Box<dyn Error>> {
            let manager = connection.generate_id()?;
            let colormap = if visual.id == root_visual.id {
                0
            } else {
                let colormap = connection.generate_id()?;
                x11rb::protocol::xproto::create_colormap(
                    &connection,
                    ColormapAlloc::NONE,
                    colormap,
                    screen.root,
                    visual.id,
                )?;
                colormap
            };
            let aux = CreateWindowAux::new()
                .override_redirect(1u32)
                .background_pixel(0u32)
                .colormap(colormap)
                .event_mask(
                    EventMask::STRUCTURE_NOTIFY
                        | EventMask::SUBSTRUCTURE_NOTIFY
                        | EventMask::PROPERTY_CHANGE,
                );
            connection
                .create_window(
                    visual.depth,
                    manager,
                    screen.root,
                    OFFSCREEN,
                    OFFSCREEN,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.id,
                    &aux,
                )?
                .check()?;
            Ok((manager, colormap))
        };
        let (manager, manager_visual) = match create_manager(tray_visual) {
            Ok((manager, _)) => (manager, tray_visual),
            Err(error) => {
                // The advertised ARGB visual may not be usable for a window on
                // this server; the root visual is always valid.
                eprintln!(
                    "delima-xembed-sni: ARGB tray visual unavailable ({error}); using the root visual"
                );
                let (manager, _) = create_manager(root_visual)?;
                (manager, root_visual)
            }
        };
        connection.set_selection_owner(manager, atoms.selection, CURRENT_TIME)?;
        connection.change_property32(
            PropMode::REPLACE,
            manager,
            atoms.orientation,
            AtomEnum::CARDINAL,
            &[0],
        )?;
        connection.change_property32(
            PropMode::REPLACE,
            manager,
            atoms.visual,
            AtomEnum::VISUALID,
            &[manager_visual.id],
        )?;
        connection.map_window(manager)?;
        connection.flush()?;

        let owner = connection
            .get_selection_owner(atoms.selection)?
            .reply()?
            .owner;
        if owner != manager {
            return Err(
                format!("another system tray manager already owns {selection_name}").into(),
            );
        }

        broadcast_manager(
            &connection,
            screen.root,
            atoms.selection,
            atoms.manager,
            manager,
        )?;
        connection.flush()?;

        Ok(Self {
            conn: connection,
            root: screen.root,
            root_visual,
            visuals,
            pixmap_formats,
            image_lsb_first,
            atoms,
            manager,
            items: BTreeMap::new(),
            pending: BTreeSet::new(),
        })
    }

    /// Starts the blocking X11 reader thread.
    pub fn spawn_reader(&self) -> Result<async_channel::Receiver<X11Event>, std::io::Error> {
        let (sender, receiver) = async_channel::unbounded();
        let connection = Arc::clone(&self.conn);
        std::thread::Builder::new()
            .name("delima-xembed-sni-x11".to_owned())
            .spawn(move || {
                loop {
                    match connection.wait_for_event() {
                        Ok(event) => {
                            if sender.send_blocking(X11Event::Event(event)).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = sender.send_blocking(X11Event::Closed(error.to_string()));
                            break;
                        }
                    }
                }
            })?;
        Ok(receiver)
    }

    /// Handles one owned X11 event.
    pub fn handle_event(&mut self, event: Event) -> Vec<Notification> {
        match event {
            Event::ClientMessage(message) => self.client_message(message),
            Event::DestroyNotify(destroy) => self.forget(destroy.window),
            Event::UnmapNotify(unmap) => self.unmapped(unmap.window),
            Event::MapNotify(map) => {
                if let Some(item) = self.items.get_mut(&map.window) {
                    item.awaiting_map = false;
                }
                Vec::new()
            }
            Event::ReparentNotify(reparent) => {
                if self
                    .items
                    .get(&reparent.window)
                    .is_some_and(|item| reparent.parent != item.container)
                {
                    return self.forget(reparent.window);
                }
                Vec::new()
            }
            Event::ConfigureNotify(configure) => {
                if let Some(item) = self.items.get_mut(&configure.window) {
                    item.width = configure.width.max(1);
                    item.height = configure.height.max(1);
                    self.pending.insert(configure.window);
                    return vec![Notification::IconPending];
                }
                Vec::new()
            }
            Event::PropertyNotify(property) => {
                if !self.items.contains_key(&property.window) {
                    return Vec::new();
                }
                if property.atom == self.atoms.net_wm_name
                    || property.atom == self.atoms.wm_name
                    || property.atom == self.atoms.wm_class
                    || property.atom == self.atoms.xembed_info
                {
                    self.refresh_metadata(property.window);
                    return vec![Notification::MetadataChanged(property.window)];
                }
                Vec::new()
            }
            Event::DamageNotify(notify) => {
                let window = notify.drawable;
                if !self.items.contains_key(&window) {
                    return Vec::new();
                }
                let _ = damage::subtract(&self.conn, notify.damage, 0u32, 0u32);
                self.pending.insert(window);
                vec![Notification::IconPending]
            }
            Event::SelectionClear(clear) if clear.selection == self.atoms.selection => {
                vec![Notification::Quit(
                    "another system tray manager took the selection".to_owned(),
                )]
            }
            _ => Vec::new(),
        }
    }

    /// Captures every item whose DAMAGE arrived since the last refresh.
    pub fn flush_pending_icons(&mut self) -> Vec<(Window, TrayIcon)> {
        let pending = std::mem::take(&mut self.pending);
        let mut refreshed = Vec::new();
        for window in pending {
            if let Some(icon) = self.capture_icon(window) {
                if let Some(item) = self.items.get_mut(&window) {
                    item.icon = Some(icon.clone());
                }
                refreshed.push((window, icon));
            }
        }
        refreshed
    }

    /// Current D-Bus-visible state for one docked item.
    #[must_use]
    pub fn snapshot(&self, window: Window) -> Option<TraySnapshot> {
        self.items.get(&window).map(|item| TraySnapshot {
            id: item.id.clone(),
            title: item.title.clone(),
            icon: item.icon.clone(),
        })
    }

    /// Sends a synthetic pointer action to a docked tray window.
    pub fn activate(&mut self, window: Window, action: Click) {
        let Some(item) = self.items.get(&window) else {
            return;
        };
        let x = (i32::from(item.width) / 2).clamp(0, i32::from(i16::MAX)) as i16;
        let y = (i32::from(item.height) / 2).clamp(0, i32::from(i16::MAX)) as i16;
        match action {
            Click::Primary => self.send_button(window, 1, x, y),
            Click::Secondary => self.send_button(window, 2, x, y),
            Click::Context => self.send_button(window, 3, x, y),
            Click::Scroll(delta, horizontal) => {
                if delta == 0 {
                    return;
                }
                let button = if horizontal {
                    if delta < 0 { 6 } else { 7 }
                } else if delta < 0 {
                    5
                } else {
                    4
                };
                for _ in 0..delta.unsigned_abs().clamp(1, 10) {
                    self.send_button(window, button, x, y);
                }
            }
        }
    }

    fn send_button(&self, window: Window, button: u8, x: i16, y: i16) {
        for press in [true, false] {
            let event = x11rb::protocol::xproto::ButtonPressEvent {
                response_type: if press {
                    BUTTON_PRESS_EVENT
                } else {
                    BUTTON_RELEASE_EVENT
                },
                detail: button,
                time: CURRENT_TIME,
                root: self.root,
                event: window,
                child: 0,
                root_x: 0,
                root_y: 0,
                event_x: x,
                event_y: y,
                state: KeyButMask::from(0u16),
                same_screen: true,
                ..Default::default()
            };
            let _ = self
                .conn
                .send_event(false, window, EventMask::NO_EVENT, event);
        }
        let _ = self.conn.flush();
    }

    fn client_message(&mut self, message: ClientMessageEvent) -> Vec<Notification> {
        let data = message.data.as_data32();
        if message.type_ == self.atoms.manager
            && data[1] == self.atoms.selection
            && data[2] != self.manager
        {
            return vec![Notification::Quit(
                "another system tray manager replaced MANAGER".to_owned(),
            )];
        }
        if message.type_ == self.atoms.opcode {
            if let TrayMessage::Dock(window) = parse_tray_message(&data) {
                return self.dock(window);
            }
        }
        if message.type_ == self.atoms.xembed && message.window != 0 {
            // Tray clients mostly send REQUEST_FOCUS here. There is no keyboard
            // focus to hand out for an offscreen tray icon, so it is accepted
            // silently.
        }
        Vec::new()
    }

    fn dock(&mut self, window: Window) -> Vec<Notification> {
        if window == 0 || window == self.manager || self.items.contains_key(&window) {
            return Vec::new();
        }
        let Some(attributes) = self
            .conn
            .get_window_attributes(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            return Vec::new();
        };
        let visual = self
            .visuals
            .iter()
            .find(|visual| visual.id == attributes.visual)
            .copied()
            .unwrap_or(self.root_visual);

        let Ok(container) = self.conn.generate_id() else {
            return Vec::new();
        };
        let colormap = self.create_colormap(visual);
        let aux = CreateWindowAux::new()
            .override_redirect(1u32)
            .background_pixel(0u32)
            .colormap(colormap)
            .event_mask(
                EventMask::STRUCTURE_NOTIFY
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::PROPERTY_CHANGE,
            );
        let created = self
            .conn
            .create_window(
                visual.depth,
                container,
                self.root,
                OFFSCREEN,
                OFFSCREEN,
                ICON_SIZE,
                ICON_SIZE,
                0,
                WindowClass::INPUT_OUTPUT,
                visual.id,
                &aux,
            )
            .map(|cookie| cookie.check());
        if !created.is_ok_and(|result| result.is_ok()) {
            if colormap != 0 {
                let _ = self.conn.free_colormap(colormap);
            }
            return Vec::new();
        }

        let client_aux = ChangeWindowAttributesAux::new()
            .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE);
        let _ = self.conn.change_window_attributes(window, &client_aux);
        let _ = self.conn.change_save_set(SetMode::INSERT, window);
        if self.conn.reparent_window(window, container, 0, 0).is_err() {
            let _ = self.conn.destroy_window(container);
            if colormap != 0 {
                let _ = self.conn.free_colormap(colormap);
            }
            return Vec::new();
        }
        let _ = self.conn.configure_window(
            window,
            &ConfigureWindowAux::new()
                .x(0)
                .y(0)
                .width(u32::from(ICON_SIZE))
                .height(u32::from(ICON_SIZE)),
        );

        let damage = self.conn.generate_id().ok();
        let mut manual_redirect = false;
        if let Ok(cookie) = composite::redirect_window(&self.conn, window, Redirect::MANUAL) {
            manual_redirect = cookie.check().is_ok();
        }
        if !manual_redirect {
            let _ = composite::redirect_window(&self.conn, window, Redirect::AUTOMATIC)
                .map(|cookie| cookie.check());
        }

        let message = ClientMessageEvent::new(
            32,
            window,
            self.atoms.xembed,
            xembed_embedded_notify(container),
        );
        let _ = self
            .conn
            .send_event(false, window, EventMask::NO_EVENT, message);
        let map_client = self
            .read_xembed_flags(window)
            .is_none_or(|flags| flags & XEMBED_MAPPED != 0);
        let _ = self.conn.map_window(container);
        if map_client {
            let _ = self.conn.map_window(window);
        }

        let (id, title) = self.read_metadata(window);
        let damage = damage.unwrap_or_else(|| self.conn.generate_id().unwrap_or(0));
        self.items.insert(
            window,
            TrayItem {
                window,
                container,
                colormap,
                visual,
                damage,
                pixmap: None,
                manual_redirect,
                width: ICON_SIZE,
                height: ICON_SIZE,
                id,
                title,
                icon: None,
                awaiting_map: true,
            },
        );
        if damage != 0 {
            let _ = damage::create(&self.conn, damage, window, ReportLevel::NON_EMPTY);
        }
        self.pending.insert(window);
        let _ = self.conn.flush();
        vec![Notification::Docked(window), Notification::IconPending]
    }

    fn create_colormap(&self, visual: VisualInfo) -> u32 {
        if visual.id == self.root_visual.id {
            return 0;
        }
        let Ok(colormap) = self.conn.generate_id() else {
            return 0;
        };
        if x11rb::protocol::xproto::create_colormap(
            &self.conn,
            ColormapAlloc::NONE,
            colormap,
            self.root,
            visual.id,
        )
        .is_err()
        {
            return 0;
        }
        colormap
    }

    fn read_metadata(&self, window: Window) -> (String, String) {
        let class = self
            .conn
            .get_property(
                false,
                window,
                self.atoms.wm_class,
                AtomEnum::STRING,
                0,
                1024,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| parse_wm_class(&reply.value));
        let id = class
            .as_ref()
            .map(|(_, class)| class.clone())
            .or_else(|| class.as_ref().map(|(instance, _)| instance.clone()))
            .unwrap_or_else(|| format!("xembed-{window}"));
        let title = self
            .read_text(window, self.atoms.net_wm_name)
            .or_else(|| self.read_text(window, self.atoms.wm_name))
            .unwrap_or_else(|| id.clone());
        (id, title)
    }

    fn read_xembed_flags(&self, window: Window) -> Option<u32> {
        let reply = self
            .conn
            .get_property(
                false,
                window,
                self.atoms.xembed_info,
                AtomEnum::CARDINAL,
                0,
                2,
            )
            .ok()?
            .reply()
            .ok()?;
        let values = reply.value32()?.collect::<Vec<_>>();
        xembed_flags(&values)
    }

    fn read_text(&self, window: Window, property: Atom) -> Option<String> {
        let reply = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        if reply.format != 8 || reply.value.is_empty() {
            return None;
        }
        let text = decode_text(
            &reply.value,
            reply.type_,
            self.atoms.utf8_string,
            u32::from(AtomEnum::STRING),
        );
        let text = text.trim_matches('\0').trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    fn refresh_metadata(&mut self, window: Window) {
        let (id, title) = self.read_metadata(window);
        if let Some(item) = self.items.get_mut(&window) {
            item.id = id;
            item.title = title;
        }
    }

    fn unmapped(&mut self, window: Window) -> Vec<Notification> {
        let Some(item) = self.items.get(&window) else {
            return Vec::new();
        };
        if item.awaiting_map {
            return Vec::new();
        }
        self.forget(window)
    }

    fn forget(&mut self, window: Window) -> Vec<Notification> {
        let Some(item) = self.items.remove(&window) else {
            return Vec::new();
        };
        if item.damage != 0 {
            let _ = damage::destroy(&self.conn, item.damage);
        }
        if let Some(pixmap) = item.pixmap {
            let _ = self.conn.free_pixmap(pixmap);
        }
        let _ = self.conn.change_save_set(SetMode::DELETE, item.window);
        let _ = self.conn.reparent_window(item.window, self.root, 0, 0);
        let _ = self.conn.destroy_window(item.container);
        if item.colormap != 0 {
            let _ = self.conn.free_colormap(item.colormap);
        }
        let _ = self.conn.flush();
        vec![Notification::Undocked(window)]
    }

    fn capture_icon(&mut self, window: Window) -> Option<TrayIcon> {
        let (width, height, visual, manual_redirect) = {
            let item = self.items.get(&window)?;
            (
                item.width.max(1),
                item.height.max(1),
                item.visual,
                item.manual_redirect,
            )
        };
        let width = width.min(256);
        let height = height.min(256);

        // The named pixmap lives as long as the window: Composite updates it
        // in place, so each redraw only costs one GetImage. Naming needs a
        // mapped, redirected window, so it is attempted lazily until it works.
        let mut pixmap = self.items.get(&window).and_then(|item| item.pixmap);
        if manual_redirect && pixmap.is_none() {
            if let Ok(candidate) = self.conn.generate_id() {
                let named = composite::name_window_pixmap(&self.conn, window, candidate)
                    .map(|cookie| cookie.check());
                if named.is_ok_and(|result| result.is_ok()) {
                    pixmap = Some(candidate);
                    if let Some(item) = self.items.get_mut(&window) {
                        item.pixmap = Some(candidate);
                    }
                }
            }
        }

        let mut image = None;
        if let Some(pixmap) = pixmap {
            image = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, pixmap, 0, 0, width, height, !0)
                .ok()
                .and_then(|cookie| cookie.reply().ok());
        }
        if image.is_none() {
            image = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, window, 0, 0, width, height, !0)
                .ok()
                .and_then(|cookie| cookie.reply().ok());
        }
        let image = image?;
        let visual = self
            .visuals
            .iter()
            .find(|candidate| candidate.id == image.visual)
            .copied()
            .unwrap_or(visual);
        let bits_per_pixel = self
            .pixmap_formats
            .iter()
            .find(|(depth, _)| *depth == image.depth)
            .map_or(32, |(_, bits)| *bits);
        let data = to_argb32(
            width,
            height,
            image.depth,
            bits_per_pixel,
            self.image_lsb_first,
            visual.masks,
            &image.data,
        )?;
        Some(TrayIcon {
            width: i32::from(width),
            height: i32::from(height),
            data,
        })
    }
}

/// Pointer action requested through the StatusNotifierItem methods.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Click {
    Primary,
    Secondary,
    Context,
    Scroll(i32, bool),
}

fn broadcast_manager(
    connection: &RustConnection,
    root: Window,
    selection: Atom,
    manager: Atom,
    owner: Window,
) -> Result<(), Box<dyn Error>> {
    let message =
        ClientMessageEvent::new(32, root, manager, [CURRENT_TIME, selection, owner, 0, 0]);
    connection.send_event(false, root, EventMask::STRUCTURE_NOTIFY, message)?;
    Ok(())
}

fn collect_visuals(screen: &x11rb::protocol::xproto::Screen) -> Vec<VisualInfo> {
    let mut visuals = Vec::new();
    for depth in &screen.allowed_depths {
        for visual in &depth.visuals {
            visuals.push(VisualInfo {
                id: visual.visual_id,
                depth: depth.depth,
                class: visual.class,
                masks: PixelMasks {
                    red: visual.red_mask,
                    green: visual.green_mask,
                    blue: visual.blue_mask,
                },
            });
        }
    }
    visuals
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: u32 = 0x00ff_0000;
    const GREEN: u32 = 0x0000_ff00;
    const BLUE: u32 = 0x0000_00ff;
    const ARGB: PixelMasks = PixelMasks {
        red: RED,
        green: GREEN,
        blue: BLUE,
    };

    #[test]
    fn parses_dock_and_balloon_opcodes() {
        assert_eq!(
            parse_tray_message(&[0, SYSTEM_TRAY_REQUEST_DOCK, 42, 0, 0]),
            TrayMessage::Dock(42)
        );
        assert_eq!(
            parse_tray_message(&[0, SYSTEM_TRAY_BEGIN_MESSAGE, 0, 0, 0]),
            TrayMessage::BeginMessage
        );
        assert_eq!(
            parse_tray_message(&[0, SYSTEM_TRAY_CANCEL_MESSAGE, 0, 0, 0]),
            TrayMessage::CancelMessage
        );
        assert_eq!(
            parse_tray_message(&[0, 9, 0, 0, 0]),
            TrayMessage::Unknown(9)
        );
    }

    #[test]
    fn xembed_embedded_notify_names_the_container() {
        assert_eq!(xembed_embedded_notify(0x1234), [0, 0, 0x1234, 0, 0]);
        assert_eq!(xembed_flags(&[0, XEMBED_MAPPED]), Some(XEMBED_MAPPED));
        assert_eq!(xembed_flags(&[0]), None);
    }

    #[test]
    fn parses_wm_class_and_rejects_malformed_values() {
        assert_eq!(
            parse_wm_class(b"wine\0Wine\0"),
            Some(("wine".to_owned(), "Wine".to_owned()))
        );
        assert_eq!(
            parse_wm_class(b"java\0Java\0extra\0"),
            Some(("java".to_owned(), "Java".to_owned()))
        );
        assert_eq!(parse_wm_class(b"\0Wine\0"), None);
        assert_eq!(parse_wm_class(b"Wine\0"), None);
        assert_eq!(parse_wm_class(b""), None);
    }

    #[test]
    fn decodes_utf8_and_latin1_properties() {
        let utf8 = 10;
        let string = 11;
        assert_eq!(decode_text("héllo".as_bytes(), utf8, utf8, string), "héllo");
        // Latin-1 0xe9 is not valid UTF-8; it must not become U+FFFD.
        assert_eq!(decode_text(&[0x68, 0xe9], string, utf8, string), "hé");
        assert_eq!(decode_text(&[0xff], utf8, utf8, string), "\u{fffd}");
    }

    #[test]
    fn converts_lsb_argb32_pixels() {
        // 0x80123456: alpha 0x80, red 0x12, green 0x34, blue 0x56.
        let data = [0x56, 0x34, 0x12, 0x80];
        assert_eq!(
            to_argb32(1, 1, 32, 32, true, ARGB, &data),
            Some(vec![0x80, 0x12, 0x34, 0x56])
        );
    }

    #[test]
    fn converts_msb_argb32_pixels() {
        let data = [0x80, 0x12, 0x34, 0x56];
        assert_eq!(
            to_argb32(1, 1, 32, 32, false, ARGB, &data),
            Some(vec![0x80, 0x12, 0x34, 0x56])
        );
    }

    #[test]
    fn converts_bgra_visual_pixels() {
        // A BGR-ordered visual: red mask 0x0000ff, blue mask 0xff0000.
        let masks = PixelMasks {
            red: BLUE,
            green: GREEN,
            blue: RED,
        };
        // Pixel value 0x8000_3412 in a BGR visual: alpha 0x80, red 0x12, green 0x34, blue 0x00.
        let data = [0x12, 0x34, 0x00, 0x80];
        assert_eq!(
            to_argb32(1, 1, 32, 32, true, masks, &data),
            Some(vec![0x80, 0x12, 0x34, 0x00])
        );
    }

    #[test]
    fn converts_24bit_rgbx_written_in_32bit_slots() {
        // 24-bit visual, 32 bits per pixel: the X byte is padding.
        let data = [0x56, 0x34, 0x12, 0x00];
        assert_eq!(
            to_argb32(1, 1, 24, 32, true, ARGB, &data),
            Some(vec![0xff, 0x12, 0x34, 0x56])
        );
    }

    #[test]
    fn converts_24bit_pixels_without_padding_byte() {
        // One 24bpp pixel plus the 32-bit scanline pad byte.
        let data = [0x56, 0x34, 0x12, 0x00];
        assert_eq!(
            to_argb32(1, 1, 24, 24, true, ARGB, &data),
            Some(vec![0xff, 0x12, 0x34, 0x56])
        );
    }

    #[test]
    fn honours_scanline_padding() {
        // Width 3 at 24bpp: 9 bytes padded to 12 per row.
        let mut data = vec![0u8; 24];
        data[0..3].copy_from_slice(&[0x00, 0x00, 0xff]); // row 0, pixel 0: red
        data[12..15].copy_from_slice(&[0xff, 0x00, 0x00]); // row 1, pixel 0: blue
        let pixels = to_argb32(3, 2, 24, 24, true, ARGB, &data).expect("converted");
        assert_eq!(&pixels[0..4], &[0xff, 0xff, 0x00, 0x00]);
        // Row 1 starts at byte 12 of the source, pixel 3 of the output.
        assert_eq!(&pixels[3 * 4..3 * 4 + 4], &[0xff, 0x00, 0x00, 0xff]);
    }

    #[test]
    fn rejects_truncated_and_empty_images() {
        let data = [0u8; 3];
        assert_eq!(to_argb32(0, 1, 32, 32, true, ARGB, &data), None);
        assert_eq!(to_argb32(1, 0, 32, 32, true, ARGB, &data), None);
        assert_eq!(to_argb32(2, 2, 32, 32, true, ARGB, &data), None);
        assert_eq!(to_argb32(1, 1, 32, 8, true, ARGB, &data), None);
    }
}
