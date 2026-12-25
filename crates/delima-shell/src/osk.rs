//! Shell-hosted on-screen keyboard with explicit triggers.
//!
//! The keyboard is an interactive layer surface (`delima-osk`) anchored to the
//! bottom edge, with exclusive zone `0` so showing it never shifts windows and
//! `KeyboardMode::None` so clicking a key never steals focus from the app being
//! typed into. Keys send raw evdev `InjectKey` commands to the compositor.
//!
//! Auto-show on text-field focus is deliberately absent: `zwp_text_input_v3`
//! does not expose an "enabled" state through smithay's `TextInputSeat`, so the
//! shell has no signal to react to. Every trigger is explicit: the panel
//! indicator (always available), an optional controller hold, an optional mouse
//! button on the indicator, and an optional tablet barrel binding.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Label, Orientation};

use crate::ipc::Command;
use crate::quick_state::{OskGamepadButton, OskMouseButton, OskTabletButton, QuickState};
use crate::shell_ipc::Bridge;
use crate::shell_ui::glass_box;

/// Raw evdev key codes used by the on-screen layout.
///
/// These are Linux `input-event-codes.h` values (not XKB keycodes): `30` is
/// `a`, matching what `input::key_tap` documents and what the compositor's
/// `InjectKey` accepts.
pub const KEY_BACKSPACE: u32 = 14;
pub const KEY_TAB: u32 = 15;
pub const KEY_ENTER: u32 = 28;
pub const KEY_LEFTSHIFT: u32 = 42;
pub const KEY_SPACE: u32 = 57;
pub const KEY_UP: u32 = 103;
pub const KEY_LEFT: u32 = 105;
pub const KEY_RIGHT: u32 = 106;
pub const KEY_DOWN: u32 = 108;

/// Duration `Select`/`Back` must be held before the controller trigger fires.
pub const GAMEPAD_HOLD: Duration = Duration::from_millis(1_000);

/// What a key does when pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    /// Emit this raw evdev key code.
    Emit(u32),
    /// One-shot Shift modifier for the next emitted key.
    Shift,
}

/// One key in the on-screen grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyDef {
    /// Always-present text label.
    pub label: &'static str,
    /// Action sent to the compositor.
    pub action: KeyAction,
    /// Relative width in key units (1 is a normal square key).
    pub width: u8,
}

const fn emit(label: &'static str, keycode: u32, width: u8) -> KeyDef {
    KeyDef {
        label,
        action: KeyAction::Emit(keycode),
        width,
    }
}

const fn key(label: &'static str, keycode: u32) -> KeyDef {
    emit(label, keycode, 1)
}

const fn shift() -> KeyDef {
    KeyDef {
        label: "Shift",
        action: KeyAction::Shift,
        width: 2,
    }
}

const fn space() -> KeyDef {
    emit("Space", KEY_SPACE, 6)
}

/// Compact QWERTY grid with a number row and every required control key.
pub const LAYOUT: &[&[KeyDef]] = &[
    &[
        key("1", 2),
        key("2", 3),
        key("3", 4),
        key("4", 5),
        key("5", 6),
        key("6", 7),
        key("7", 8),
        key("8", 9),
        key("9", 10),
        key("0", 11),
        key("-", 12),
        key("=", 13),
        emit("Backspace", KEY_BACKSPACE, 2),
    ],
    &[
        emit("Tab", KEY_TAB, 1),
        key("q", 16),
        key("w", 17),
        key("e", 18),
        key("r", 19),
        key("t", 20),
        key("y", 21),
        key("u", 22),
        key("i", 23),
        key("o", 24),
        key("p", 25),
        key("[", 26),
        key("]", 27),
        key("\\", 43),
    ],
    &[
        key("a", 30),
        key("s", 31),
        key("d", 32),
        key("f", 33),
        key("g", 34),
        key("h", 35),
        key("j", 36),
        key("k", 37),
        key("l", 38),
        key(";", 39),
        key("'", 40),
        emit("Enter", KEY_ENTER, 2),
    ],
    &[
        shift(),
        key("z", 44),
        key("x", 45),
        key("c", 46),
        key("v", 47),
        key("b", 48),
        key("n", 49),
        key("m", 50),
        key(",", 51),
        key(".", 52),
        key("/", 53),
        key("↑", KEY_UP),
    ],
    &[
        key("←", KEY_LEFT),
        key("↓", KEY_DOWN),
        key("→", KEY_RIGHT),
        space(),
    ],
];

