//! Tupai authentication dialog.
//!
//! `TupaiDialog` chrome (modal, Tupai theme, live `appearance.conf` updates via
//! the installed [`tupai::ThemeManager`]) with a PAM-dependent entry stack:
//! a masked [`PasswordEntry`] for `PAM_PROMPT_ECHO_OFF` and a plain [`Entry`]
//! for `PAM_PROMPT_ECHO_ON`.

use std::cell::Cell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DropDown, Entry, Expander, Label, Orientation, PasswordEntry,
    Stack,
};
use tupai::{TupaiDialog, dialog_caption as caption, style};

use crate::helper::SecretString;

/// Title shown in the dialog chrome.
pub const DIALOG_TITLE: &str = "Authentication Required";

/// One identity offered by polkit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdentityOption {
    /// Unix username passed to the helper.
    pub username: String,
    /// Human label shown in the selector.
    pub label: String,
}

/// Display data for one authentication request.
#[derive(Clone, Debug)]
pub struct DialogRequest {
    /// PolicyKit action id.
    pub action_id: String,
    /// Localized action message from polkitd.
    pub message: String,
    /// Icon name from polkitd.
    pub icon_name: String,
    /// Vendor details (internal `polkit.*` keys already filtered out).
    pub details: Vec<(String, String)>,
    /// Offered identities.
    pub identities: Vec<IdentityOption>,
    /// Initially selected identity index.
    pub initial_identity: usize,
}

/// Events the dialog reports to the agent.
pub enum DialogEvent {
    /// The user submitted a response (possibly empty) for the selected identity.
    Submit {
        identity: usize,
        secret: SecretString,
    },
    /// The user pressed Cancel, Escape, or closed the dialog.
    Cancel,
    /// The user picked a different identity.
    IdentityChanged(usize),
}

/// The live authentication dialog.
#[derive(Clone)]
pub struct AuthDialog {
    dialog: TupaiDialog,
    message_label: Label,
    prompt_label: Label,
    info_label: Label,
    error_label: Label,
    password_entry: PasswordEntry,
    text_entry: Entry,
    entry_stack: Stack,
    identity_dropdown: Option<DropDown>,
    authenticate_button: Button,
    cancel_button: Button,
    selected_identity: Rc<Cell<usize>>,
    identity_count: usize,
    updating_identity: Rc<Cell<bool>>,
    busy: Rc<Cell<bool>>,
    has_prompt: Rc<Cell<bool>>,
    prompt_echo_off: Rc<Cell<bool>>,
    closing: Rc<Cell<bool>>,
}

impl AuthDialog {
    /// Builds the dialog and wires its widgets to `on_event`.
    pub fn new(request: DialogRequest, on_event: impl Fn(DialogEvent) + 'static) -> Self {
        let on_event: Rc<dyn Fn(DialogEvent)> = Rc::new(on_event);
        let identity_count = request.identities.len();
        let initial = if identity_count == 0 {
            0
        } else {
            request.initial_identity.min(identity_count - 1)
        };

        let dialog = TupaiDialog::new(None::<&gtk::Window>, DIALOG_TITLE, 460, 310);
        dialog.set_min_size(400, 260);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 10);
        body.set_margin_top(14);
        body.set_margin_bottom(12);
        body.set_margin_start(14);
        body.set_margin_end(14);
        body.set_vexpand(true);

        let message_label = Label::new(Some(&request.message));
        message_label.set_wrap(true);
        message_label.set_xalign(0.0);
        message_label.set_halign(Align::Start);
        body.append(&message_label);

        let selected_identity = Rc::new(Cell::new(initial));
        let updating_identity = Rc::new(Cell::new(false));
        let closing = Rc::new(Cell::new(false));

