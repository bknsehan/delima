//! Compact session action pill inside the `Super` overview.
//!
//! Settings / Lock / Log Out / Suspend / Restart / Power Off. Destructive
//! actions keep a confirmation popover; preview/mock runs never mutate the
//! host session.

use std::rc::Rc;

use delima_system::session_lock;
use delima_system::Command as SystemCommand;
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Image, Orientation};

use crate::shell_ui::{label, surface_popover};

/// One session/power action exposed by the Start Sheet footer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionAction {
    Lock,
    LogOut,
    Suspend,
    Restart,
    PowerOff,
}

impl SessionAction {
    /// Human-facing button and confirmation label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Lock => "Lock",
            Self::LogOut => "Log Out",
            Self::Suspend => "Suspend",
            Self::Restart => "Restart",
            Self::PowerOff => "Power Off",
        }
    }

    /// Destructive actions always require an explicit confirmation.
    #[must_use]
    pub fn is_destructive(self) -> bool {
        matches!(self, Self::LogOut | Self::Restart | Self::PowerOff)
    }
}

/// Direct host command for `action`.
///
/// Log Out uses `loginctl terminate-session` only as a fallback when the
/// compositor is unavailable, and only when the current session id is known.
#[must_use]
pub fn direct_command(action: SessionAction, session_id: Option<&str>) -> Option<SystemCommand> {
    match action {
        // Locking is owned by the compositor and an authorized
        // `ext-session-lock-v1` locker; `loginctl lock-session` is only an
        // advisory signal and must never be used as an unlock/lock shortcut.
        SessionAction::Lock => None,
        SessionAction::LogOut => session_id
            .map(str::trim)
            .filter(|session| !session.is_empty())
            .map(|session| SystemCommand::new("loginctl", ["terminate-session", session])),
        SessionAction::Suspend => Some(SystemCommand::new("systemctl", ["suspend"])),
        SessionAction::Restart => Some(SystemCommand::new("systemctl", ["reboot"])),
        SessionAction::PowerOff => Some(SystemCommand::new("systemctl", ["poweroff"])),
    }
}

/// Session pill: Settings + Lock / Log Out / Suspend / Restart / Power Off.
pub struct SessionBar {
    root: GtkBox,
}

impl SessionBar {
    /// Builds the pill; `on_settings` opens `delima-settings`, `on_action`
    /// performs a confirmed session action.
    pub fn new(
        on_settings: impl Fn() + 'static,
        on_action: impl Fn(SessionAction) + 'static,
    ) -> Self {
        let root = GtkBox::new(Orientation::Horizontal, 4);
        root.add_css_class("tupai-session-bar");
        root.set_halign(Align::Center);

        // Settings opens the real app instead of a preview confirmation.
        let settings = Button::new();
        settings.add_css_class("tupai-session-button");
        settings.add_css_class("tupai-session-neutral");
        settings.set_tooltip_text(Some("Settings"));
        settings.update_property(&[gtk::accessible::Property::Label("Settings")]);
        {
            let content = GtkBox::new(Orientation::Horizontal, 6);
            content.append(&Image::from_icon_name("preferences-system-symbolic"));
            content.append(&label("Settings", None));
            settings.set_child(Some(&content));
        }
        let on_settings = Rc::new(on_settings);
        {
            let callback = on_settings.clone();
            settings.connect_clicked(move |_| callback());
        }
        root.append(&settings);

        // A hairline separator between Settings and the session actions.
        let divider = GtkBox::new(Orientation::Vertical, 0);
        divider.add_css_class("tupai-session-divider");
        root.append(&divider);

        let on_action: Rc<dyn Fn(SessionAction)> = Rc::new(on_action);
        let lock_available = session_lock::locker_available();
        for (icon, action) in [
            ("system-lock-screen-symbolic", SessionAction::Lock),
            ("system-log-out-symbolic", SessionAction::LogOut),
            // `system-suspend-symbolic` is missing from Adwaita and rendered as
            // an empty placeholder box; the crescent moon exists and is crisp.
            ("weather-clear-night-symbolic", SessionAction::Suspend),
            ("system-reboot-symbolic", SessionAction::Restart),
            ("system-shutdown-symbolic", SessionAction::PowerOff),
        ] {
            let button = Button::new();
            button.add_css_class("tupai-session-button");
            button.add_css_class(if action == SessionAction::PowerOff {
                "tupai-session-danger"
            } else {
                "tupai-session-neutral"
            });
            button.set_tooltip_text(Some(action.label()));
            button.update_property(&[gtk::accessible::Property::Label(action.label())]);
            if action == SessionAction::Lock && !lock_available {
                // No production locker/PAM integration is shipped yet: do not
                // expose an incomplete Lock action as available.
                button.set_sensitive(false);
                button.set_tooltip_text(Some(
                    "Session lock unavailable: no locker is installed",
                ));
                button.update_property(&[gtk::accessible::Property::Label(
                    "Session lock unavailable",
                )]);
            }

            let img = Image::from_icon_name(icon);
            img.set_pixel_size(15);
            button.set_child(Some(&img));

            let on_action = on_action.clone();
            button.connect_clicked(move |button| {
                let confirm = delima_system::mock() || action.is_destructive();
                if confirm {
                    let callback = on_action.clone();
                    show_confirmation(button, action.label(), move || callback(action));
                } else {
                    on_action(action);
                }
            });
            root.append(&button);
        }

        Self { root }
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }
}