/// Finds a key by its unique text label.
#[must_use]
pub fn find_key(label: &str) -> Option<&'static KeyDef> {
    LAYOUT
        .iter()
        .flat_map(|row| row.iter())
        .find(|key| key.label == label)
}

fn inject(keycode: u32, pressed: bool) -> Command {
    Command::InjectKey { keycode, pressed }
}

/// Pure on-screen keyboard model: visibility, held keys, one-shot Shift and
/// explicit trigger evaluation. No GTK or IPC side effects, so every rule is
/// unit-testable.
pub struct Osk {
    quick: QuickState,
    visible: bool,
    shift: bool,
    held: Vec<u32>,
    shifted_key: Option<u32>,
    gamepad_down: Option<(OskGamepadButton, Duration)>,
    gamepad_fired: bool,
}

impl Osk {
    /// Creates a hidden keyboard bound to the live trigger settings.
    #[must_use]
    pub fn new(quick: QuickState) -> Self {
        Self {
            quick,
            visible: false,
            shift: false,
            held: Vec::new(),
            shifted_key: None,
            gamepad_down: None,
            gamepad_fired: false,
        }
    }

    /// Whether the keyboard surface is currently open.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Whether one-shot Shift is armed for the next key press.
    #[must_use]
    pub fn shift_active(&self) -> bool {
        self.shift
    }

    /// Whether a controller hold is still being timed.
    #[must_use]
    pub fn controller_pending(&self) -> bool {
        self.gamepad_down.is_some() && !self.gamepad_fired
    }

    /// Toggles visibility and returns any release commands for held keys.
    pub fn toggle(&mut self) -> Vec<Command> {
        if self.visible {
            self.close()
        } else {
            self.visible = true;
            self.shift = false;
            self.shifted_key = None;
            Vec::new()
        }
    }

    /// Always-available panel-indicator toggle, independent of settings.
    pub fn panel_toggle(&mut self) -> Vec<Command> {
        self.toggle()
    }

    /// Closes the keyboard and releases every key it currently holds.
    ///
    /// Keys are released in reverse press order so a held Shift is released
    /// after the key it modified.
    pub fn close(&mut self) -> Vec<Command> {
        self.visible = false;
        self.shift = false;
        self.shifted_key = None;
        let mut commands = Vec::with_capacity(self.held.len());
        for keycode in self.held.drain(..).rev() {
            commands.push(inject(keycode, false));
        }
        commands
    }

    /// Handles a key press and returns the commands to send.
    ///
    /// A held key stays held until [`Self::release_key`] or [`Self::close`].
    pub fn press_key(&mut self, key: &KeyDef) -> Vec<Command> {
        if !self.visible {
            return Vec::new();
        }
        let KeyAction::Emit(keycode) = key.action else {
            self.shift = !self.shift;
            return Vec::new();
        };
        if self.held.contains(&keycode) {
            return Vec::new();
        }
        let mut commands = Vec::new();
        if self.shift && keycode != KEY_LEFTSHIFT {
            if !self.held.contains(&KEY_LEFTSHIFT) {
                self.held.push(KEY_LEFTSHIFT);
                commands.push(inject(KEY_LEFTSHIFT, true));
            }
            self.shift = false;
            self.shifted_key = Some(keycode);
        }
        self.held.push(keycode);
        commands.push(inject(keycode, true));
        commands
    }

    /// Handles a key release and returns the commands to send.
    pub fn release_key(&mut self, key: &KeyDef) -> Vec<Command> {
        if !self.visible {
            return Vec::new();
        }
        let KeyAction::Emit(keycode) = key.action else {
            return Vec::new();
        };
        let mut commands = Vec::new();
        if let Some(index) = self.held.iter().position(|held| *held == keycode) {
            self.held.remove(index);
            commands.push(inject(keycode, false));
        }
        if self.shifted_key == Some(keycode) {
            self.shifted_key = None;
            if let Some(index) = self.held.iter().position(|held| *held == KEY_LEFTSHIFT) {
                self.held.remove(index);
                commands.push(inject(KEY_LEFTSHIFT, false));
            }
        }
        commands
    }

