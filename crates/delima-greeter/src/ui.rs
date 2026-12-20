//! Tupai GTK4 login screen UI for `delima-greeter`.
//!
//! Two-stage login flow:
//! 1. Idle: wallpaper, wordmark and a large readable clock. Any non-modifier
//!    key or a click moves to the sign-in stage.
//! 2. Sign-in: account list with avatar/initials, manual "Other user" entry,
//!    the active PAM prompt, session selection and power controls.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use gtk::gdk;
use gtk::gdk::prelude::GdkCairoContextExt;
use gtk::gdk::prelude::*;
use gtk::gdk_pixbuf::{InterpType, Pixbuf};
use gtk::prelude::*;
use gtk::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CenterBox, CssProvider,
    DrawingArea, DropDown, Entry, GestureClick, Image, Label, ListBox, ListBoxRow, MenuButton,
    Orientation, Overlay, PasswordEntry, Picture, PolicyType, Popover, ScrolledWindow,
    SelectionMode, Spinner, Stack, StackTransitionType, StringList, gio, glib,
};
use tupai::{ThemeManager, style};

use crate::config::GreeterConfig;
use crate::greetd::{AuthMessageType, GreetdBackend, GreetdError, Request, Response};
use crate::sessions::{SessionEntry, SessionKind, pick_default_session};
use crate::users::{UserEntry, initials_for};
use crate::wallpaper::{self, RgbaImage};

/// Runtime options passed to [`build`].
#[derive(Clone, Debug)]
pub struct UiOptions {
    pub preview: bool,
    pub layer_shell: bool,
}

/// Built greeter window plus handles inspected by smoke tests.
pub struct GreeterUi {
    pub window: ApplicationWindow,
    pub session_dropdown: DropDown,
    pub clock_label: Label,
    pub date_label: Label,
    pub sign_in_button: Button,
    pub power_button: MenuButton,
    pub status_label: Label,
    pub stage_stack: Stack,
    pub wallpaper_stack: Stack,
    pub idle_clock_label: Label,
    pub idle_date_label: Label,
    pub account_list: ListBox,
    pub account_scroller: ScrolledWindow,
    pub manual_user_entry: Entry,
    pub password_entry: PasswordEntry,
    pub visible_entry: Entry,
    pub prompt_label: Label,
    pub cancel_button: Button,
    pub capslock_label: Label,
    pub card: GtkBox,
    pub root: GtkBox,
    pub avatar_slot: GtkBox,
    enter_sign_in: Rc<dyn Fn()>,
    back_to_idle: Rc<dyn Fn()>,
}

impl GreeterUi {
    /// Moves from the idle clock to the focused sign-in stage.
    pub fn enter_sign_in(&self) {
        (self.enter_sign_in)();
    }

    /// Cancels any active prompt and returns to the idle clock.
    pub fn back_to_idle(&self) {
        (self.back_to_idle)();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    Idle,
    SignIn,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PromptKind {
    Secret,
    Visible,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BannerKind {
    Info,
    Error,
}

enum AuthOutcome {
    Prompt {
        kind: PromptKind,
        message: String,
        notices: Vec<(BannerKind, String)>,
    },
    SessionStarted {
        username: String,
        session_name: String,
    },
    Failed {
        message: String,
        notices: Vec<(BannerKind, String)>,
    },
}

enum WorkerCommand {
    Submit {
        username: String,
        response: String,
        session_name: String,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
        in_active_session: bool,
        reply: mpsc::Sender<AuthOutcome>,
    },
    Cancel {
        reply: mpsc::Sender<Result<(), String>>,
    },
}

#[derive(Clone)]
struct GreetdWorker {
    tx: mpsc::Sender<WorkerCommand>,
}

impl GreetdWorker {
    fn spawn(mut backend: Box<dyn GreetdBackend>) -> Self {
        let (tx, rx) = mpsc::channel::<WorkerCommand>();
        std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    WorkerCommand::Submit {
                        username,
                        response,
                        session_name,
                        session_cmd,
                        session_env,
                        in_active_session,
                        reply,
                    } => {
                        let outcome = run_auth_turn(
                            backend.as_mut(),
                            &username,
                            &response,
                            &session_name,
                            &session_cmd,
                            &session_env,
                            in_active_session,
                        );
                        let _ = reply.send(outcome);
                    }
                    WorkerCommand::Cancel { reply } => {
                        let res = backend
                            .send(&Request::CancelSession)
                            .map(|_| ())
                            .map_err(|err| err.to_string());
                        let _ = reply.send(res);
                    }
                }
            }
        });
        Self { tx }
    }

    fn submit(
        &self,
        username: String,
        response: String,
        session_name: String,
        session_cmd: Vec<String>,
        session_env: Vec<String>,
        in_active_session: bool,
        on_done: impl FnOnce(AuthOutcome) + 'static,
    ) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .tx
            .send(WorkerCommand::Submit {
                username,
                response,
                session_name,
                session_cmd,
                session_env,
                in_active_session,
                reply: reply_tx,
            })
            .is_err()
        {
            on_done(AuthOutcome::Failed {
                message: "Authentication worker is unavailable".to_string(),
                notices: Vec::new(),
            });
            return;
        }
        poll_once(reply_rx, on_done);
    }

    fn cancel(&self, on_done: impl FnOnce(Result<(), String>) + 'static) {
        let (reply_tx, reply_rx) = mpsc::channel();
        if self
            .tx
            .send(WorkerCommand::Cancel { reply: reply_tx })
            .is_err()
        {
            on_done(Ok(()));
            return;
        }
        poll_once(reply_rx, on_done);
    }
}

fn poll_once<T: 'static>(rx: mpsc::Receiver<T>, on_done: impl FnOnce(T) + 'static) {
    let mut cb = Some(on_done);
    glib::timeout_add_local(Duration::from_millis(12), move || match rx.try_recv() {
        Ok(value) => {
            if let Some(callback) = cb.take() {
                callback(value);
            }
            glib::ControlFlow::Break
        }
        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
    });
}

fn run_auth_turn(
    backend: &mut dyn GreetdBackend,
    username: &str,
    response: &str,
    session_name: &str,
    session_cmd: &[String],
    session_env: &[String],
    in_active_session: bool,
) -> AuthOutcome {
    let mut notices = Vec::new();
    let mut pending_initial = if in_active_session {
        None
    } else {
        Some(response.to_string())
    };

    let first = if in_active_session {
        backend.send(&Request::PostAuthMessageResponse {
            response: Some(response.to_string()),
        })
    } else {
        backend.send(&Request::CreateSession {
            username: username.to_string(),
        })
    };

    let mut current = match first {
        Ok(resp) => resp,
        Err(err) => {
            return AuthOutcome::Failed {
                message: format_greetd_error(&err),
                notices,
            };
        }
    };

    for _ in 0..16 {
        match current {
            Response::Success => {
                match backend.send(&Request::StartSession {
                    cmd: session_cmd.to_vec(),
                    env: session_env.to_vec(),
                }) {
                    Ok(Response::Success) => {
                        return AuthOutcome::SessionStarted {
                            username: username.to_string(),
                            session_name: session_name.to_string(),
                        };
                    }
                    Ok(Response::Error { description, .. }) => {
                        let _ = backend.send(&Request::CancelSession);
                        return AuthOutcome::Failed {
                            message: if description.is_empty() {
                                "Failed to start session".to_string()
                            } else {
                                description
                            },
                            notices,
                        };
                    }
                    Ok(_) => {
                        let _ = backend.send(&Request::CancelSession);
                        return AuthOutcome::Failed {
                            message: "Unexpected response starting session".to_string(),
                            notices,
                        };
                    }
                    Err(err) => {
                        return AuthOutcome::Failed {
                            message: format_greetd_error(&err),
                            notices,
                        };
                    }
                }
            }
            Response::Error { description, .. } => {
                let _ = backend.send(&Request::CancelSession);
                return AuthOutcome::Failed {
                    message: if description.is_empty() {
                        "Authentication failed".to_string()
                    } else {
                        description
                    },
                    notices,
                };
            }
            Response::AuthMessage {
                auth_message_type,
                auth_message,
            } => match auth_message_type {
                AuthMessageType::Info | AuthMessageType::Error => {
                    let kind = if auth_message_type == AuthMessageType::Error {
                        BannerKind::Error
                    } else {
                        BannerKind::Info
                    };
                    if !auth_message.trim().is_empty() {
                        notices.push((kind, auth_message));
                    }
                    current =
                        match backend.send(&Request::PostAuthMessageResponse { response: None }) {
                            Ok(next) => next,
                            Err(err) => {
                                return AuthOutcome::Failed {
                                    message: format_greetd_error(&err),
                                    notices,
                                };
                            }
                        };
                }
                AuthMessageType::Secret => {
                    if let Some(initial) = pending_initial.take() {
                        current = match backend.send(&Request::PostAuthMessageResponse {
                            response: Some(initial),
                        }) {
                            Ok(next) => next,
                            Err(err) => {
                                return AuthOutcome::Failed {
                                    message: format_greetd_error(&err),
                                    notices,
                                };
                            }
                        };
                    } else {
                        return AuthOutcome::Prompt {
                            kind: PromptKind::Secret,
                            message: if auth_message.trim().is_empty() {
                                "Password:".to_string()
                            } else {
                                auth_message
                            },
                            notices,
                        };
                    }
                }
                AuthMessageType::Visible => {
                    return AuthOutcome::Prompt {
                        kind: PromptKind::Visible,
                        message: if auth_message.trim().is_empty() {
                            "Response:".to_string()
                        } else {
                            auth_message
                        },
                        notices,
                    };
                }
            },
        }
    }

    let _ = backend.send(&Request::CancelSession);
    AuthOutcome::Failed {
        message: "Authentication exceeded maximum PAM steps".to_string(),
        notices,
    }
}

fn format_greetd_error(err: &GreetdError) -> String {
    err.to_string()
}

/// Installs `delima-greeter`'s stylesheet on the active GDK display.
pub fn install_greeter_css() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = CssProvider::new();
    provider.load_from_string(include_str!("greeter.css"));
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER + 11,
    );
}

/// Rounded-square corner radius matching the Accounts page squircle avatars.
#[must_use]
pub fn avatar_radius_for_size(size: i32) -> f64 {
    match size {
        0..=28 => 7.0,
        29..=48 => 10.0,
        64 => 14.0,
        other => (f64::from(other) * 14.0 / 64.0).clamp(6.0, 14.0),
    }
}

/// Decodes and center-crops `path` into a square pixbuf scaled to 2x `size`.
#[must_use]
pub fn load_square_avatar_pixbuf(path: &Path, size: i32) -> Option<Pixbuf> {
    if !crate::users::is_readable_file(path) {
        return None;
    }
    let pixbuf = Pixbuf::from_file(path).ok()?;
    let width = pixbuf.width();
    let height = pixbuf.height();
    if width <= 0 || height <= 0 {
        return None;
    }
    let side = width.min(height);
    let square = pixbuf.new_subpixbuf((width - side) / 2, (height - side) / 2, side, side);
    let target = size.max(1) * 2;
    Some(
        square
            .scale_simple(target, target, InterpType::Bilinear)
            .unwrap_or(square),
    )
}