        let identity_dropdown = if identity_count > 1 {
            let labels: Vec<&str> = request
                .identities
                .iter()
                .map(|identity| identity.label.as_str())
                .collect();
            let dropdown = DropDown::from_strings(&labels);
            dropdown.set_selected(initial as u32);
            dropdown.set_hexpand(true);
            {
                let selected_identity = Rc::clone(&selected_identity);
                let updating_identity = Rc::clone(&updating_identity);
                let closing = Rc::clone(&closing);
                let on_event = Rc::clone(&on_event);
                dropdown.connect_selected_notify(move |dropdown| {
                    if updating_identity.get() || closing.get() {
                        return;
                    }
                    let index = dropdown.selected() as usize;
                    if index < identity_count && selected_identity.get() != index {
                        selected_identity.set(index);
                        on_event(DialogEvent::IdentityChanged(index));
                    }
                });
            }
            body.append(&caption("Identity"));
            body.append(&dropdown);
            Some(dropdown)
        } else {
            if let Some(identity) = request.identities.first() {
                let label = caption(&format!("Signing in as {}", identity.label));
                body.append(&label);
            }
            None
        };

        if !request.action_id.is_empty() || !request.details.is_empty() {
            let expander = Expander::new(Some("Details"));
            expander.set_expanded(false);
            let details_box = GtkBox::new(Orientation::Vertical, 4);
            if !request.action_id.is_empty() {
                let row = Label::new(Some(&format!("Action: {}", request.action_id)));
                row.set_wrap(true);
                row.set_xalign(0.0);
                row.set_selectable(true);
                row.add_css_class("tupai-caption");
                details_box.append(&row);
            }
            for (key, value) in &request.details {
                let row = Label::new(Some(&format!("{key}: {value}")));
                row.set_wrap(true);
                row.set_xalign(0.0);
                row.set_selectable(true);
                row.add_css_class("tupai-caption");
                details_box.append(&row);
            }
            expander.set_child(Some(&details_box));
            body.append(&expander);
        }

        let info_label = Label::new(None);
        info_label.set_wrap(true);
        info_label.set_xalign(0.0);
        info_label.set_halign(Align::Start);
        info_label.add_css_class("tupai-caption");
        info_label.set_visible(false);
        body.append(&info_label);

        let error_label = Label::new(None);
        error_label.set_wrap(true);
        error_label.set_xalign(0.0);
        error_label.set_halign(Align::Start);
        error_label.add_css_class("tupai-inline-warning");
        error_label.set_visible(false);
        body.append(&error_label);

        let prompt_label = Label::new(Some("Waiting for authentication prompt…"));
        prompt_label.set_wrap(true);
        prompt_label.set_xalign(0.0);
        prompt_label.set_halign(Align::Start);
        body.append(&prompt_label);

        let password_entry = PasswordEntry::new();
        // PAM_PROMPT_ECHO_OFF: the response is always obscured and there is no
        // reveal peephole that could expose it on screen.
        password_entry.set_show_peek_icon(false);
        password_entry.set_placeholder_text(Some("Password"));
        password_entry.set_hexpand(true);

        let text_entry = Entry::new();
        text_entry.set_placeholder_text(Some("Response"));
        text_entry.set_hexpand(true);

        let entry_stack = Stack::new();
        entry_stack.add_named(&password_entry, Some("password"));
        entry_stack.add_named(&text_entry, Some("text"));
        entry_stack.set_visible_child_name("password");
        entry_stack.set_vexpand(false);
        body.append(&entry_stack);

        dialog.content().append(&body);

        let cancel_button = Button::with_label("Cancel");
        let authenticate_button = Button::with_label("Authenticate");
        authenticate_button.add_css_class(style::PRIMARY);
        dialog.add_action(&cancel_button);
        dialog.add_action(&authenticate_button);

        let busy = Rc::new(Cell::new(false));
        let has_prompt = Rc::new(Cell::new(false));
        let prompt_echo_off = Rc::new(Cell::new(true));