    /// Mouse trigger: fires only when enabled and bound to `button`.
    ///
    /// `None` means the trigger did not fire; `Some` carries the release
    /// commands when the toggle closed a keyboard holding keys.
    pub fn mouse_trigger(&mut self, button: OskMouseButton) -> Option<Vec<Command>> {
        if !self.quick.osk_mouse() || self.quick.osk_mouse_button() != button {
            return None;
        }
        Some(self.toggle())
    }

    /// Tablet barrel trigger: fires on press only when enabled and bound.
    pub fn tablet_trigger(
        &mut self,
        button: OskTabletButton,
        pressed: bool,
    ) -> Option<Vec<Command>> {
        if !pressed {
            return None;
        }
        if !self.quick.osk_tablet() || self.quick.osk_tablet_button() != button {
            return None;
        }
        Some(self.toggle())
    }

    /// Controller button press/release. Holding the bound button starts the
    /// one-second timer; [`Self::controller_tick`] performs the toggle.
    pub fn controller_button(
        &mut self,
        button: OskGamepadButton,
        pressed: bool,
        now: Duration,
    ) -> Vec<Command> {
        let configured =
            self.quick.osk_controller() && self.quick.osk_controller_button() == button;
        if !configured {
            if !pressed && self.gamepad_down.is_some_and(|(held, _)| held == button) {
                self.gamepad_down = None;
                self.gamepad_fired = false;
            }
            return Vec::new();
        }
        if pressed {
            if self.gamepad_down.is_none() {
                self.gamepad_down = Some((button, now));
                self.gamepad_fired = false;
            }
        } else if self.gamepad_down.is_some_and(|(held, _)| held == button) {
            self.gamepad_down = None;
            self.gamepad_fired = false;
        }
        Vec::new()
    }

    /// Advances the controller hold timer; fires once per held press.
    pub fn controller_tick(&mut self, now: Duration) -> Option<Vec<Command>> {
        if !self.quick.osk_controller() {
            return None;
        }
        let Some((button, start)) = self.gamepad_down else {
            return None;
        };
        if self.quick.osk_controller_button() != button {
            return None;
        }
        if !self.gamepad_fired && now.saturating_sub(start) >= GAMEPAD_HOLD {
            self.gamepad_fired = true;
            return Some(self.toggle());
        }
        None
    }
}

/// On-screen keyboard GTK widget.
#[derive(Clone)]
pub struct OskWidget {
    root: GtkBox,
    shift_button: Button,
    model: Rc<RefCell<Osk>>,
}