/// Confirmation popover; mock/preview mode reports instead of acting.
fn show_confirmation(anchor: &Button, action: &str, on_confirm: impl Fn() + 'static) {
    let popover = surface_popover("tupai-confirm");
    popover.set_parent(anchor);

    let content = GtkBox::new(Orientation::Vertical, 6);
    let title = label(&format!("{action}?"), Some("tupai-card-title"));
    let body = label(
        if delima_system::mock() {
            "Preview mode: this action is simulated and nothing will be closed."
        } else {
            "This will affect your current desktop session."
        },
        Some("tupai-caption"),
    );
    body.set_wrap(true);
    body.set_max_width_chars(28);

    let buttons = GtkBox::new(Orientation::Horizontal, 6);
    buttons.set_halign(Align::End);
    let cancel = Button::with_label("Cancel");
    cancel.add_css_class("tupai-flat");
    cancel.set_focusable(false);
    let confirm = Button::with_label(action);
    confirm.add_css_class("tupai-primary");
    confirm.set_focusable(false);
    buttons.append(&cancel);
    buttons.append(&confirm);

    content.append(&title);
    content.append(&body);
    content.append(&buttons);
    popover.set_child(Some(&content));

    {
        let popover = popover.clone();
        cancel.connect_clicked(move |_| popover.popdown());
    }
    {
        let popover = popover.clone();
        let action = action.to_string();
        let on_confirm = Rc::new(on_confirm);
        confirm.connect_clicked(move |_| {
            if delima_system::mock() {
                // Replace the content with a feedback line, then close shortly.
                let feedback = GtkBox::new(Orientation::Vertical, 4);
                feedback.set_margin_start(10);
                feedback.set_margin_end(10);
                feedback.set_margin_top(8);
                feedback.set_margin_bottom(8);
                feedback.append(&label(
                    &format!("{action} simulated."),
                    Some("tupai-card-title"),
                ));
                feedback.append(&label(
                    "No session change was made in preview mode.",
                    Some("tupai-caption"),
                ));
                popover.set_child(Some(&feedback));
                let popover_copy = popover.clone();
                gtk::glib::timeout_add_local_once(
                    std::time::Duration::from_millis(900),
                    move || {
                        popover_copy.popdown();
                    },
                );
                return;
            }
            on_confirm();
            popover.popdown();
        });
    }

    popover.popup();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_actions_require_confirmation() {
        assert!(SessionAction::LogOut.is_destructive());
        assert!(SessionAction::Restart.is_destructive());
        assert!(SessionAction::PowerOff.is_destructive());
        assert!(!SessionAction::Lock.is_destructive());
        assert!(!SessionAction::Suspend.is_destructive());
    }

    #[test]
    fn direct_commands_match_the_session_contract() {
        assert_eq!(
            direct_command(SessionAction::Lock, None),
            None,
            "lock is owned by the compositor and an authorized locker"
        );

        let suspend = direct_command(SessionAction::Suspend, None).expect("suspend command");
        assert_eq!(suspend.display(), "systemctl suspend");
        let restart = direct_command(SessionAction::Restart, None).expect("restart command");
        assert_eq!(restart.display(), "systemctl reboot");
        let power = direct_command(SessionAction::PowerOff, None).expect("poweroff command");
        assert_eq!(power.display(), "systemctl poweroff");

        // Log Out uses the compositor first; the fallback needs a session id.
        assert_eq!(direct_command(SessionAction::LogOut, None), None);
        assert_eq!(direct_command(SessionAction::LogOut, Some("  ")), None);
        let logout = direct_command(SessionAction::LogOut, Some("7")).expect("logout fallback");
        assert_eq!(logout.display(), "loginctl terminate-session 7");
    }
}