        // Submits the active entry. The entry text is copied once into a
        // SecretString buffer, then the widget text is cleared immediately.
        let submit: Rc<dyn Fn()> = {
            let password_entry = password_entry.clone();
            let text_entry = text_entry.clone();
            let authenticate_button = authenticate_button.clone();
            let identity_dropdown = identity_dropdown.clone();
            let selected_identity = Rc::clone(&selected_identity);
            let busy = Rc::clone(&busy);
            let has_prompt = Rc::clone(&has_prompt);
            let prompt_echo_off = Rc::clone(&prompt_echo_off);
            let closing = Rc::clone(&closing);
            let error_label = error_label.clone();
            let on_event = Rc::clone(&on_event);
            Rc::new(move || {
                if busy.get() || !has_prompt.get() || closing.get() {
                    return;
                }
                let bytes = if prompt_echo_off.get() {
                    let text = password_entry.text();
                    let bytes = text.as_bytes().to_vec();
                    password_entry.set_text("");
                    bytes
                } else {
                    let text = text_entry.text();
                    let bytes = text.as_bytes().to_vec();
                    text_entry.set_text("");
                    bytes
                };
                busy.set(true);
                password_entry.set_sensitive(false);
                text_entry.set_sensitive(false);
                authenticate_button.set_sensitive(false);
                if let Some(dropdown) = &identity_dropdown {
                    dropdown.set_sensitive(false);
                }
                error_label.set_text("");
                error_label.set_visible(false);
                on_event(DialogEvent::Submit {
                    identity: selected_identity.get(),
                    secret: SecretString::new(bytes),
                });
            })
        };

        {
            let submit = Rc::clone(&submit);
            password_entry.connect_activate(move |_| submit());
        }
        {
            let submit = Rc::clone(&submit);
            text_entry.connect_activate(move |_| submit());
        }
        {
            let submit = Rc::clone(&submit);
            authenticate_button.connect_clicked(move |_| submit());
        }
        {
            let on_event = Rc::clone(&on_event);
            let closing = Rc::clone(&closing);
            cancel_button.connect_clicked(move |_| {
                if !closing.get() {
                    on_event(DialogEvent::Cancel);
                }
            });
        }

        {
            let submit = Rc::clone(&submit);
            let on_event = Rc::clone(&on_event);
            let closing = Rc::clone(&closing);
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            keys.connect_key_pressed(move |_, keyval, _, _| {
                if closing.get() {
                    return gtk::glib::Propagation::Proceed;
                }
                match keyval {
                    gtk::gdk::Key::Escape => {
                        on_event(DialogEvent::Cancel);
                        gtk::glib::Propagation::Stop
                    }
                    gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter => {
                        submit();
                        gtk::glib::Propagation::Stop
                    }
                    _ => gtk::glib::Propagation::Proceed,
                }
            });
            dialog.window().add_controller(keys);
        }

        {
            let closing = Rc::clone(&closing);
            let on_event = Rc::clone(&on_event);
            dialog.window().connect_close_request(move |_| {
                if closing.get() {
                    gtk::glib::Propagation::Proceed
                } else {
                    on_event(DialogEvent::Cancel);
                    gtk::glib::Propagation::Stop
                }
            });
        }