impl OskWidget {
    /// Builds the key grid for `model`; commands go straight to `bridge`.
    #[must_use]
    pub fn new(model: Rc<RefCell<Osk>>, bridge: Bridge) -> Self {
        let root = glass_box(Orientation::Vertical, 6, "tupai-osk");
        root.set_halign(Align::Center);
        root.set_valign(Align::End);

        let shift_slot: Rc<RefCell<Option<Button>>> = Rc::new(RefCell::new(None));

        for row_defs in LAYOUT {
            let row = GtkBox::new(Orientation::Horizontal, 4);
            row.set_halign(Align::Center);
            for key in row_defs.iter() {
                let key = *key;
                let button = Button::new();
                button.add_css_class("tupai-osk-key");
                if key.width > 1 {
                    button.add_css_class("tupai-osk-key-wide");
                }
                button.set_size_request(i32::from(key.width) * 40, 40);
                button.set_tooltip_text(Some(key.label));
                button.update_property(&[gtk::accessible::Property::Label(key.label)]);
                let caption = Label::new(Some(key.label));
                caption.set_halign(Align::Center);
                caption.set_valign(Align::Center);
                button.set_child(Some(&caption));
                if key.action == KeyAction::Shift {
                    *shift_slot.borrow_mut() = Some(button.clone());
                }

                let gesture_recent: Rc<Cell<Option<std::time::Instant>>> = Rc::new(Cell::new(None));
                let click = gtk::GestureClick::new();
                click.set_button(gtk::gdk::BUTTON_PRIMARY);
                click.set_propagation_phase(gtk::PropagationPhase::Capture);
                {
                    let model = model.clone();
                    let bridge = bridge.clone();
                    let shift_slot = shift_slot.clone();
                    let gesture_recent = gesture_recent.clone();
                    click.connect_pressed(move |_, _, _, _| {
                        gesture_recent.set(Some(std::time::Instant::now()));
                        let commands = model.borrow_mut().press_key(&key);
                        for command in commands {
                            bridge.send(command);
                        }
                        sync_shift_style(&model, &shift_slot);
                    });
                }
                {
                    let model = model.clone();
                    let bridge = bridge.clone();
                    let shift_slot = shift_slot.clone();
                    let gesture_recent = gesture_recent.clone();
                    click.connect_released(move |_, _, _, _| {
                        gesture_recent.set(Some(std::time::Instant::now()));
                        let commands = model.borrow_mut().release_key(&key);
                        for command in commands {
                            bridge.send(command);
                        }
                        sync_shift_style(&model, &shift_slot);
                    });
                }
                button.add_controller(click);
                // Accessible/keyboard activation emits `clicked` without a
                // pointer gesture: tap the key once. Pointer clicks are
                // suppressed because their press/release already emitted the
                // held-key edges milliseconds earlier.
                {
                    let model = model.clone();
                    let bridge = bridge.clone();
                    let shift_slot = shift_slot.clone();
                    let gesture_recent = gesture_recent.clone();
                    button.connect_clicked(move |_| {
                        if gesture_recent
                            .get()
                            .is_some_and(|at| at.elapsed() < Duration::from_millis(300))
                        {
                            return;
                        }
                        let mut commands = model.borrow_mut().press_key(&key);
                        commands.extend(model.borrow_mut().release_key(&key));
                        for command in commands {
                            bridge.send(command);
                        }
                        sync_shift_style(&model, &shift_slot);
                    });
                }
                row.append(&button);
            }
            root.append(&row);
        }

        let shift_button = shift_slot.borrow().clone().unwrap_or_else(Button::new);
        Self {
            root,
            shift_button,
            model,
        }
    }

    /// The root widget hosted by the `delima-osk` layer surface.
    #[must_use]
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Applies the one-shot Shift highlight.
    pub fn set_shift_active(&self, active: bool) {
        if active {
            self.shift_button.add_css_class("tupai-osk-key-active");
        } else {
            self.shift_button.remove_css_class("tupai-osk-key-active");
        }
    }

    /// Re-reads Shift state from the model (used after programmatic closes).
    pub fn sync_shift(&self) {
        self.set_shift_active(self.model.borrow().shift_active());
    }
}

fn sync_shift_style(model: &Rc<RefCell<Osk>>, slot: &Rc<RefCell<Option<Button>>>) {
    if let Some(button) = slot.borrow().as_ref() {
        if model.borrow().shift_active() {
            button.add_css_class("tupai-osk-key-active");
        } else {
            button.remove_css_class("tupai-osk-key-active");
        }
    }
}

/// Converts a GTK/GDK button number into the persisted mouse binding.
#[must_use]
pub fn mouse_button_from_gtk(button: u32) -> Option<OskMouseButton> {
    OskMouseButton::from_gtk_button(button)
}

/// Localised label for a gamepad control mode.
#[must_use]
pub fn gamepad_mode_label(mode: crate::ipc::ControlModeWire) -> String {
    use crate::ipc::ControlModeWire;
    tupai::i18n::tr(match mode {
        ControlModeWire::Normal => "osk.gamepad.mode.normal",
        ControlModeWire::Armed => "osk.gamepad.mode.armed",
        ControlModeWire::Control => "osk.gamepad.mode.control",
    })
}