fn rounded_avatar_path(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    cr.arc(
        x + r,
        y + h - r,
        r,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cr.arc(
        x + r,
        y + r,
        r,
        std::f64::consts::PI,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cr.close_path();
}

/// Builds a clipped rounded-square avatar image when `path` decodes, else a
/// crisp squircle initials badge. Shared by the greeter card, account rows and
/// the lock preview.
#[must_use]
pub fn build_avatar_widget(
    path: Option<&Path>,
    initials: &str,
    size: i32,
    base_class: &str,
    frame_class: &str,
) -> gtk::Widget {
    if let Some(scaled) = path.and_then(|path| load_square_avatar_pixbuf(path, size)) {
        let frame = GtkBox::new(Orientation::Vertical, 0);
        frame.add_css_class(base_class);
        frame.add_css_class(frame_class);
        frame.set_size_request(size, size);
        frame.set_halign(Align::Center);
        frame.set_valign(Align::Center);
        frame.set_overflow(gtk::Overflow::Hidden);

        let area = DrawingArea::new();
        area.set_content_width((size - 2).max(1));
        area.set_content_height((size - 2).max(1));
        area.set_hexpand(true);
        area.set_vexpand(true);
        let radius = avatar_radius_for_size(size);
        area.set_draw_func(move |_, cr, width, height| {
            let w = f64::from(width);
            let h = f64::from(height);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            rounded_avatar_path(cr, 0.0, 0.0, w, h, radius);
            let _ = cr.clip();
            let pw = f64::from(scaled.width());
            let ph = f64::from(scaled.height());
            if pw > 0.0 && ph > 0.0 {
                let _ = cr.save();
                cr.scale(w / pw, h / ph);
                cr.set_source_pixbuf(&scaled, 0.0, 0.0);
                let _ = cr.paint();
                let _ = cr.restore();
            }
        });
        frame.append(&area);
        return frame.upcast();
    }

    let badge = Label::new(Some(initials));
    badge.add_css_class(base_class);
    badge.set_size_request(size, size);
    badge.set_halign(Align::Center);
    badge.set_valign(Align::Center);
    badge.set_xalign(0.5);
    badge.set_yalign(0.5);
    badge.upcast()
}

fn replace_avatar_slot(slot: &GtkBox, path: Option<&Path>, initials: &str, size: i32) {
    if let Some(existing) = slot.first_child() {
        slot.remove(&existing);
    }
    slot.append(&build_avatar_widget(
        path,
        initials,
        size,
        "delima-greeter-avatar",
        "delima-greeter-avatar-frame",
    ));
}

/// Formats clock time and date strings for the idle and sign-in stages.
#[must_use]
pub fn format_clock_and_date(dt: &glib::DateTime, clock_24h: bool) -> (String, String) {
    let time_fmt = if clock_24h { "%H:%M" } else { "%l:%M %p" };
    let time = dt
        .format(time_fmt)
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "--:--".to_string());
    let date = dt
        .format("%a, %b %-d")
        .map(|s| s.to_string())
        .unwrap_or_default();
    (time, date)
}

fn selected_account_index(list: &ListBox, users_len: usize) -> usize {
    if users_len == 0 {
        return 0;
    }
    list.selected_row().map_or(0, |row| {
        let index = row.index();
        if index < 0 {
            0
        } else {
            usize::try_from(index).unwrap_or(0).min(users_len)
        }
    })
}

pub fn is_modifier_key(key: gdk::Key) -> bool {
    matches!(
        key,
        gdk::Key::Shift_L
            | gdk::Key::Shift_R
            | gdk::Key::Control_L
            | gdk::Key::Control_R
            | gdk::Key::Alt_L
            | gdk::Key::Alt_R
            | gdk::Key::Meta_L
            | gdk::Key::Meta_R
            | gdk::Key::Super_L
            | gdk::Key::Super_R
            | gdk::Key::Hyper_L
            | gdk::Key::Hyper_R
            | gdk::Key::ISO_Level3_Shift
            | gdk::Key::ISO_Level5_Shift
            | gdk::Key::Shift_Lock
    )
}

fn set_caps_lock_visible(label: &Label, locked: bool) {
    label.set_visible(locked);
}

fn sync_caps_lock_from_seat(label: &Label) {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let Some(seat) = display.default_seat() else {
        return;
    };
    let locked = seat
        .keyboard()
        .is_some_and(|keyboard| keyboard.is_caps_locked())
        || seat
            .devices(gdk::SeatCapabilities::KEYBOARD)
            .iter()
            .any(|device| device.is_caps_locked());
    set_caps_lock_visible(label, locked);
}

fn motion_allowed(theme_animates: bool) -> bool {
    theme_animates && gtk::Settings::default().is_none_or(|s| s.is_gtk_enable_animations())
}

fn apply_stage_transition(stack: &Stack, enabled: bool) {
    stack.set_transition_type(if enabled {
        StackTransitionType::Crossfade
    } else {
        StackTransitionType::None
    });
    stack.set_transition_duration(if enabled { 140 } else { 0 });
}

/// Builds the complete `delima-greeter` UI without presenting it yet (caller
/// calls `window.present()` when launching interactively).
pub fn build(
    application: &Application,
    theme: &ThemeManager,
    config: &GreeterConfig,
    sessions: Vec<SessionEntry>,
    users: Vec<UserEntry>,
    backend: Box<dyn GreetdBackend>,
    options: UiOptions,
) -> GreeterUi {
    install_greeter_css();

    let sessions = if sessions.is_empty() {
        vec![SessionEntry {
            id: "delima.desktop".to_string(),
            name: "DELIMA".to_string(),
            display_name: "DELIMA".to_string(),
            comment: Some("DELIMA Desktop Environment".to_string()),
            exec: vec!["delima-session".to_string()],
            kind: SessionKind::Wayland,
            desktop_names: Some("delima".to_string()),
        }]
    } else {
        sessions
    };
    let sessions = Rc::new(sessions);
    let users = Rc::new(users);
    let worker = GreetdWorker::spawn(backend);

    let window = ApplicationWindow::builder()
        .application(application)
        .title("DELIMA Login")
        .decorated(false)
        .build();
    window.add_css_class("delima-native");
    window.add_css_class("delima-greeter-window");

    configure_window_surface(&window, &options);

    let overlay = Overlay::new();
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);

    let dark_mode = theme.is_dark();
    let palette_class = if dark_mode { "dark" } else { "light" };
    let theme_animates = theme.window_animation().animates();
    let motion = Rc::new(Cell::new(motion_allowed(theme_animates)));

    // Backdrop layer: gradient fallback + optional wallpaper picture + scrim.
    let backdrop = GtkBox::new(Orientation::Vertical, 0);
    backdrop.add_css_class("delima-greeter-backdrop");
    backdrop.add_css_class(palette_class);
    backdrop.set_hexpand(true);
    backdrop.set_vexpand(true);
    overlay.set_child(Some(&backdrop));

    let wallpaper_source: Rc<Option<RgbaImage>> = Rc::new(
        config
            .effective_wallpaper()
            .as_deref()
            .and_then(RgbaImage::from_path)
            .or_else(|| {
                Some(wallpaper::gradient_image(
                    640,
                    400,
                    dark_mode,
                    (config.accent.r, config.accent.g, config.accent.b),
                ))
            }),
    );
    let (wallpaper_stack, blurred_wallpaper_picture, _) =
        wallpaper::build_stacked_pictures(wallpaper_source.as_ref().as_ref(), motion.get());
    overlay.add_overlay(&wallpaper_stack);

    let scrim = GtkBox::new(Orientation::Vertical, 0);
    scrim.add_css_class("delima-greeter-scrim");
    scrim.add_css_class(palette_class);
    scrim.add_css_class("delima-greeter-scrim-idle");
    scrim.set_hexpand(true);
    scrim.set_vexpand(true);
    scrim.set_can_target(false);
    overlay.add_overlay(&scrim);

    // Foreground root: persistent top controls + two-stage stack.
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.set_hexpand(true);
    root.set_vexpand(true);
    root.set_margin_top(18);
    root.set_margin_bottom(18);
    root.set_margin_start(20);
    root.set_margin_end(20);

    // ---- Persistent top controls ------------------------------------------
    let top_controls = CenterBox::new();
    top_controls.set_hexpand(true);
    top_controls.set_valign(Align::Start);

    let wordmark_label = Label::new(Some("DELIMA"));
    wordmark_label.add_css_class("delima-greeter-wordmark");
    wordmark_label.set_valign(Align::Center);
    top_controls.set_start_widget(Some(&wordmark_label));

    let right_box = GtkBox::new(Orientation::Horizontal, 6);
    right_box.add_css_class("delima-greeter-topbar");
    right_box.add_css_class("delima-greeter-controls");
    right_box.set_valign(Align::Center);

    // Compact clock, visible only on the sign-in stage.
    let compact_clock_box = GtkBox::new(Orientation::Horizontal, 4);
    compact_clock_box.set_valign(Align::Center);
    compact_clock_box.set_visible(false);
    let clock_label = Label::new(None);
    clock_label.add_css_class("delima-greeter-compact-clock-time");
    let clock_sep = Label::new(Some("·"));
    clock_sep.add_css_class("tupai-dim");
    let date_label = Label::new(None);
    date_label.add_css_class("delima-greeter-compact-clock-date");
    date_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    date_label.set_max_width_chars(12);
    compact_clock_box.append(&clock_label);
    compact_clock_box.append(&clock_sep);
    compact_clock_box.append(&date_label);
    right_box.append(&compact_clock_box);

    let mut preview_pill: Option<Label> = None;
    if options.preview {
        let pill = Label::new(Some("Preview Mode"));
        pill.add_css_class("delima-greeter-preview-pill");
        preview_pill = Some(pill.clone());
        right_box.append(&pill);

        let close_btn = Button::with_label("Exit Preview");
        close_btn.add_css_class(style::FLAT);
        let app_for_close = application.clone();
        close_btn.connect_clicked(move |_| app_for_close.quit());
        right_box.append(&close_btn);
    }

    let power_button = MenuButton::new();
    power_button.add_css_class(style::FLAT);
    power_button.set_tooltip_text(Some("Power options"));
    let power_btn_content = GtkBox::new(Orientation::Horizontal, 6);
    power_btn_content.append(&Image::from_icon_name("system-shutdown-symbolic"));
    power_btn_content.append(&Label::new(Some("Power")));
    power_button.set_child(Some(&power_btn_content));
    right_box.append(&power_button);
    top_controls.set_end_widget(Some(&right_box));
    root.append(&top_controls);

    // ---- Stage 1: idle wallpaper + readable clock -------------------------
    let idle_page = GtkBox::new(Orientation::Vertical, 0);
    idle_page.set_hexpand(true);
    idle_page.set_vexpand(true);
    idle_page.add_css_class("delima-greeter-idle");
    idle_page.add_css_class(palette_class);

    let idle_center = GtkBox::new(Orientation::Vertical, 6);
    idle_center.set_hexpand(true);
    idle_center.set_vexpand(true);
    idle_center.set_halign(Align::Fill);
    idle_center.set_valign(Align::Center);

    let idle_clock_label = Label::new(None);
    idle_clock_label.add_css_class("delima-greeter-idle-clock");
    idle_clock_label.set_halign(Align::Center);
    let idle_date_label = Label::new(None);
    idle_date_label.add_css_class("delima-greeter-idle-date");
    idle_date_label.set_halign(Align::Center);
    let idle_rule = GtkBox::new(Orientation::Horizontal, 0);
    idle_rule.add_css_class("delima-greeter-idle-rule");
    idle_rule.set_halign(Align::Center);
    let idle_hint_text = if options.preview {
        "Press any key or click to sign in · Preview mode"
    } else {
        "Press any key or click to sign in"
    };
    let idle_hint_label = Label::new(Some(idle_hint_text));
    idle_hint_label.add_css_class("delima-greeter-idle-hint");
    idle_hint_label.set_halign(Align::Center);
    idle_hint_label.set_wrap(true);
    idle_hint_label.set_justify(gtk::Justification::Center);
    idle_hint_label.set_max_width_chars(48);

    idle_center.append(&idle_clock_label);
    idle_center.append(&idle_date_label);
    idle_center.append(&idle_rule);
    idle_center.append(&idle_hint_label);
    idle_page.append(&idle_center);

    // ---- Stage 2: focused sign-in view ------------------------------------
    let signin_page = GtkBox::new(Orientation::Vertical, 0);
    signin_page.set_hexpand(true);
    signin_page.set_vexpand(true);
    signin_page.add_css_class("delima-greeter-signin");
    signin_page.add_css_class(palette_class);

    let card_scroller = ScrolledWindow::new();
    card_scroller.add_css_class("delima-greeter-card-scroller");
    card_scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    card_scroller.set_propagate_natural_height(false);
    card_scroller.set_max_content_width(420);
    card_scroller.set_hexpand(true);
    card_scroller.set_vexpand(true);
    card_scroller.set_halign(Align::Fill);
    card_scroller.set_valign(Align::Fill);

    let card = GtkBox::new(Orientation::Vertical, 12);
    card.add_css_class("delima-greeter-card");
    card.add_css_class(style::GLASS);
    card.set_width_request(380);
    card.set_hexpand(true);
    card.set_halign(Align::Fill);
    card.set_valign(Align::Center);

    // Card header: Back + session selector.
    let card_header = CenterBox::new();
    card_header.set_hexpand(true);

    let back_button = Button::new();
    back_button.add_css_class(style::FLAT);
    back_button.set_tooltip_text(Some("Back to clock"));
    let back_content = GtkBox::new(Orientation::Horizontal, 4);
    back_content.append(&Image::from_icon_name("go-previous-symbolic"));
    back_content.append(&Label::new(Some("Back")));
    back_button.set_child(Some(&back_content));
    card_header.set_start_widget(Some(&back_button));

    let session_box = GtkBox::new(Orientation::Horizontal, 6);
    session_box.set_valign(Align::Center);
    let session_icon = Image::from_icon_name("desktop-symbolic");
    session_icon.add_css_class("tupai-dim");
    let session_names: Vec<&str> = sessions.iter().map(|s| s.display_name.as_str()).collect();
    let session_model = StringList::new(&session_names);
    let session_dropdown = DropDown::new(Some(session_model), gtk::Expression::NONE);
    let default_idx = pick_default_session(&sessions, config.default_session.as_deref());
    session_dropdown.set_selected(u32::try_from(default_idx).unwrap_or(0));
    session_dropdown.set_tooltip_text(Some("Select desktop session"));
    session_dropdown.add_css_class("delima-greeter-session-dropdown");
    session_box.append(&session_icon);
    session_box.append(&session_dropdown);
    card_header.set_end_widget(Some(&session_box));
    card.append(&card_header);

    // Avatar + identity heading.
    let identity_box = GtkBox::new(Orientation::Vertical, 6);
    identity_box.set_halign(Align::Center);

    let avatar_slot = GtkBox::new(Orientation::Vertical, 0);
    avatar_slot.set_size_request(64, 64);
    avatar_slot.set_halign(Align::Center);
    avatar_slot.set_valign(Align::Center);
    replace_avatar_slot(&avatar_slot, None, "?", 64);

    let display_title = Label::new(Some("Sign In"));
    display_title.add_css_class("delima-greeter-username-title");
    display_title.set_halign(Align::Center);
    display_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    display_title.set_max_width_chars(24);

    let username_subtitle = Label::new(None);
    username_subtitle.add_css_class("tupai-caption");
    username_subtitle.set_halign(Align::Center);
    username_subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
    username_subtitle.set_max_width_chars(24);

    identity_box.append(&avatar_slot);
    identity_box.append(&display_title);
    identity_box.append(&username_subtitle);
    card.append(&identity_box);

    // Account list: scrollable for long user lists, plus manual "Other user".
    let has_listed_users = !users.is_empty();
    let account_scroller = ScrolledWindow::new();
    account_scroller.add_css_class("delima-greeter-account-scroller");
    account_scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    account_scroller.set_propagate_natural_height(true);
    account_scroller.set_min_content_height(120);
    account_scroller.set_max_content_height(148);
    account_scroller.set_overlay_scrolling(true);
    account_scroller.set_hexpand(true);

    let account_list = ListBox::new();
    account_list.add_css_class("delima-greeter-account-list");
    account_list.set_selection_mode(SelectionMode::Single);
    account_list.set_activate_on_single_click(true);
    account_list.set_show_separators(false);
    account_list.set_hexpand(true);

    let make_account_row = |avatar_path: Option<&Path>,
                            badge_text: &str,
                            title: &str,
                            subtitle: Option<&str>|
     -> ListBoxRow {
        let row = ListBoxRow::new();
        row.add_css_class("delima-greeter-account-row");
        row.set_activatable(true);
        row.set_selectable(true);
        row.set_focusable(true);
        row.set_can_focus(true);

        let content = GtkBox::new(Orientation::Horizontal, 10);
        let badge = build_avatar_widget(
            avatar_path,
            badge_text,
            28,
            "delima-greeter-account-badge",
            "delima-greeter-account-badge-frame",
        );
        content.append(&badge);

        let name_box = GtkBox::new(Orientation::Vertical, 0);
        name_box.set_hexpand(true);
        name_box.set_valign(Align::Center);
        let name_label = Label::new(Some(title));
        name_label.add_css_class("delima-greeter-account-name");
        name_label.set_halign(Align::Start);
        name_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name_label.set_max_width_chars(28);
        name_box.append(&name_label);
        if let Some(subtitle) = subtitle {
            let sub_label = Label::new(Some(subtitle));
            sub_label.add_css_class("tupai-caption");
            sub_label.set_halign(Align::Start);
            sub_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            sub_label.set_max_width_chars(28);
            name_box.append(&sub_label);
        }
        content.append(&name_box);
        row.set_child(Some(&content));
        row
    };

    let manual_user_entry = Entry::builder()
        .placeholder_text("Username")
        .hexpand(true)
        .build();

    let last_user = config
        .last_user
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let mut initial_idx = 0usize;
    let mut initial_manual: Option<String> = None;
    let mut initial_row: Option<ListBoxRow> = None;

    if has_listed_users {
        if let Some(last) = last_user {
            if let Some(index) = users.iter().position(|user| user.username == last) {
                initial_idx = index;
            } else {
                initial_idx = users.len();
                initial_manual = Some(last.to_string());
            }
        }
        for (index, user) in users.iter().enumerate() {
            let subtitle =
                (user.display_name != user.username).then(|| format!("@{}", user.username));
            let avatar_path = user.avatar_path();
            let row = make_account_row(
                avatar_path.as_deref(),
                &user.initials(),
                &user.display_name,
                subtitle.as_deref(),
            );
            if index == initial_idx {
                initial_row = Some(row.clone());
            }
            account_list.append(&row);
        }
        let other_row = make_account_row(None, "?", "Other user…", Some("Type a username"));
        if initial_idx == users.len() {
            initial_row = Some(other_row.clone());
        }
        account_list.append(&other_row);
        account_scroller.set_child(Some(&account_list));
        if let Some(row) = initial_row.as_ref() {
            account_list.select_row(Some(row));
        }
        if let Some(name) = initial_manual.as_deref() {
            manual_user_entry.set_text(name);
        }
        manual_user_entry.set_visible(initial_idx >= users.len());
    } else {
        account_scroller.set_visible(false);
        if let Some(last) = last_user {
            manual_user_entry.set_text(last);
        }
        manual_user_entry.set_visible(true);
    }

    card.append(&account_scroller);
    card.append(&manual_user_entry);

    // Dynamic PAM prompt & secret/visible entry stack.
    let prompt_label = Label::new(Some("Password"));
    prompt_label.add_css_class("tupai-caption");
    prompt_label.set_halign(Align::Start);
    prompt_label.set_wrap(true);
    prompt_label.set_max_width_chars(38);
    prompt_label.set_xalign(0.0);
    card.append(&prompt_label);

    let entry_stack = Stack::new();
    entry_stack.set_hhomogeneous(true);
    entry_stack.set_vhomogeneous(true);
    let password_entry = PasswordEntry::builder()
        .placeholder_text("Enter password")
        .show_peek_icon(true)
        .hexpand(true)
        .build();
    let visible_entry = Entry::builder()
        .placeholder_text("Enter response")
        .hexpand(true)
        .build();
    entry_stack.add_named(&password_entry, Some("secret"));
    entry_stack.add_named(&visible_entry, Some("visible"));
    entry_stack.set_visible_child_name("secret");
    card.append(&entry_stack);

    // Caps Lock indicator.
    let capslock_label = Label::new(Some("Caps Lock is on"));
    capslock_label.add_css_class("delima-greeter-capslock");
    capslock_label.set_halign(Align::Start);
    capslock_label.set_visible(false);
    card.append(&capslock_label);
    wire_capslock_indicator(&capslock_label);

    // Inline error / info banner.
    let status_label = Label::new(None);
    status_label.add_css_class("delima-greeter-banner");
    status_label.set_wrap(true);
    status_label.set_max_width_chars(38);
    status_label.set_xalign(0.0);
    status_label.set_visible(false);
    card.append(&status_label);

    // Action row: Sign In + Spinner + Cancel side by side so Cancel stays visible.
    let action_box = GtkBox::new(Orientation::Horizontal, 8);
    let sign_in_button = Button::new();
    sign_in_button.add_css_class(style::PRIMARY);
    sign_in_button.set_hexpand(true);

    let sign_in_content = GtkBox::new(Orientation::Horizontal, 8);
    sign_in_content.set_halign(Align::Center);
    let spinner = Spinner::new();
    spinner.set_visible(false);
    let sign_in_text = Label::new(Some("Sign In"));
    sign_in_content.append(&spinner);
    sign_in_content.append(&sign_in_text);
    sign_in_button.set_child(Some(&sign_in_content));

    let cancel_button = Button::with_label("Cancel");
    cancel_button.add_css_class(style::FLAT);
    cancel_button.set_visible(false);
    action_box.append(&sign_in_button);
    action_box.append(&cancel_button);
    card.append(&action_box);

    let hint_text = if options.preview {
        "Enter to sign in · 'wrong' fails · 'mfa' tests 2FA"
    } else {
        "Enter to sign in"
    };
    let hint_label = Label::new(Some(hint_text));
    hint_label.add_css_class("tupai-caption");
    hint_label.add_css_class("delima-greeter-hint");
    hint_label.set_wrap(true);
    hint_label.set_max_width_chars(40);
    hint_label.set_justify(gtk::Justification::Center);
    hint_label.set_halign(Align::Center);
    card.append(&hint_label);

    let card_host = GtkBox::new(Orientation::Vertical, 0);
    card_host.set_hexpand(true);
    card_host.set_vexpand(true);
    card_host.set_halign(Align::Center);
    card_host.set_valign(Align::Center);
    card_host.append(&card);
    card_scroller.set_child(Some(&card_host));
    signin_page.append(&card_scroller);

    // ---- Two-stage stack ---------------------------------------------------
    let stage_stack = Stack::new();
    stage_stack.set_hexpand(true);
    stage_stack.set_vexpand(true);
    stage_stack.set_hhomogeneous(true);
    stage_stack.set_vhomogeneous(true);
    apply_stage_transition(&stage_stack, motion.get());
    stage_stack.add_named(&idle_page, Some("idle"));
    stage_stack.add_named(&signin_page, Some("signin"));
    stage_stack.set_visible_child_name("idle");

    {
        let stack_weak = stage_stack.downgrade();
        let wallpaper_weak = wallpaper_stack.downgrade();
        let motion = motion.clone();
        if let Some(settings) = gtk::Settings::default() {
            settings.connect_gtk_enable_animations_notify(move |settings| {
                let enabled = theme_animates && settings.is_gtk_enable_animations();
                motion.set(enabled);
                if let Some(stack) = stack_weak.upgrade() {
                    apply_stage_transition(&stack, enabled);
                }
                if let Some(wallpaper_stack) = wallpaper_weak.upgrade() {
                    wallpaper::apply_wallpaper_transition(&wallpaper_stack, enabled);
                }
            });
        }
    }

    root.append(&stage_stack);
    overlay.add_overlay(&root);
    window.set_child(Some(&overlay));

    // Clock ticker updates both the idle clock and the compact sign-in clock.
    let clock_24h = config.clock_24h;
    update_clock_labels(
        &clock_label,
        &date_label,
        &idle_clock_label,
        &idle_date_label,
        clock_24h,
    );
    {
        let clock_weak = clock_label.downgrade();
        let date_weak = date_label.downgrade();
        let idle_clock_weak = idle_clock_label.downgrade();
        let idle_date_weak = idle_date_label.downgrade();
        glib::timeout_add_seconds_local(1, move || {
            let (Some(clock_lbl), Some(date_lbl), Some(idle_clock), Some(idle_date)) = (
                clock_weak.upgrade(),
                date_weak.upgrade(),
                idle_clock_weak.upgrade(),
                idle_date_weak.upgrade(),
            ) else {
                return glib::ControlFlow::Break;
            };
            update_clock_labels(&clock_lbl, &date_lbl, &idle_clock, &idle_date, clock_24h);
            glib::ControlFlow::Continue
        });
    }

    // Power popover with confirmation.
    let power_popover = build_power_popover(options.preview, &status_label);
    power_button.set_popover(Some(&power_popover));

    // Shared UI state.
    let busy = Rc::new(Cell::new(false));
    let active_pam_session = Rc::new(Cell::new(false));
    let prompt_mode = Rc::new(Cell::new(PromptKind::Secret));
    let active_user_override: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let generation = Rc::new(Cell::new(0u64));
    let stage = Rc::new(Cell::new(Stage::Idle));
    let last_account = Rc::new(Cell::new(initial_idx));

    // Sync identity card with selected account / manual entry.
    let sync_identity: Rc<dyn Fn()> = {
        let users = users.clone();
        let account_list = account_list.clone();
        let manual_user_entry = manual_user_entry.clone();
        let avatar_slot = avatar_slot.clone();
        let display_title = display_title.clone();
        let username_subtitle = username_subtitle.clone();
        Rc::new(move || {
            let selected = selected_account_index(&account_list, users.len());
            let listed = !users.is_empty() && selected < users.len();
            if listed {
                manual_user_entry.set_visible(false);
                if let Some(user) = users.get(selected) {
                    let avatar_path = user.avatar_path();
                    replace_avatar_slot(&avatar_slot, avatar_path.as_deref(), &user.initials(), 64);
                    display_title.set_label(&user.display_name);
                    if user.display_name == user.username {
                        username_subtitle.set_visible(false);
                    } else {
                        username_subtitle.set_label(&format!("@{}", user.username));
                        username_subtitle.set_visible(true);
                    }
                }
            } else {
                manual_user_entry.set_visible(true);
                let typed = manual_user_entry.text().trim().to_string();
                if typed.is_empty() {
                    replace_avatar_slot(&avatar_slot, None, "?", 64);
                    display_title.set_label("Other User");
                    username_subtitle.set_visible(false);
                } else {
                    replace_avatar_slot(&avatar_slot, None, &initials_for(&typed), 64);
                    display_title.set_label(&typed);
                    username_subtitle.set_visible(false);
                }
            }
        })
    };
    sync_identity();

    // Reset PAM prompt state and re-enable account/session controls.
    let reset_prompt_ui: Rc<dyn Fn()> = {
        let active_pam_session = active_pam_session.clone();
        let active_user_override = active_user_override.clone();
        let prompt_mode = prompt_mode.clone();
        let prompt_label = prompt_label.clone();
        let entry_stack = entry_stack.clone();
        let password_entry = password_entry.clone();
        let visible_entry = visible_entry.clone();
        let cancel_button = cancel_button.clone();
        let sign_in_text = sign_in_text.clone();
        let sign_in_button = sign_in_button.clone();
        let spinner = spinner.clone();
        let session_dropdown = session_dropdown.clone();
        let account_list = account_list.clone();
        let manual_user_entry = manual_user_entry.clone();
        Rc::new(move || {
            active_pam_session.set(false);
            *active_user_override.borrow_mut() = None;
            prompt_mode.set(PromptKind::Secret);
            prompt_label.set_label("Password");
            entry_stack.set_visible_child_name("secret");
            password_entry.set_text("");
            visible_entry.set_text("");
            cancel_button.set_visible(false);
            sign_in_text.set_label("Sign In");
            sign_in_button.set_sensitive(true);
            session_dropdown.set_sensitive(true);
            account_list.set_sensitive(true);
            manual_user_entry.set_sensitive(true);
            spinner.stop();
            spinner.set_visible(false);
        })
    };

    // Focus the active entry, or manual username when "Other" is selected.
    let focus_entry: Rc<dyn Fn()> = {
        let users = users.clone();
        let account_list = account_list.clone();
        let manual_user_entry = manual_user_entry.clone();
        let password_entry = password_entry.clone();
        let visible_entry = visible_entry.clone();
        let prompt_mode = prompt_mode.clone();
        Rc::new(move || {
            let selected = selected_account_index(&account_list, users.len());
            let is_other = users.is_empty() || selected >= users.len();
            if is_other && manual_user_entry.text().trim().is_empty() {
                manual_user_entry.grab_focus();
            } else if prompt_mode.get() == PromptKind::Visible {
                visible_entry.grab_focus();
            } else {
                password_entry.grab_focus();
            }
        })
    };

    // Invalidate in-flight responses, reset prompt UI, and cancel any PAM session.
    let cancel_inflight: Rc<dyn Fn()> = {
        let generation = generation.clone();
        let busy = busy.clone();
        let active_pam_session = active_pam_session.clone();
        let reset_prompt_ui = reset_prompt_ui.clone();
        let worker = worker.clone();
        Rc::new(move || {
            generation.set(generation.get().wrapping_add(1));
            let had_session = active_pam_session.get() || busy.get();
            busy.set(false);
            reset_prompt_ui();
            if had_session {
                worker.cancel(|_| {});
            }
        })
    };

    // Stage transitions.
    let enter_sign_in: Rc<dyn Fn()> = {
        let stage = stage.clone();
        let stage_stack = stage_stack.clone();
        let wordmark_label = wordmark_label.clone();
        let compact_clock_box = compact_clock_box.clone();
        let scrim = scrim.clone();
        let focus_entry = focus_entry.clone();
        let capslock_label = capslock_label.clone();
        let card_scroller = card_scroller.clone();
        let wallpaper_stack = wallpaper_stack.clone();
        Rc::new(move || {
            if stage.get() == Stage::SignIn {
                return;
            }
            stage.set(Stage::SignIn);
            wordmark_label.set_visible(false);
            compact_clock_box.set_visible(true);
            scrim.remove_css_class("delima-greeter-scrim-idle");
            wallpaper_stack.set_visible_child_name("blurred");
            stage_stack.set_visible_child_name("signin");
            sync_caps_lock_from_seat(&capslock_label);
            focus_entry();
            let adjustment = card_scroller.vadjustment();
            glib::idle_add_local_once(move || {
                adjustment.set_value(0.0);
            });
        })
    };

    let back_to_idle: Rc<dyn Fn()> = {
        let stage = stage.clone();
        let stage_stack = stage_stack.clone();
        let wordmark_label = wordmark_label.clone();
        let compact_clock_box = compact_clock_box.clone();
        let scrim = scrim.clone();
        let cancel_inflight = cancel_inflight.clone();
        let status_label = status_label.clone();
        let wallpaper_stack = wallpaper_stack.clone();
        Rc::new(move || {
            if stage.get() == Stage::Idle {
                return;
            }
            cancel_inflight();
            set_banner(&status_label, None);
            stage.set(Stage::Idle);
            wordmark_label.set_visible(true);
            compact_clock_box.set_visible(false);
            scrim.add_css_class("delima-greeter-scrim-idle");
            wallpaper_stack.set_visible_child_name("sharp");
            stage_stack.set_visible_child_name("idle");
        })
    };

    // Idle click enters sign-in.
    {
        let enter_sign_in = enter_sign_in.clone();
        let gesture = GestureClick::new();
        gesture.set_button(1);
        gesture.connect_pressed(move |_, _, _, _| enter_sign_in());
        idle_page.add_controller(gesture);
    }
    {
        let back_to_idle = back_to_idle.clone();
        back_button.connect_clicked(move |_| back_to_idle());
    }

    // Account selection: switching accounts cancels any active PAM prompt.
    {
        let last_account = last_account.clone();
        let sync_identity = sync_identity.clone();
        let cancel_inflight = cancel_inflight.clone();
        let active_pam_session = active_pam_session.clone();
        let busy = busy.clone();
        let status_label = status_label.clone();
        account_list.connect_row_selected(move |_, row| {
            let Some(row) = row else {
                return;
            };
            let index = row.index();
            if index < 0 {
                return;
            }
            let index = usize::try_from(index).unwrap_or(0);
            if index == last_account.get() {
                return;
            }
            last_account.set(index);
            sync_identity();
            set_banner(&status_label, None);
            if active_pam_session.get() || busy.get() {
                cancel_inflight();
            }
        });
    }
    {
        let users = users.clone();
        let focus_entry = focus_entry.clone();
        let manual_user_entry = manual_user_entry.clone();
        account_list.connect_row_activated(move |_, row| {
            let index = row.index();
            if index < 0 {
                return;
            }
            let index = usize::try_from(index).unwrap_or(0);
            if users.is_empty() || index >= users.len() {
                manual_user_entry.grab_focus();
            } else {
                focus_entry();
            }
        });
    }
    {
        let sync_identity = sync_identity.clone();
        let cancel_inflight = cancel_inflight.clone();
        let active_pam_session = active_pam_session.clone();
        let busy = busy.clone();
        let status_label = status_label.clone();
        manual_user_entry.connect_changed(move |_| {
            sync_identity();
            if active_pam_session.get() || busy.get() {
                set_banner(&status_label, None);
                cancel_inflight();
            }
        });
    }
    {
        let focus_entry = focus_entry.clone();
        let status_label = status_label.clone();
        let card = card.clone();
        let motion = motion.clone();
        manual_user_entry.connect_activate(move |entry| {
            if entry.text().trim().is_empty() {
                set_banner(
                    &status_label,
                    Some((BannerKind::Error, "Please enter a username.")),
                );
                trigger_shake(&card, motion.get());
                entry.grab_focus();
            } else {
                focus_entry();
            }
        });
    }

    // Submit action shared by Sign In button and Enter key on entries.
    let trigger_submit: Rc<dyn Fn()> = {
        let app = application.clone();
        let worker = worker.clone();
        let sessions = sessions.clone();
        let users = users.clone();
        let session_dropdown = session_dropdown.clone();
        let account_list = account_list.clone();
        let manual_user_entry = manual_user_entry.clone();
        let password_entry = password_entry.clone();
        let visible_entry = visible_entry.clone();
        let entry_stack = entry_stack.clone();
        let prompt_label = prompt_label.clone();
        let prompt_mode = prompt_mode.clone();
        let status_label = status_label.clone();
        let sign_in_button = sign_in_button.clone();
        let sign_in_text = sign_in_text.clone();
        let spinner = spinner.clone();
        let cancel_button = cancel_button.clone();
        let card = card.clone();
        let busy = busy.clone();
        let active_pam_session = active_pam_session.clone();
        let active_user_override = active_user_override.clone();
        let generation = generation.clone();
        let reset_prompt_ui = reset_prompt_ui.clone();
        let focus_entry = focus_entry.clone();
        let motion = motion.clone();
        let preview = options.preview;

        Rc::new(move || {
            if busy.get() {
                return;
            }

            let username = if let Some(active) = active_user_override.borrow().clone() {
                active
            } else {
                let selected = selected_account_index(&account_list, users.len());
                if !users.is_empty() && selected < users.len() {
                    users[selected].username.clone()
                } else {
                    manual_user_entry.text().trim().to_string()
                }
            };

            if username.is_empty() {
                set_banner(
                    &status_label,
                    Some((BannerKind::Error, "Please enter a username.")),
                );
                manual_user_entry.grab_focus();
                trigger_shake(&card, motion.get());
                return;
            }

            let response = match prompt_mode.get() {
                PromptKind::Secret => password_entry.text().to_string(),
                PromptKind::Visible => visible_entry.text().to_string(),
            };

            let session_idx = usize::try_from(session_dropdown.selected()).unwrap_or(0);
            let Some(session) = sessions.get(session_idx) else {
                set_banner(
                    &status_label,
                    Some((BannerKind::Error, "No desktop session is available.")),
                );
                return;
            };
            let session_name = session.display_name.clone();
            let session_cmd = session.exec.clone();
            let session_env = session.start_env();

            busy.set(true);
            set_banner(&status_label, None);
            sign_in_button.set_sensitive(false);
            session_dropdown.set_sensitive(false);
            account_list.set_sensitive(false);
            manual_user_entry.set_sensitive(false);
            spinner.set_visible(true);
            spinner.start();
            sign_in_text.set_label("Signing in…");
            cancel_button.set_visible(true);

            let in_active = active_pam_session.get();
            *active_user_override.borrow_mut() = Some(username.clone());
            let submit_generation = generation.get();

            let app = app.clone();
            let busy = busy.clone();
            let active_pam_session = active_pam_session.clone();
            let prompt_mode = prompt_mode.clone();
            let prompt_label = prompt_label.clone();
            let entry_stack = entry_stack.clone();
            let password_entry = password_entry.clone();
            let visible_entry = visible_entry.clone();
            let status_label = status_label.clone();
            let sign_in_button = sign_in_button.clone();
            let sign_in_text = sign_in_text.clone();
            let spinner = spinner.clone();
            let cancel_button = cancel_button.clone();
            let session_dropdown = session_dropdown.clone();
            let account_list = account_list.clone();
            let manual_user_entry = manual_user_entry.clone();
            let card = card.clone();
            let generation = generation.clone();
            let reset_prompt_ui = reset_prompt_ui.clone();
            let focus_entry = focus_entry.clone();
            let motion = motion.clone();

            worker.submit(
                username,
                response,
                session_name,
                session_cmd,
                session_env,
                in_active,
                move |outcome| {
                    // A stale response (account switch / cancel / back) must
                    // never overwrite the current prompt.
                    if generation.get() != submit_generation {
                        return;
                    }
                    busy.set(false);
                    spinner.stop();
                    spinner.set_visible(false);
                    sign_in_button.set_sensitive(true);
                    session_dropdown.set_sensitive(true);
                    account_list.set_sensitive(true);
                    manual_user_entry.set_sensitive(true);

                    match outcome {
                        AuthOutcome::Prompt {
                            kind,
                            message,
                            notices,
                        } => {
                            active_pam_session.set(true);
                            prompt_mode.set(kind);
                            prompt_label.set_label(&message);
                            cancel_button.set_visible(true);
                            sign_in_text.set_label("Continue");

                            if let Some((banner_kind, banner_msg)) = notices.last() {
                                set_banner(&status_label, Some((*banner_kind, banner_msg)));
                            } else {
                                set_banner(&status_label, None);
                            }
                            match kind {
                                PromptKind::Secret => {
                                    password_entry.set_text("");
                                    entry_stack.set_visible_child_name("secret");
                                }
                                PromptKind::Visible => {
                                    visible_entry.set_text("");
                                    entry_stack.set_visible_child_name("visible");
                                }
                            }
                            focus_entry();
                        }
                        AuthOutcome::SessionStarted {
                            username,
                            session_name,
                        } => {
                            if preview {
                                reset_prompt_ui();
                                set_banner(
                                    &status_label,
                                    Some((
                                        BannerKind::Info,
                                        &format!(
                                            "Preview signed in as {username} ({session_name})."
                                        ),
                                    )),
                                );
                                focus_entry();
                            } else {
                                app.quit();
                            }
                        }
                        AuthOutcome::Failed { message, notices } => {
                            reset_prompt_ui();
                            let full_msg = if let Some((_, notice)) = notices.last() {
                                format!("{notice} — {message}")
                            } else {
                                message
                            };
                            set_banner(&status_label, Some((BannerKind::Error, &full_msg)));
                            trigger_shake(&card, motion.get());
                            focus_entry();
                        }
                    }
                },
            );
        })
    };

    {
        let submit = trigger_submit.clone();
        sign_in_button.connect_clicked(move |_| submit());
    }
    {
        let submit = trigger_submit.clone();
        password_entry.connect_activate(move |_| submit());
    }
    {
        let submit = trigger_submit.clone();
        visible_entry.connect_activate(move |_| submit());
    }

    // Cancel button: cancel an active prompt or in-flight request.
    {
        let active_pam_session = active_pam_session.clone();
        let busy = busy.clone();
        let cancel_inflight = cancel_inflight.clone();
        let status_label = status_label.clone();
        let focus_entry = focus_entry.clone();
        cancel_button.connect_clicked(move |_| {
            if !(active_pam_session.get() || busy.get()) {
                return;
            }
            cancel_inflight();
            set_banner(
                &status_label,
                Some((BannerKind::Info, "Sign-in cancelled.")),
            );
            focus_entry();
        });
    }

    // Window keyboard controller: idle wake-up, Escape cancel/back, preview quit.
    {
        let stage = stage.clone();
        let enter_sign_in = enter_sign_in.clone();
        let back_to_idle = back_to_idle.clone();
        let cancel_inflight = cancel_inflight.clone();
        let active_pam_session = active_pam_session.clone();
        let busy = busy.clone();
        let status_label = status_label.clone();
        let focus_entry = focus_entry.clone();
        let capslock_label = capslock_label.clone();
        let app = application.clone();
        let preview = options.preview;
        let controller = gtk::EventControllerKey::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let caps_lock_label = capslock_label.clone();
        controller.connect_modifiers(move |_, state| {
            set_caps_lock_visible(
                &caps_lock_label,
                state.contains(gdk::ModifierType::LOCK_MASK),
            );
            glib::Propagation::Proceed
        });
        controller.connect_key_pressed(move |_, key, _, _| {
            if stage.get() == Stage::Idle {
                if key == gdk::Key::Escape {
                    if preview {
                        app.quit();
                        return glib::Propagation::Stop;
                    }
                    return glib::Propagation::Proceed;
                }
                if is_modifier_key(key) {
                    return glib::Propagation::Proceed;
                }
                enter_sign_in();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Escape {
                if active_pam_session.get() || busy.get() {
                    cancel_inflight();
                    set_banner(
                        &status_label,
                        Some((BannerKind::Info, "Sign-in cancelled.")),
                    );
                    focus_entry();
                } else {
                    back_to_idle();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(controller);
    }

    // Compact layout for low-resolution screens.
    {
        let root_weak = root.downgrade();
        let card_weak = card.downgrade();
        let date_weak = date_label.downgrade();
        let preview_weak = preview_pill.as_ref().map(Label::downgrade);
        let hint_weak = hint_label.downgrade();
        let account_scroller_weak = account_scroller.downgrade();
        let wallpaper_source = wallpaper_source.clone();
        let blurred_picture_weak = blurred_wallpaper_picture.as_ref().map(Picture::downgrade);
        let last_blur_work = Rc::new(Cell::new((0u32, 0u32)));
        window.connect_realize(move |win| {
            let Some(surface) = win.surface() else {
                return;
            };
            let root_weak = root_weak.clone();
            let card_weak = card_weak.clone();
            let date_weak = date_weak.clone();
            let preview_weak = preview_weak.clone();
            let hint_weak = hint_weak.clone();
            let account_scroller_weak = account_scroller_weak.clone();
            let wallpaper_source = wallpaper_source.clone();
            let blurred_picture_weak = blurred_picture_weak.clone();
            let last_blur_work = last_blur_work.clone();
            surface.connect_layout(move |_, width, height| {
                let compact = width < 760 || height < 600;
                let out_w = u32::try_from(width.max(1)).unwrap_or(1);
                let out_h = u32::try_from(height.max(1)).unwrap_or(1);
                let work = wallpaper::blur_work_size(out_w, out_h);
                if last_blur_work.get() != work {
                    last_blur_work.set(work);
                    if let (Some(source), Some(picture)) = (
                        wallpaper_source.as_ref().as_ref(),
                        blurred_picture_weak
                            .as_ref()
                            .and_then(glib::WeakRef::upgrade),
                    ) {
                        wallpaper::update_blurred_picture(&picture, source, out_w, out_h);
                    }
                }
                if let Some(root) = root_weak.upgrade() {
                    if compact {
                        root.add_css_class("delima-greeter-compact");
                        root.set_margin_top(10);
                        root.set_margin_bottom(10);
                        root.set_margin_start(12);
                        root.set_margin_end(12);
                    } else {
                        root.remove_css_class("delima-greeter-compact");
                        root.set_margin_top(18);
                        root.set_margin_bottom(18);
                        root.set_margin_start(20);
                        root.set_margin_end(20);
                    }
                }
                if let Some(card) = card_weak.upgrade() {
                    card.set_width_request(if compact { 300 } else { 380 });
                    card.set_spacing(if compact { 8 } else { 12 });
                }
                if let Some(scroller) = account_scroller_weak.upgrade() {
                    scroller.set_min_content_height(if compact { 64 } else { 120 });
                    scroller.set_max_content_height(if compact { 96 } else { 148 });
                }
                if let Some(hint) = hint_weak.upgrade() {
                    hint.set_visible(!compact);
                }
                if let Some(date) = date_weak.upgrade() {
                    date.set_visible(!compact);
                }
                if let Some(pill) = preview_weak.as_ref().and_then(glib::WeakRef::upgrade) {
                    pill.set_visible(!compact);
                }
            });
        });
    }

    GreeterUi {
        window,
        session_dropdown,
        clock_label,
        date_label,
        sign_in_button,
        power_button,
        status_label,
        stage_stack,
        wallpaper_stack,
        idle_clock_label,
        idle_date_label,
        account_list,
        account_scroller,
        manual_user_entry,
        password_entry,
        visible_entry,
        prompt_label,
        cancel_button,
        capslock_label,
        card,
        root,
        avatar_slot,
        enter_sign_in,
        back_to_idle,
    }
}

fn configure_window_surface(window: &ApplicationWindow, options: &UiOptions) {
    #[cfg(feature = "layer-shell")]
    if options.layer_shell && gtk4_layer_shell::is_supported() {
        use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
        window.init_layer_shell();
        window.set_namespace(Some("delima-greeter"));
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(-1);
        window.set_keyboard_mode(KeyboardMode::Exclusive);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
        }
        return;
    }

    if options.preview {
        window.set_default_size(1100, 680);
    } else {
        window.set_default_size(1280, 800);
        window.fullscreen();
    }
}

fn update_clock_labels(
    clock_label: &Label,
    date_label: &Label,
    idle_clock_label: &Label,
    idle_date_label: &Label,
    clock_24h: bool,
) {
    if let Ok(now) = glib::DateTime::now_local() {
        let (time, date) = format_clock_and_date(&now, clock_24h);
        clock_label.set_label(&time);
        date_label.set_label(&date);
        idle_clock_label.set_label(&time);
        idle_date_label.set_label(&date);
    }
}

fn set_banner(label: &Label, state: Option<(BannerKind, &str)>) {
    label.remove_css_class("error");
    label.remove_css_class("info");
    match state {
        Some((kind, msg)) if !msg.trim().is_empty() => {
            label.add_css_class(match kind {
                BannerKind::Error => "error",
                BannerKind::Info => "info",
            });
            label.set_label(msg);
            label.set_visible(true);
        }
        _ => {
            label.set_label("");
            label.set_visible(false);
        }
    }
}

fn trigger_shake(card: &GtkBox, animate: bool) {
    card.add_css_class("delima-greeter-shake");
    if !animate {
        let weak = card.downgrade();
        glib::timeout_add_local_once(Duration::from_millis(180), move || {
            if let Some(c) = weak.upgrade() {
                c.remove_css_class("delima-greeter-shake");
            }
        });
        return;
    }
    card.set_margin_start(14);
    let weak = card.downgrade();
    glib::timeout_add_local_once(Duration::from_millis(75), move || {
        let Some(c) = weak.upgrade() else { return };
        c.set_margin_start(0);
        c.set_margin_end(14);
        let weak2 = c.downgrade();
        glib::timeout_add_local_once(Duration::from_millis(75), move || {
            let Some(c) = weak2.upgrade() else { return };
            c.set_margin_end(0);
            c.set_margin_start(8);
            let weak3 = c.downgrade();
            glib::timeout_add_local_once(Duration::from_millis(75), move || {
                let Some(c) = weak3.upgrade() else { return };
                c.set_margin_start(0);
                c.remove_css_class("delima-greeter-shake");
            });
        });
    });
}

fn wire_capslock_indicator(label: &Label) {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let Some(seat) = display.default_seat() else {
        return;
    };
    let weak = label.downgrade();
    let update: Rc<dyn Fn(bool)> = Rc::new(move |locked| {
        if let Some(lbl) = weak.upgrade() {
            set_caps_lock_visible(&lbl, locked);
        }
    });

    let devices = seat.devices(gdk::SeatCapabilities::KEYBOARD);
    if devices.is_empty() {
        if let Some(keyboard) = seat.keyboard() {
            update(keyboard.is_caps_locked());
            let update = update.clone();
            keyboard.connect_caps_lock_state_notify(move |device| {
                update(device.is_caps_locked());
            });
        }
    } else {
        for device in devices {
            update(device.is_caps_locked());
            let update = update.clone();
            device.connect_caps_lock_state_notify(move |dev| {
                update(dev.is_caps_locked());
            });
        }
    }

    let added_update = update.clone();
    seat.connect_device_added(move |_seat, device| {
        if device.source() == gdk::InputSource::Keyboard {
            added_update(device.is_caps_locked());
            let update = added_update.clone();
            device.connect_caps_lock_state_notify(move |dev| {
                update(dev.is_caps_locked());
            });
        }
    });
}

#[derive(Clone, Copy)]
enum PowerAction {
    Suspend,
    Reboot,
    Shutdown,
}

impl PowerAction {
    fn label(self) -> &'static str {
        match self {
            Self::Suspend => "Suspend",
            Self::Reboot => "Reboot",
            Self::Shutdown => "Shut Down",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Suspend => "weather-clear-night-symbolic",
            Self::Reboot => "system-reboot-symbolic",
            Self::Shutdown => "system-shutdown-symbolic",
        }
    }

    fn systemctl_verb(self) -> &'static str {
        match self {
            Self::Suspend => "suspend",
            Self::Reboot => "reboot",
            Self::Shutdown => "poweroff",
        }
    }
}

fn build_power_popover(preview: bool, status_label: &Label) -> Popover {
    let popover = Popover::new();
    popover.add_css_class(style::GLASS);
    popover.set_has_arrow(true);

    let stack = Stack::new();
    stack.add_css_class("delima-greeter-power-popover");

    let menu_box = GtkBox::new(Orientation::Vertical, 4);
    let confirm_box = GtkBox::new(Orientation::Vertical, 10);
    let confirm_title = Label::new(None);
    confirm_title.add_css_class("tupai-card-title");
    confirm_title.set_halign(Align::Start);
    let confirm_body = Label::new(None);
    confirm_body.add_css_class("tupai-caption");
    confirm_body.set_wrap(true);
    confirm_body.set_max_width_chars(28);
    confirm_body.set_xalign(0.0);

    let confirm_actions = GtkBox::new(Orientation::Horizontal, 8);
    confirm_actions.set_halign(Align::End);
    let back_btn = Button::with_label("Cancel");
    back_btn.add_css_class(style::FLAT);
    let exec_btn = Button::with_label("Confirm");
    confirm_actions.append(&back_btn);
    confirm_actions.append(&exec_btn);

    confirm_box.append(&confirm_title);
    confirm_box.append(&confirm_body);
    confirm_box.append(&confirm_actions);

    stack.add_named(&menu_box, Some("menu"));
    stack.add_named(&confirm_box, Some("confirm"));
    stack.set_visible_child_name("menu");

    let selected_action: Rc<Cell<PowerAction>> = Rc::new(Cell::new(PowerAction::Suspend));

    for action in [
        PowerAction::Suspend,
        PowerAction::Reboot,
        PowerAction::Shutdown,
    ] {
        let btn = Button::new();
        btn.add_css_class(style::FLAT);
        btn.add_css_class("delima-greeter-power-item");
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.append(&Image::from_icon_name(action.icon()));
        row.append(&Label::new(Some(action.label())));
        btn.set_child(Some(&row));

        let stack = stack.clone();
        let confirm_title = confirm_title.clone();
        let confirm_body = confirm_body.clone();
        let exec_btn = exec_btn.clone();
        let selected_action = selected_action.clone();
        btn.connect_clicked(move |_| {
            selected_action.set(action);
            confirm_title.set_label(&format!("{}?", action.label()));
            confirm_body.set_label(if preview {
                "Preview mode: this action will be simulated without changing machine power state."
            } else {
                "Any unsaved work in background sessions may be lost."
            });
            exec_btn.remove_css_class(style::PRIMARY);
            exec_btn.remove_css_class(style::DESTRUCTIVE);
            exec_btn.add_css_class(match action {
                PowerAction::Shutdown => style::DESTRUCTIVE,
                _ => style::PRIMARY,
            });
            exec_btn.set_label(action.label());
            stack.set_visible_child_name("confirm");
        });
        menu_box.append(&btn);
    }

    {
        let stack = stack.clone();
        back_btn.connect_clicked(move |_| stack.set_visible_child_name("menu"));
    }
    {
        let popover_ref = popover.downgrade();
        let stack = stack.clone();
        let status_label = status_label.clone();
        let selected_action = selected_action.clone();
        exec_btn.connect_clicked(move |_| {
            let action = selected_action.get();
            stack.set_visible_child_name("menu");
            if let Some(p) = popover_ref.upgrade() {
                p.popdown();
            }
            if preview {
                set_banner(
                    &status_label,
                    Some((
                        BannerKind::Info,
                        &format!(
                            "Preview mode: {} simulated (no power action taken).",
                            action.label()
                        ),
                    )),
                );
            } else {
                run_power_action(action, &status_label);
            }
        });
    }

    {
        let stack = stack.clone();
        popover.connect_closed(move |_| {
            stack.set_visible_child_name("menu");
        });
    }

    popover.set_child(Some(&stack));
    popover
}

fn run_power_action(action: PowerAction, status_label: &Label) {
    let verb = action.systemctl_verb();
    let argv: [OsString; 2] = [OsString::from("systemctl"), OsString::from(verb)];
    let borrowed: [&std::ffi::OsStr; 2] = [argv[0].as_os_str(), argv[1].as_os_str()];
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let Ok(subprocess) = gio::Subprocess::newv(&borrowed, flags) else {
        set_banner(
            status_label,
            Some((
                BannerKind::Error,
                &format!("Could not run systemctl {verb}."),
            )),
        );
        return;
    };
    let status_weak = status_label.downgrade();
    let label = action.label();
    let finished = subprocess.clone();
    subprocess.communicate_utf8_async(None, gio::Cancellable::NONE, move |res| {
        let Some(status) = status_weak.upgrade() else {
            return;
        };
        match res {
            Ok((_, stderr)) if finished.exit_status() != 0 => {
                let msg = stderr
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{label} failed (systemctl exited non-zero)"));
                set_banner(&status, Some((BannerKind::Error, &msg)));
            }
            Err(err) => {
                set_banner(
                    &status,
                    Some((BannerKind::Error, &format!("{label} failed: {err}"))),
                );
            }
            Ok(_) => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::greetd::MockGreetd;
    use std::time::Instant;

    fn pump_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + timeout;
        while !predicate() {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn settle() {
        let context = glib::MainContext::default();
        for _ in 0..6 {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn focus_within(window: &ApplicationWindow, target: &impl IsA<gtk::Widget>) -> bool {
        let target = target.upcast_ref::<gtk::Widget>();
        let mut current = gtk::prelude::RootExt::focus(window);
        while let Some(widget) = current {
            if &widget == target {
                return true;
            }
            current = widget.parent();
        }
        false
    }

    fn test_sessions() -> Vec<SessionEntry> {
        vec![SessionEntry {
            id: "delima.desktop".into(),
            name: "DELIMA".into(),
            display_name: "DELIMA".into(),
            comment: None,
            exec: vec!["delima-session".into()],
            kind: SessionKind::Wayland,
            desktop_names: Some("delima".into()),
        }]
    }

    fn test_user(username: &str, display_name: &str, uid: u32) -> UserEntry {
        UserEntry {
            username: username.into(),
            display_name: display_name.into(),
            uid,
            home: format!("/home/{username}"),
            shell: "/bin/bash".into(),
        }
    }

    fn test_users() -> Vec<UserEntry> {
        vec![
            test_user("alice", "Alice Example", 1000),
            test_user("bob", "Bob Example", 1001),
            test_user("mfa", "MFA Tester", 1002),
        ]
    }

    fn test_app(id: &str) -> Application {
        let app = Application::builder().application_id(id).build();
        let _ = app.register(gio::Cancellable::NONE);
        app
    }

    fn test_theme(
        config: &GreeterConfig,
        appearance_override: Option<tupai::Appearance>,
    ) -> (ThemeManager, std::path::PathBuf) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-greeter-test-{}-{unique}.conf",
            std::process::id()
        ));
        let appearance = appearance_override.unwrap_or_else(|| config.to_appearance());
        let _ = tupai::save_appearance(&path, appearance);
        (ThemeManager::install_with_path(path.clone()), path)
    }

    #[test]
    fn clock_formatting_respects_12h_and_24h() {
        let dt = glib::DateTime::from_utc(2026, 12, 15, 17, 5, 0.0).unwrap();
        let (t24, date) = format_clock_and_date(&dt, true);
        let (t12, _) = format_clock_and_date(&dt, false);
        assert_eq!(t24, "17:05");
        assert!(t12.contains("5:05"));
        assert!(!date.is_empty());
    }

    #[gtk::test]
    fn ui_build_smoke_test_in_preview_mode() {
        if gdk::Display::default().is_none() {
            return;
        }
        let config = GreeterConfig::default();
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterTest");

        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            vec![test_user("alice", "Alice", 1000)],
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        assert!(ui.window.has_css_class("delima-native"));
        assert_eq!(ui.session_dropdown.selected(), 0);
        assert_eq!(ui.stage_stack.visible_child_name().as_deref(), Some("idle"));
        assert!(!ui.clock_label.label().is_empty());
        assert!(!ui.idle_clock_label.label().is_empty());
        assert!(!ui.status_label.is_visible());
        assert!(ui.sign_in_button.has_css_class(style::PRIMARY));
        assert_eq!(ui.account_list.row_at_index(0).map(|r| r.index()), Some(0));
        assert_eq!(ui.account_list.row_at_index(1).map(|r| r.index()), Some(1));
        assert!(ui.account_list.row_at_index(2).is_none());
        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn wallpaper_crossfades_between_idle_and_sign_in() {
        if gdk::Display::default().is_none() {
            return;
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let wallpaper_path = std::env::temp_dir().join(format!(
            "delima-greeter-wallpaper-{}-{unique}.png",
            std::process::id()
        ));
        let pixbuf =
            gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 16, 16)
                .expect("pixbuf");
        pixbuf
            .savev(&wallpaper_path, "png", &[])
            .expect("save test wallpaper");
        let config = GreeterConfig {
            wallpaper: Some(wallpaper_path.clone()),
            ..GreeterConfig::default()
        };
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterWallpaperTest");
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            test_users(),
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        assert_eq!(
            ui.wallpaper_stack.visible_child_name().as_deref(),
            Some("sharp")
        );
        ui.enter_sign_in();
        assert_eq!(
            ui.wallpaper_stack.visible_child_name().as_deref(),
            Some("blurred")
        );
        ui.back_to_idle();
        assert_eq!(
            ui.wallpaper_stack.visible_child_name().as_deref(),
            Some("sharp")
        );
        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
        let _ = std::fs::remove_file(&wallpaper_path);
    }

    #[gtk::test]
    #[allow(deprecated)]
    fn sign_in_button_uses_cr_on_accent_contrast_for_bright_and_dark_accents() {
        if gdk::Display::default().is_none() {
            return;
        }
        let css = include_str!("greeter.css");
        assert!(css.contains("button.tupai-primary"));
        assert!(css.contains("color: @cr_on_accent;"));
        assert!(css.contains("passwordentry:focus-within"));

        // Verify bright cyan accent switches Sign In label ink to dark (#111317)
        // via Tupai's @cr_on_accent contrast token rather than faint white.
        let config = GreeterConfig {
            accent: tupai::AccentColor::from_rgb(0x00, 0xe5, 0xff),
            ..GreeterConfig::default()
        };
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterContrastTest");
        let ui = build(
            &app,
            &theme,
            &config,
            Vec::new(),
            Vec::new(),
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        let fg = ui.sign_in_button.style_context().color();
        assert!(
            fg.red() < 0.2 && fg.green() < 0.2 && fg.blue() < 0.2,
            "bright cyan accent must use dark @cr_on_accent ink on Sign In button, got {fg:?}"
        );
        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn reduced_motion_disables_stage_crossfade() {
        if gdk::Display::default().is_none() {
            return;
        }
        let config = GreeterConfig::default();
        let mut appearance = config.to_appearance();
        appearance.window_animation = tupai::WindowAnimation::Off;
        let (theme, appearance_path) = test_theme(&config, Some(appearance));
        let app = test_app("io.delima.DelimaGreeterMotionTest");
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            test_users(),
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        assert_eq!(ui.stage_stack.transition_type(), StackTransitionType::None);
        assert_eq!(ui.stage_stack.transition_duration(), 0);
        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn sign_in_flow_focus_failure_cancel_and_account_switch() {
        if gdk::Display::default().is_none() {
            return;
        }
        let config = GreeterConfig::default();
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterFlowTest");
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            test_users(),
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        ui.window.present();
        assert!(
            pump_until(
                || ui.window.is_mapped() && ui.window.width() > 0,
                Duration::from_secs(3)
            ),
            "greeter window must map"
        );
        settle();

        // Stage 1: idle clock.
        assert_eq!(ui.stage_stack.visible_child_name().as_deref(), Some("idle"));
        assert!(ui.idle_clock_label.is_visible());

        // Wake to stage 2: password entry takes focus for a listed account.
        ui.enter_sign_in();
        settle();
        assert_eq!(
            ui.stage_stack.visible_child_name().as_deref(),
            Some("signin")
        );
        assert!(
            focus_within(&ui.window, &ui.password_entry),
            "password entry must own focus, got {:?}",
            gtk::prelude::RootExt::focus(&ui.window).map(|w| w.type_().name().to_string())
        );

        // Caps Lock indicator state helper.
        set_caps_lock_visible(&ui.capslock_label, true);
        assert!(ui.capslock_label.is_visible());
        set_caps_lock_visible(&ui.capslock_label, false);
        assert!(!ui.capslock_label.is_visible());

        // Failed login shows an error, resets the prompt, and keeps focus.
        ui.password_entry.set_text("wrong");
        ui.sign_in_button.emit_clicked();
        assert!(
            pump_until(
                || ui.status_label.is_visible() && ui.sign_in_button.is_sensitive(),
                Duration::from_secs(3)
            ),
            "failed login banner must appear"
        );
        settle();
        assert!(ui.status_label.is_visible());
        assert!(ui.status_label.has_css_class("error"));
        assert!(ui.status_label.label().contains("Authentication failed"));
        assert!(ui.account_list.is_sensitive());
        assert_eq!(ui.prompt_label.label(), "Password");
        assert!(focus_within(&ui.window, &ui.password_entry));

        // Select the MFA account and complete the first factor to reach a
        // visible prompt, then cancel it.
        let mfa_row = ui.account_list.row_at_index(2).expect("mfa row");
        ui.account_list.select_row(Some(&mfa_row));
        settle();
        assert_eq!(ui.account_list.selected_row().map(|r| r.index()), Some(2));
        ui.password_entry.set_text("secret");
        ui.sign_in_button.emit_clicked();
        assert!(
            pump_until(
                || ui.prompt_label.label() == "One-time code (enter 123456):",
                Duration::from_secs(3)
            ),
            "MFA visible prompt must appear"
        );
        settle();
        assert!(WidgetExt::is_visible(&ui.visible_entry));
        assert!(ui.cancel_button.is_visible());
        assert!(focus_within(&ui.window, &ui.visible_entry));

        ui.cancel_button.emit_clicked();
        settle();
        assert_eq!(ui.prompt_label.label(), "Password");
        assert!(!ui.cancel_button.is_visible());
        assert!(ui.status_label.is_visible());
        assert!(ui.status_label.has_css_class("info"));
        assert!(ui.status_label.label().contains("cancelled"));
        assert!(focus_within(&ui.window, &ui.password_entry));

        // Switch accounts during an active prompt: stale prompt must be
        // discarded and the new account must authenticate cleanly.
        ui.account_list.select_row(Some(&mfa_row));
        settle();
        ui.password_entry.set_text("secret");
        ui.sign_in_button.emit_clicked();
        assert!(
            pump_until(
                || ui.prompt_label.label() == "One-time code (enter 123456):",
                Duration::from_secs(3)
            ),
            "MFA prompt must reappear"
        );
        settle();
        let alice_row = ui.account_list.row_at_index(0).expect("alice row");
        ui.account_list.select_row(Some(&alice_row));
        settle();
        assert_eq!(ui.prompt_label.label(), "Password");
        assert!(!ui.cancel_button.is_visible());
        assert!(!ui.status_label.is_visible());
        assert!(!WidgetExt::is_visible(&ui.manual_user_entry));
        // Identity now belongs to Alice.
        assert_eq!(ui.account_list.selected_row().map(|r| r.index()), Some(0));
        ui.password_entry.set_text("secret");
        ui.sign_in_button.emit_clicked();
        assert!(
            pump_until(
                || ui
                    .status_label
                    .label()
                    .contains("Preview signed in as alice"),
                Duration::from_secs(3)
            ),
            "alice must sign in after switching away from stale MFA prompt"
        );
        settle();
        assert!(ui.status_label.is_visible());
        assert!(ui.status_label.has_css_class("info"));
        assert_eq!(ui.prompt_label.label(), "Password");

        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    fn test_sessions_two() -> Vec<SessionEntry> {
        vec![
            SessionEntry {
                id: "delima.desktop".into(),
                name: "DELIMA".into(),
                display_name: "DELIMA".into(),
                comment: None,
                exec: vec!["delima-session".into()],
                kind: SessionKind::Wayland,
                desktop_names: Some("delima".into()),
            },
            SessionEntry {
                id: "gnome.desktop".into(),
                name: "GNOME".into(),
                display_name: "GNOME".into(),
                comment: None,
                exec: vec!["gnome-session".into()],
                kind: SessionKind::Wayland,
                desktop_names: Some("GNOME".into()),
            },
        ]
    }

    #[gtk::test]
    fn manual_other_user_and_session_selection_work() {
        if gdk::Display::default().is_none() {
            return;
        }
        let config = GreeterConfig::default();
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterManualTest");
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions_two(),
            vec![
                test_user("alice", "Alice Example", 1000),
                test_user("bob", "Bob Example", 1001),
            ],
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        ui.window.present();
        assert!(
            pump_until(
                || ui.window.is_mapped() && ui.window.width() > 0,
                Duration::from_secs(3)
            ),
            "greeter window must map"
        );
        settle();
        ui.enter_sign_in();
        settle();

        ui.session_dropdown.set_selected(1);
        settle();
        assert_eq!(ui.session_dropdown.selected(), 1);

        // Select "Other user...", type a manual username, and sign in.
        let other_row = ui.account_list.row_at_index(2).expect("other row");
        ui.account_list.select_row(Some(&other_row));
        settle();
        assert!(WidgetExt::is_visible(&ui.manual_user_entry));
        ui.manual_user_entry.set_text("carol");
        ui.password_entry.set_text("secret");
        ui.sign_in_button.emit_clicked();
        assert!(
            pump_until(
                || ui
                    .status_label
                    .label()
                    .contains("Preview signed in as carol (GNOME)"),
                Duration::from_secs(3)
            ),
            "manual Other user must sign in with the selected session"
        );
        settle();
        assert!(ui.status_label.has_css_class("info"));
        assert_eq!(ui.prompt_label.label(), "Password");

        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    struct SlowFirstBackend {
        inner: MockGreetd,
        delay: Duration,
        delay_next_create: bool,
    }

    impl GreetdBackend for SlowFirstBackend {
        fn send(&mut self, request: &Request) -> Result<Response, GreetdError> {
            if self.delay_next_create && matches!(request, Request::CreateSession { .. }) {
                self.delay_next_create = false;
                std::thread::sleep(self.delay);
            }
            self.inner.send(request)
        }
    }

    #[gtk::test]
    fn stale_in_flight_response_is_ignored_after_cancel_and_account_switch() {
        if gdk::Display::default().is_none() {
            return;
        }
        let config = GreeterConfig::default();
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterStaleTest");
        let backend = SlowFirstBackend {
            inner: MockGreetd::preview(),
            delay: Duration::from_millis(180),
            delay_next_create: true,
        };
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            test_users(),
            Box::new(backend),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        ui.window.present();
        assert!(
            pump_until(
                || ui.window.is_mapped() && ui.window.width() > 0,
                Duration::from_secs(3)
            ),
            "greeter window must map"
        );
        settle();
        ui.enter_sign_in();
        settle();

        // Start a slow login for Alice, then cancel while it is in flight.
        ui.password_entry.set_text("secret");
        ui.sign_in_button.emit_clicked();
        assert!(
            !ui.sign_in_button.is_sensitive(),
            "submit must disable action"
        );
        ui.cancel_button.emit_clicked();
        settle();
        assert!(!ui.cancel_button.is_visible());

        // Switch to Bob while Alice's response is still pending in the worker.
        let bob_row = ui.account_list.row_at_index(1).expect("bob row");
        ui.account_list.select_row(Some(&bob_row));
        settle();
        assert_eq!(ui.account_list.selected_row().map(|r| r.index()), Some(1));

        // Let the stale Alice response arrive. It must not reopen a prompt,
        // restore Cancel, or clear the account selection.
        let deadline = Instant::now() + Duration::from_millis(350);
        while Instant::now() < deadline {
            while glib::MainContext::default().pending() {
                let _ = glib::MainContext::default().iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ui.prompt_label.label(), "Password");
        assert!(!ui.cancel_button.is_visible());
        assert!(!ui.status_label.is_visible());
        assert_eq!(ui.account_list.selected_row().map(|r| r.index()), Some(1));
        assert!(ui.sign_in_button.is_sensitive());

        // Bob authenticates cleanly after the stale response was discarded.
        ui.password_entry.set_text("secret");
        ui.sign_in_button.emit_clicked();
        assert!(
            pump_until(|| ui.sign_in_button.is_sensitive(), Duration::from_secs(3)),
            "bob prompt must settle"
        );
        settle();
        assert_eq!(ui.prompt_label.label(), "Password");
        ui.password_entry.set_text("secret");
        ui.sign_in_button.emit_clicked();
        assert!(
            pump_until(
                || ui.status_label.label().contains("Preview signed in as bob"),
                Duration::from_secs(3)
            ),
            "bob must sign in after stale response was ignored"
        );

        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn long_account_list_and_low_resolution_stay_compact() {
        if gdk::Display::default().is_none() {
            return;
        }
        let config = GreeterConfig::default();
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterLowResTest");
        let users: Vec<UserEntry> = (0..30)
            .map(|index| {
                test_user(
                    &format!("user{index}"),
                    &format!("User {index}"),
                    1000 + index,
                )
            })
            .collect();
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            users,
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        ui.window.set_default_size(480, 420);
        ui.window.present();
        assert!(
            pump_until(
                || ui.window.is_mapped() && ui.root.has_css_class("delima-greeter-compact"),
                Duration::from_secs(3)
            ),
            "compact layout class must apply on a small window"
        );
        settle();
        assert!(ui.root.has_css_class("delima-greeter-compact"));
        assert_eq!(ui.card.width_request(), 300);
        ui.enter_sign_in();
        settle();
        assert_eq!(
            ui.account_list.row_at_index(30).map(|r| r.index()),
            Some(30)
        );
        assert!(ui.account_list.row_at_index(31).is_none());
        assert_eq!(
            ui.account_scroller.policy(),
            (PolicyType::Never, PolicyType::Automatic)
        );
        assert_eq!(ui.account_scroller.max_content_height(), 96);
        // At 480x420 the compact card must either fit or scroll, never clip
        // the primary action outside the viewport.
        let mut ancestor = ui.card.parent();
        let mut scroller = None;
        while let Some(node) = ancestor {
            if let Ok(found) = node.clone().downcast::<ScrolledWindow>() {
                scroller = Some(found);
                break;
            }
            ancestor = node.parent();
        }
        let scroller = scroller.expect("card scroller");
        let adjustment = scroller.vadjustment();
        assert!(
            ui.card.height() <= scroller.height() + 1
                || adjustment.upper() > adjustment.page_size(),
            "compact sign-in card must fit or scroll: card={} scroller={} upper={} page={}",
            ui.card.height(),
            scroller.height(),
            adjustment.upper(),
            adjustment.page_size()
        );
        assert!(ui.sign_in_button.is_sensitive());

        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    fn card_scroller(ui: &GreeterUi) -> ScrolledWindow {
        let mut ancestor = ui.card.parent();
        while let Some(node) = ancestor {
            if let Ok(found) = node.clone().downcast::<ScrolledWindow>() {
                return found;
            }
            ancestor = node.parent();
        }
        panic!("card scroller");
    }

    #[gtk::test]
    fn sign_in_card_is_vertically_centered_when_viewport_has_space() {
        if gdk::Display::default().is_none() {
            return;
        }
        let config = GreeterConfig::default();
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterCardCenterTest");
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            test_users(),
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        ui.window.set_default_size(900, 900);
        ui.window.present();
        assert!(
            pump_until(
                || ui.window.is_mapped() && ui.window.height() > 0,
                Duration::from_secs(3)
            ),
            "tall window must map"
        );
        ui.enter_sign_in();
        settle();
        let scroller = card_scroller(&ui);
        let host = ui.card.parent().expect("card host");
        assert!(host.vexpands());
        assert_eq!(host.valign(), Align::Center);
        assert_eq!(ui.card.valign(), Align::Center);
        let bounds = ui.card.compute_bounds(&scroller).expect("card bounds");
        let expected = (scroller.height() as f32 - bounds.height()) / 2.0;
        assert!(
            (bounds.y() - expected).abs() <= 2.0,
            "card must be vertically centered: y={} expected={} scroller_height={} card_height={}",
            bounds.y(),
            expected,
            scroller.height(),
            bounds.height()
        );
        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    #[gtk::test]
    fn sign_in_card_scrolls_on_short_viewport() {
        if gdk::Display::default().is_none() {
            return;
        }
        let config = GreeterConfig::default();
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterCardScrollTest");
        let users: Vec<UserEntry> = (0..30)
            .map(|index| {
                test_user(
                    &format!("user{index}"),
                    &format!("User {index}"),
                    1000 + index,
                )
            })
            .collect();
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            users,
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        ui.window.set_default_size(480, 300);
        ui.window.present();
        assert!(
            pump_until(
                || ui.window.is_mapped() && ui.window.height() > 0,
                Duration::from_secs(3)
            ),
            "short window must map"
        );
        ui.enter_sign_in();
        settle();
        let scroller = card_scroller(&ui);
        assert_eq!(
            scroller.policy(),
            (PolicyType::Never, PolicyType::Automatic)
        );
        // The window cannot shrink below the idle stage minimum here, so grow
        // the card beyond the available viewport to exercise real overflow.
        ui.status_label.set_label(&"Sign-in failed. ".repeat(40));
        ui.status_label.set_visible(true);
        settle();
        let adjustment = scroller.vadjustment();
        assert!(
            ui.card.height() > scroller.height(),
            "short viewport must need scrolling: window={} card={} scroller={} upper={} page={}",
            ui.window.height(),
            ui.card.height(),
            scroller.height(),
            adjustment.upper(),
            adjustment.page_size()
        );
        assert!(
            adjustment.upper() > adjustment.page_size(),
            "scrolled window must expose scroll range: upper={} page={}",
            adjustment.upper(),
            adjustment.page_size()
        );
        let before = ui.card.compute_bounds(&scroller).expect("card bounds");
        adjustment.set_value(adjustment.upper() - adjustment.page_size());
        settle();
        let after = ui
            .card
            .compute_bounds(&scroller)
            .expect("scrolled card bounds");
        assert!(
            after.y() < before.y(),
            "scrolling must move the card: before_y={} after_y={}",
            before.y(),
            after.y()
        );
        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
    }

    fn css_rule<'a>(css: &'a str, selector: &str) -> &'a str {
        let needle = format!("{selector} {{");
        let start = css
            .find(&needle)
            .unwrap_or_else(|| panic!("missing CSS rule {selector}"))
            + needle.len();
        let end = css[start..].find('}').expect("unterminated CSS rule");
        &css[start..start + end]
    }

    #[test]
    fn greeter_css_uses_squircle_avatar_radii_not_full_circles() {
        let css = include_str!("greeter.css");
        let avatar = css_rule(css, ".delima-greeter-avatar");
        assert!(avatar.contains("min-width: 64px"));
        assert!(avatar.contains("min-height: 64px"));
        assert!(avatar.contains("border-radius: 14px"));
        assert!(!avatar.contains("999px"));

        let badge = css_rule(css, ".delima-greeter-account-badge");
        assert!(badge.contains("min-width: 28px"));
        assert!(badge.contains("min-height: 28px"));
        assert!(badge.contains("border-radius: 7px"));
        assert!(!badge.contains("999px"));
        assert!(!css.contains("border-radius: 999px"));
    }

    #[test]
    fn square_avatar_pixbuf_crops_and_rejects_unreadable_files() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-greeter-avatar-test-{}-{unique}.png",
            std::process::id()
        ));
        let pixbuf =
            gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 80, 40)
                .expect("source pixbuf");
        pixbuf.fill(0x336699ff);
        pixbuf.savev(&path, "png", &[]).expect("save png");
        let scaled = load_square_avatar_pixbuf(&path, 64).expect("scaled avatar");
        assert_eq!((scaled.width(), scaled.height()), (128, 128));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            assert!(load_square_avatar_pixbuf(&path, 64).is_none());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let _ = std::fs::remove_file(&path);
        assert!(load_square_avatar_pixbuf(Path::new("/nonexistent-avatar.png"), 64).is_none());
    }

    fn widget_has_class(widget: &gtk::Widget, class: &str) -> bool {
        if widget.has_css_class(class) {
            return true;
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if widget_has_class(&current, class) {
                return true;
            }
            child = current.next_sibling();
        }
        false
    }

    fn widget_has_drawing_area(widget: &gtk::Widget) -> bool {
        if widget.is::<DrawingArea>() {
            return true;
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if widget_has_drawing_area(&current) {
                return true;
            }
            child = current.next_sibling();
        }
        false
    }

    #[gtk::test]
    fn image_avatar_renders_squircle_frame_and_falls_back_to_initials() {
        if gdk::Display::default().is_none() {
            return;
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-greeter-widget-avatar-{}-{unique}.png",
            std::process::id()
        ));
        let pixbuf =
            gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 32, 32)
                .expect("pixbuf");
        pixbuf.fill(0xcc5533ff);
        pixbuf.savev(&path, "png", &[]).expect("save png");

        let image = build_avatar_widget(
            Some(&path),
            "AE",
            64,
            "delima-greeter-avatar",
            "delima-greeter-avatar-frame",
        );
        assert!(image.has_css_class("delima-greeter-avatar"));
        assert!(image.has_css_class("delima-greeter-avatar-frame"));
        assert_eq!(image.overflow(), gtk::Overflow::Hidden);
        let badge = build_avatar_widget(
            Some(&path),
            "AE",
            28,
            "delima-greeter-account-badge",
            "delima-greeter-account-badge-frame",
        );
        assert_eq!(badge.overflow(), gtk::Overflow::Hidden);
        assert!(
            widget_has_drawing_area(&image),
            "image avatar must paint through a clipped DrawingArea squircle"
        );
        assert!(
            widget_has_class(&image, "delima-greeter-avatar-frame"),
            "image avatar must use the clipped squircle frame"
        );
        assert!(
            !image.is::<Label>(),
            "image avatar must not be a plain initials label"
        );

        let fallback = build_avatar_widget(
            None,
            "AE",
            64,
            "delima-greeter-avatar",
            "delima-greeter-avatar-frame",
        );
        assert!(fallback.is::<Label>());
        assert!(fallback.has_css_class("delima-greeter-avatar"));

        let missing = build_avatar_widget(
            Some(Path::new("/nonexistent-avatar.png")),
            "BK",
            28,
            "delima-greeter-account-badge",
            "delima-greeter-account-badge-frame",
        );
        assert!(missing.is::<Label>());
        assert!(missing.has_css_class("delima-greeter-account-badge"));

        let _ = std::fs::remove_file(&path);
    }

    #[gtk::test]
    fn greeter_account_list_and_identity_use_home_photo_squircle() {
        if gdk::Display::default().is_none() {
            return;
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let home = std::env::temp_dir().join(format!(
            "delima-greeter-avatar-home-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let face = home.join(".face");
        let pixbuf =
            gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 24, 24)
                .expect("pixbuf");
        pixbuf.fill(0x229966ff);
        pixbuf.savev(&face, "png", &[]).expect("save face png");

        let username = format!("avatar-user-{}", std::process::id());
        let user = UserEntry {
            username: username.clone(),
            display_name: "Avatar User".to_string(),
            uid: 12345,
            home: home.display().to_string(),
            shell: "/bin/bash".to_string(),
        };
        let config = GreeterConfig::default();
        let (theme, appearance_path) = test_theme(&config, None);
        let app = test_app("io.delima.DelimaGreeterAvatarWidgetTest");
        let ui = build(
            &app,
            &theme,
            &config,
            test_sessions(),
            vec![user, test_user("bob", "Bob Example", 1001)],
            Box::new(MockGreetd::preview()),
            UiOptions {
                preview: true,
                layer_shell: false,
            },
        );
        assert!(widget_has_class(
            ui.avatar_slot.upcast_ref::<gtk::Widget>(),
            "delima-greeter-avatar-frame"
        ));
        let row = ui.account_list.row_at_index(0).expect("avatar user row");
        let row_widget: &gtk::Widget = row.upcast_ref();
        assert!(widget_has_class(
            row_widget,
            "delima-greeter-account-badge-frame"
        ));
        let bob_row = ui.account_list.row_at_index(1).expect("bob row");
        let bob_widget: &gtk::Widget = bob_row.upcast_ref();
        assert!(!widget_has_class(
            bob_widget,
            "delima-greeter-account-badge-frame"
        ));
        let other_row = ui.account_list.row_at_index(2).expect("other row");
        let other_widget: &gtk::Widget = other_row.upcast_ref();
        assert!(!widget_has_class(
            other_widget,
            "delima-greeter-account-badge-frame"
        ));
        ui.window.close();
        let _ = std::fs::remove_file(&appearance_path);
        let _ = std::fs::remove_dir_all(&home);
    }
}