        let this = Self {
            dialog,
            message_label,
            prompt_label,
            info_label,
            error_label,
            password_entry,
            text_entry,
            entry_stack,
            identity_dropdown,
            authenticate_button,
            cancel_button,
            selected_identity,
            identity_count,
            updating_identity,
            busy,
            has_prompt,
            prompt_echo_off,
            closing,
        };
        this.set_busy(false);
        this
    }

    /// The underlying window, for transient parenting or tests.
    #[must_use]
    pub fn window(&self) -> &gtk::Window {
        self.dialog.window()
    }

    /// Shows the dialog.
    pub fn present(&self) {
        self.dialog.present();
    }

    /// Programmatically closes the dialog without emitting a cancel event.
    pub fn close(&self) {
        if self.closing.replace(true) {
            return;
        }
        self.dialog.close();
    }

    /// Applies a PAM prompt, selecting the masked or plain entry as required.
    pub fn set_prompt(&self, echo: bool, text: &str) {
        if self.closing.get() {
            return;
        }
        self.prompt_echo_off.set(!echo);
        self.has_prompt.set(true);
        let prompt = if text.trim().is_empty() {
            if echo { "Response:" } else { "Password:" }
        } else {
            text.trim_end()
        };
        self.prompt_label.set_text(prompt);
        self.password_entry.set_text("");
        self.text_entry.set_text("");
        if echo {
            self.entry_stack.set_visible_child_name("text");
        } else {
            self.entry_stack.set_visible_child_name("password");
        }
        self.set_busy(false);
        if echo {
            self.text_entry.grab_focus();
        } else {
            self.password_entry.grab_focus();
        }
    }

    /// Enables or disables input while a response is being checked.
    pub fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        let editable = !busy && self.has_prompt.get();
        self.password_entry.set_sensitive(editable);
        self.text_entry.set_sensitive(editable);
        self.authenticate_button.set_sensitive(editable);
        if let Some(dropdown) = &self.identity_dropdown {
            dropdown.set_sensitive(!busy);
        }
    }

    /// Shows an inline error banner; empty text hides it.
    pub fn show_error(&self, text: &str) {
        if text.is_empty() {
            self.error_label.set_text("");
            self.error_label.set_visible(false);
        } else {
            self.error_label.set_text(text);
            self.error_label.set_visible(true);
        }
    }

    /// Shows informational text; empty text hides it.
    pub fn show_info(&self, text: &str) {
        if text.is_empty() {
            self.info_label.set_text("");
            self.info_label.set_visible(false);
        } else {
            self.info_label.set_text(text);
            self.info_label.set_visible(true);
        }
    }

    /// The action message currently shown.
    #[must_use]
    pub fn message_text(&self) -> gtk::glib::GString {
        self.message_label.text()
    }

    /// The Cancel button, for tests and keyboard-focus tooling.
    #[must_use]
    pub fn cancel_button(&self) -> &Button {
        &self.cancel_button
    }

    /// Index of the currently selected identity.
    #[must_use]
    pub fn selected_identity(&self) -> usize {
        self.selected_identity.get()
    }

    /// Selects an identity without emitting [`DialogEvent::IdentityChanged`].
    pub fn set_identity(&self, index: usize) {
        if index >= self.identity_count {
            return;
        }
        self.selected_identity.set(index);
        if let Some(dropdown) = &self.identity_dropdown {
            self.updating_identity.set(true);
            dropdown.set_selected(index as u32);
            self.updating_identity.set(false);
        }
    }

    /// Whether the dialog is currently showing a busy (submitted) state.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.busy.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn request(identities: &[(&str, &str)], initial: usize) -> DialogRequest {
        DialogRequest {
            action_id: "org.freedesktop.policykit.exec".to_string(),
            message: "Authentication is needed to run /usr/bin/pkexec as root".to_string(),
            icon_name: "dialog-password".to_string(),
            details: vec![("vendor".to_string(), "ACME Corp".to_string())],
            identities: identities
                .iter()
                .map(|(username, label)| IdentityOption {
                    username: (*username).to_string(),
                    label: (*label).to_string(),
                })
                .collect(),
            initial_identity: initial,
        }
    }

    #[gtk::test]
    fn smoke_dialog_renders_message_details_and_identity_selector() {
        let events: Rc<RefCell<Vec<DialogEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let dialog = AuthDialog::new(request(&[("alice", "Alice"), ("bob", "Bob")], 1), {
            let events = Rc::clone(&events);
            move |event| events.borrow_mut().push(event)
        });
        dialog.present();
        assert!(dialog.window().is_modal());
        assert_eq!(dialog.window().title().as_deref(), Some(DIALOG_TITLE));
        assert_eq!(
            dialog.message_text().as_str(),
            "Authentication is needed to run /usr/bin/pkexec as root"
        );
        assert!(dialog.identity_dropdown.is_some());
        assert_eq!(dialog.selected_identity(), 1);
        assert_eq!(dialog.cancel_button().label().as_deref(), Some("Cancel"));
        assert_eq!(
            dialog.authenticate_button.label().as_deref(),
            Some("Authenticate")
        );
        assert!(!dialog.authenticate_button.is_sensitive());
        assert!(!dialog.password_entry.is_sensitive());

        // Switching identity reports the new index once.
        dialog.identity_dropdown.as_ref().unwrap().set_selected(0);
        assert_eq!(dialog.selected_identity(), 0);
        let changed = events
            .borrow()
            .iter()
            .any(|event| matches!(event, DialogEvent::IdentityChanged(0)));
        assert!(changed, "identity change must be reported");
        dialog.close();
    }

    #[gtk::test]
    fn echo_off_uses_masked_password_entry_and_submits_and_clears() {
        let events: Rc<RefCell<Vec<DialogEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let dialog = AuthDialog::new(request(&[("alice", "Alice")], 0), {
            let events = Rc::clone(&events);
            move |event| events.borrow_mut().push(event)
        });
        assert!(
            dialog.identity_dropdown.is_none(),
            "single identity needs no selector"
        );
        dialog.set_prompt(false, "Password: ");
        assert_eq!(
            dialog.entry_stack.visible_child_name().as_deref(),
            Some("password")
        );
        assert!(!dialog.password_entry.shows_peek_icon());
        assert!(dialog.password_entry.is_sensitive());
        assert_eq!(dialog.prompt_label.text().as_str(), "Password:");

        dialog.password_entry.set_text("hunter2");
        dialog.password_entry.emit_activate();
        assert_eq!(dialog.password_entry.text().as_str(), "");
        assert!(dialog.is_busy());
        assert!(!dialog.authenticate_button.is_sensitive());
        let borrowed = events.borrow();
        match borrowed.as_slice() {
            [DialogEvent::Submit { identity, secret }] => {
                assert_eq!(*identity, 0);
                assert_eq!(secret.as_bytes(), b"hunter2");
            }
            _ => panic!("expected one Submit event"),
        }
        drop(borrowed);
        let mut borrowed = events.borrow_mut();
        if let Some(DialogEvent::Submit { secret, .. }) = borrowed.pop() {
            assert_eq!(secret.as_bytes(), b"hunter2");
        }
        // SecretString zeroizes on drop when the event is discarded.
        assert!(borrowed.is_empty());
    }

    #[gtk::test]
    fn echo_on_uses_plain_entry_and_error_banner_and_cancel() {
        let events: Rc<RefCell<Vec<DialogEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let dialog = AuthDialog::new(request(&[("alice", "Alice")], 0), {
            let events = Rc::clone(&events);
            move |event| events.borrow_mut().push(event)
        });
        dialog.set_prompt(true, "One-time code:");
        assert_eq!(
            dialog.entry_stack.visible_child_name().as_deref(),
            Some("text")
        );
        assert!(dialog.text_entry.is_sensitive());
        assert_eq!(dialog.prompt_label.text().as_str(), "One-time code:");

        dialog.show_error("Sorry, try again.");
        assert!(dialog.error_label.get_visible());
        assert_eq!(dialog.error_label.text().as_str(), "Sorry, try again.");
        dialog.show_info("Attempt 2 of 3");
        assert!(dialog.info_label.get_visible());
        assert_eq!(dialog.info_label.text().as_str(), "Attempt 2 of 3");

        dialog.text_entry.set_text("123456");
        dialog.text_entry.emit_activate();
        assert_eq!(dialog.text_entry.text().as_str(), "");
        assert!(!dialog.error_label.get_visible(), "error clears on submit");

        dialog.set_prompt(false, "Password:");
        // Prompt switch clears the other entry and re-enables input.
        assert_eq!(dialog.password_entry.text().as_str(), "");
        assert!(!dialog.is_busy());

        dialog.cancel_button().emit_clicked();
        let borrowed = events.borrow();
        assert!(matches!(borrowed.last(), Some(DialogEvent::Cancel)));
        drop(borrowed);
        dialog.close();
    }

    #[gtk::test]
    fn single_identity_and_empty_details_build_cleanly() {
        let mut req = request(&[("alice", "Alice")], 0);
        req.action_id.clear();
        req.details.clear();
        let dialog = AuthDialog::new(req, |_| {});
        dialog.set_prompt(false, "");
        assert_eq!(dialog.prompt_label.text().as_str(), "Password:");
        assert!(dialog.identity_dropdown.is_none());
        dialog.set_prompt(true, "");
        assert_eq!(dialog.prompt_label.text().as_str(), "Response:");
        dialog.close();
    }
}