/// Localised panel keyboard-indicator text: keyboard state and gamepad mode.
#[must_use]
pub fn panel_indicator_text(visible: bool, mode: crate::ipc::ControlModeWire) -> String {
    let keyboard = if visible {
        tupai::i18n::tr("osk.state.on")
    } else {
        tupai::i18n::tr("osk.state.off")
    };
    let mode = gamepad_mode_label(mode);
    tupai::i18n::tr_args(
        "osk.indicator.state",
        &[("keyboard", &keyboard), ("mode", &mode)],
    )
}

thread_local! {
    static GAMEPAD_SINK: RefCell<Option<Rc<dyn Fn(OskGamepadButton, bool)>>> =
        const { RefCell::new(None) };
}

static GAMEPAD_WATCHER_STARTED: AtomicBool = AtomicBool::new(false);

/// Starts the shell-side gamepad button watcher once.
///
/// The compositor reads gamepads non-exclusively, so the shell can read the
/// same `/dev/input/event*` nodes without stealing events. Only the configured
/// button's press/release edges reach the main loop.
pub fn install_gamepad_watcher(sink: Rc<dyn Fn(OskGamepadButton, bool)>) {
    GAMEPAD_SINK.with(|slot| *slot.borrow_mut() = Some(sink));
    if GAMEPAD_WATCHER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("delima-osk-gamepad".into())
        .spawn(watch_evdev);
}

/// Removes an evdev path from the active-reader set when its reader exits so
/// hotplugged devices reusing the same `/dev/input/event*` node are re-opened.
struct ActiveEvdevGuard {
    active: Arc<Mutex<HashSet<PathBuf>>>,
    path: PathBuf,
}

impl Drop for ActiveEvdevGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.active.lock() {
            set.remove(&self.path);
        }
    }
}

fn watch_evdev() {
    let active: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    loop {
        if let Ok(entries) = fs::read_dir("/dev/input") {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !name.starts_with("event") {
                    continue;
                }
                let inserted = active
                    .lock()
                    .is_ok_and(|mut set| set.insert(path.clone()));
                if inserted {
                    let thread_active = Arc::clone(&active);
                    let reader_path = path.clone();
                    let spawn = std::thread::Builder::new()
                        .name("delima-osk-evdev".into())
                        .spawn(move || {
                            let _guard = ActiveEvdevGuard {
                                active: thread_active,
                                path: reader_path.clone(),
                            };
                            read_evdev(&reader_path);
                        });
                    if spawn.is_err()
                        && let Ok(mut set) = active.lock()
                    {
                        set.remove(&path);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn read_evdev(path: &Path) {
    let Ok(mut file) = fs::File::open(path) else {
        return;
    };
    let event_size = input_event_size();
    let mut buffer = vec![0_u8; event_size];
    loop {
        if file.read_exact(&mut buffer).is_err() {
            break;
        }
        let Some((kind, code, value)) = decode_input_event(&buffer) else {
            continue;
        };
        // EV_KEY only; 2 is autorepeat and must not re-arm the hold timer.
        if kind != 1 || (value != 0 && value != 1) {
            continue;
        }
        let Some(button) = OskGamepadButton::from_evdev_code(code) else {
            continue;
        };
        let pressed = value == 1;
        let context = gtk::glib::MainContext::default();
        context.invoke(move || {
            GAMEPAD_SINK.with(|slot| {
                if let Some(callback) = slot.borrow().as_ref() {
                    callback(button, pressed);
                }
            });
        });
    }
}

fn input_event_size() -> usize {
    std::mem::size_of::<isize>() * 2 + 8
}

/// Decodes one Linux `struct input_event`: timeval, then type, code, value.
fn decode_input_event(bytes: &[u8]) -> Option<(u16, u16, i32)> {
    let timeval = std::mem::size_of::<isize>() * 2;
    if bytes.len() < timeval + 8 {
        return None;
    }
    let kind = u16::from_ne_bytes([bytes[timeval], bytes[timeval + 1]]);
    let code = u16::from_ne_bytes([bytes[timeval + 2], bytes[timeval + 3]]);
    let value = i32::from_ne_bytes([
        bytes[timeval + 4],
        bytes[timeval + 5],
        bytes[timeval + 6],
        bytes[timeval + 7],
    ]);
    Some((kind, code, value))
}

/// i18n keys introduced by this slice; the catalog test checks all three files.
pub const NEW_I18N_KEYS: &[&str] = &[
    "osk.indicator.tooltip",
    "osk.indicator.state",
    "osk.state.on",
    "osk.state.off",
    "osk.gamepad.mode.normal",
    "osk.gamepad.mode.armed",
    "osk.gamepad.mode.control",
    "osk.gamepad.prompt.title",
    "osk.gamepad.prompt.body",
    "osk.gamepad.prompt.app",
    "osk.gamepad.exited.title",
    "osk.gamepad.exited.body",
    "osk.settings.title",
    "osk.settings.controller",
    "osk.settings.controller.hint",
    "osk.settings.mouse",
    "osk.settings.mouse.hint",
    "osk.settings.tablet",
    "osk.settings.tablet.hint",
    "osk.settings.binding",
    "osk.settings.note",
    "osk.binding.gamepad.south",
    "osk.binding.gamepad.east",
    "osk.binding.gamepad.west",
    "osk.binding.gamepad.north",
    "osk.binding.gamepad.lb",
    "osk.binding.gamepad.rb",
    "osk.binding.gamepad.lt",
    "osk.binding.gamepad.rt",
    "osk.binding.gamepad.start",
    "osk.binding.gamepad.select",
    "osk.binding.gamepad.dpad_up",
    "osk.binding.gamepad.dpad_down",
    "osk.binding.gamepad.dpad_left",
    "osk.binding.gamepad.dpad_right",
    "osk.binding.gamepad.left_stick",
    "osk.binding.gamepad.right_stick",
    "osk.binding.mouse.left",
    "osk.binding.mouse.middle",
    "osk.binding.mouse.right",
    "osk.binding.mouse.side",
    "osk.binding.mouse.extra",
    "osk.binding.tablet.barrel1",
    "osk.binding.tablet.barrel2",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn open_osk() -> (QuickState, Osk) {
        let quick = QuickState::new();
        let mut osk = Osk::new(quick.clone());
        let _ = osk.panel_toggle();
        assert!(osk.is_visible());
        (quick, osk)
    }

    #[test]
    fn key_press_and_release_send_inject_key_edges() {
        let (_, mut osk) = open_osk();
        let key = find_key("a").expect("a key");
        assert_eq!(
            osk.press_key(key),
            vec![Command::InjectKey {
                keycode: 30,
                pressed: true,
            }]
        );
        // A held key emits nothing further until its release.
        assert!(osk.press_key(key).is_empty());
        assert_eq!(
            osk.release_key(key),
            vec![Command::InjectKey {
                keycode: 30,
                pressed: false,
            }]
        );
    }

    #[test]
    fn a_held_key_stays_held_until_released_or_closed() {
        let (_, mut osk) = open_osk();
        let a = find_key("a").expect("a key");
        assert_eq!(
            osk.press_key(a),
            vec![Command::InjectKey {
                keycode: 30,
                pressed: true,
            }]
        );
        // Pressing the same key again repeats nothing (no auto-release).
        assert!(osk.press_key(a).is_empty());
        assert_eq!(
            osk.close(),
            vec![Command::InjectKey {
                keycode: 30,
                pressed: false,
            }]
        );
        assert!(!osk.is_visible());
    }

    #[test]
    fn closing_while_shift_and_a_key_are_held_releases_both() {
        let (_, mut osk) = open_osk();
        let shift_key = find_key("Shift").expect("Shift");
        let a = find_key("a").expect("a key");
        assert!(osk.press_key(shift_key).is_empty());
        assert_eq!(
            osk.press_key(a),
            vec![
                Command::InjectKey {
                    keycode: KEY_LEFTSHIFT,
                    pressed: true,
                },
                Command::InjectKey {
                    keycode: 30,
                    pressed: true,
                },
            ]
        );
        assert_eq!(
            osk.panel_toggle(),
            vec![
                Command::InjectKey {
                    keycode: 30,
                    pressed: false,
                },
                Command::InjectKey {
                    keycode: KEY_LEFTSHIFT,
                    pressed: false,
                },
            ]
        );
    }

    #[test]
    fn shift_is_one_shot_for_exactly_one_key_press() {
        let (_, mut osk) = open_osk();
        let shift_key = find_key("Shift").expect("Shift");
        let a = find_key("a").expect("a key");
        let b = find_key("b").expect("b key");

        assert!(osk.press_key(shift_key).is_empty());
        assert!(osk.shift_active());
        assert_eq!(
            osk.press_key(a),
            vec![
                Command::InjectKey {
                    keycode: KEY_LEFTSHIFT,
                    pressed: true,
                },
                Command::InjectKey {
                    keycode: 30,
                    pressed: true,
                },
            ]
        );
        assert!(!osk.shift_active(), "Shift clears after one key press");
        assert_eq!(
            osk.release_key(a),
            vec![
                Command::InjectKey {
                    keycode: 30,
                    pressed: false,
                },
                Command::InjectKey {
                    keycode: KEY_LEFTSHIFT,
                    pressed: false,
                },
            ]
        );
        assert_eq!(
            osk.press_key(b),
            vec![Command::InjectKey {
                keycode: 48,
                pressed: true,
            }],
            "the second key is unshifted"
        );
    }

    #[test]
    fn every_key_has_a_text_label_and_valid_evdev_code() {
        for row in LAYOUT {
            for key in *row {
                assert!(!key.label.trim().is_empty(), "label-less key");
                if let KeyAction::Emit(code) = key.action {
                    assert!(code > 0, "{} has zero keycode", key.label);
                }
            }
        }
        for required in [
            "1",
            "0",
            "q",
            "p",
            "a",
            "l",
            "z",
            "m",
            "Shift",
            "Backspace",
            "Enter",
            "Space",
            "Tab",
            "←",
            "↓",
            "↑",
            "→",
        ] {
            assert!(find_key(required).is_some(), "missing key {required}");
        }
    }

    #[test]
    fn each_trigger_toggles_the_keyboard_independently() {
        // Controller: default Select held for one second.
        let quick = QuickState::new();
        quick.set_osk_controller(true);
        let mut osk = Osk::new(quick);
        assert!(
            osk.controller_button(OskGamepadButton::Select, true, Duration::ZERO)
                .is_empty()
        );
        assert!(osk.controller_tick(Duration::from_millis(999)).is_none());
        assert!(!osk.is_visible());
        assert!(osk.controller_tick(GAMEPAD_HOLD).is_some());
        assert!(osk.is_visible());
        // Holding past the threshold never re-fires.
        assert!(
            osk.controller_tick(GAMEPAD_HOLD + Duration::from_secs(1))
                .is_none()
        );
        assert!(
            osk.controller_button(OskGamepadButton::Select, false, GAMEPAD_HOLD)
                .is_empty()
        );

        // Mouse: default middle button on the panel indicator.
        let quick = QuickState::new();
        quick.set_osk_mouse(true);
        let mut osk = Osk::new(quick);
        assert!(osk.mouse_trigger(OskMouseButton::Middle).is_some());
        assert!(osk.is_visible());
        assert!(osk.mouse_trigger(OskMouseButton::Middle).is_some());
        assert!(!osk.is_visible());

        // Tablet: default first barrel button.
        let quick = QuickState::new();
        quick.set_osk_tablet(true);
        let mut osk = Osk::new(quick);
        assert!(osk.tablet_trigger(OskTabletButton::Barrel1, true).is_some());
        assert!(osk.is_visible());
        assert!(
            osk.tablet_trigger(OskTabletButton::Barrel1, false)
                .is_none()
        );
        assert!(osk.is_visible(), "release does not toggle");
        assert!(osk.tablet_trigger(OskTabletButton::Barrel1, true).is_some());
        assert!(!osk.is_visible());
    }

    #[test]
    fn panelled_fallback_toggles_with_all_triggers_disabled() {
        let quick = QuickState::new();
        assert!(!quick.osk_controller());
        assert!(!quick.osk_mouse());
        assert!(!quick.osk_tablet());
        let mut osk = Osk::new(quick);
        assert!(osk.panel_toggle().is_empty());
        assert!(osk.is_visible());
        assert!(osk.panel_toggle().is_empty());
        assert!(!osk.is_visible());
    }

    #[test]
    fn disabled_or_mismatched_triggers_do_not_fire() {
        let quick = QuickState::new();
        let mut osk = Osk::new(quick.clone());
        assert!(
            osk.controller_button(OskGamepadButton::Select, true, Duration::ZERO)
                .is_empty()
        );
        assert!(osk.controller_tick(GAMEPAD_HOLD).is_none());
        assert!(osk.mouse_trigger(OskMouseButton::Middle).is_none());
        assert!(osk.tablet_trigger(OskTabletButton::Barrel1, true).is_none());
        assert!(!osk.is_visible());

        // Enabled, but bound to a different button: neither fires.
        quick.set_osk_controller(true);
        quick.set_osk_controller_button(OskGamepadButton::Start);
        quick.set_osk_mouse(true);
        quick.set_osk_mouse_button(OskMouseButton::Right);
        quick.set_osk_tablet(true);
        quick.set_osk_tablet_button(OskTabletButton::Barrel2);
        let mut osk = Osk::new(quick);
        assert!(
            osk.controller_button(OskGamepadButton::Select, true, Duration::ZERO)
                .is_empty()
        );
        assert!(osk.controller_tick(GAMEPAD_HOLD).is_none());
        assert!(osk.mouse_trigger(OskMouseButton::Middle).is_none());
        assert!(osk.tablet_trigger(OskTabletButton::Barrel1, true).is_none());
        assert!(!osk.is_visible());

        // The configured bindings do fire.
        assert!(
            osk.controller_button(OskGamepadButton::Start, true, Duration::ZERO)
                .is_empty()
        );
        assert!(osk.controller_tick(GAMEPAD_HOLD).is_some());
        assert!(osk.is_visible());
        assert!(osk.mouse_trigger(OskMouseButton::Right).is_some());
        assert!(!osk.is_visible());
        assert!(osk.tablet_trigger(OskTabletButton::Barrel2, true).is_some());
        assert!(osk.is_visible());
    }

    #[test]
    fn input_event_decoder_reads_ev_key_press() {
        let timeval = std::mem::size_of::<isize>() * 2;
        let mut bytes = vec![0_u8; timeval + 8];
        bytes[timeval..timeval + 2].copy_from_slice(&1_u16.to_ne_bytes());
        bytes[timeval + 2..timeval + 4].copy_from_slice(&0x13a_u16.to_ne_bytes());
        bytes[timeval + 4..timeval + 8].copy_from_slice(&1_i32.to_ne_bytes());
        assert_eq!(decode_input_event(&bytes), Some((1, 0x13a, 1)));
        assert_eq!(
            OskGamepadButton::from_evdev_code(0x13a),
            Some(OskGamepadButton::Select)
        );
    }

    #[test]
    fn active_evdev_guard_releases_path_for_reopen_after_unplug() {
        let active = Arc::new(Mutex::new(HashSet::new()));
        let path = PathBuf::from("/dev/input/event10");
        assert!(active.lock().unwrap().insert(path.clone()));
        assert!(!active.lock().unwrap().insert(path.clone()));
        {
            let _guard = ActiveEvdevGuard {
                active: Arc::clone(&active),
                path: path.clone(),
            };
        }
        assert!(
            active.lock().unwrap().insert(path),
            "exited reader must release its node so a replugged pad reusing event10 is watched"
        );
    }

    #[test]
    fn every_new_i18n_key_exists_in_all_three_catalogs() {
        let catalogs = [
            ("en", include_str!("../../../assets/locale/en.cat")),
            ("id", include_str!("../../../assets/locale/id.cat")),
            ("es", include_str!("../../../assets/locale/es.cat")),
        ];
        for key in NEW_I18N_KEYS {
            assert!(
                tupai::i18n::english(key).is_some(),
                "{key} missing from built-in English catalog"
            );
            for (language, text) in catalogs {
                assert!(
                    text.lines()
                        .any(|line| line.trim_start().starts_with(&format!("{key} ="))),
                    "{key} missing from {language}.cat"
                );
            }
        }
    }
}
