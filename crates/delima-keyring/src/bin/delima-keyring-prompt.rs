//! `delima-keyring-prompt` — native Tupai GTK4 unlock dialog.
//!
//! Spawned by `delima-keyringd` (`--prompt-cmd` / production default) whenever
//! `org.freedesktop.Secret.Prompt` triggers an interactive collection unlock or deferred
//! `CreateItem`. Metadata arrives through `DELIMA_KEYRING_PROMPT_*` environment variables
//! (or JSON on stdin as a fallback); the passphrase is read from a masked
//! [`PasswordEntry`], never logged, and written only to stdout for the daemon's pipe.
//!
//! A wrong passphrase (verified against `DELIMA_KEYRING_PROMPT_VAULT_DIR` when present)
//! shows an inline warning and keeps the dialog open for retry. Cancel/close exits
//! non-zero, which the daemon turns into `org.freedesktop.Secret.Prompt.Completed(true, [])`.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, Label, Orientation, PasswordEntry};
use tupai::{TupaiApplication, TupaiDialog, style};
use zeroize::Zeroizing;

use delima_keyring::vault::Vault;

const PROGRAM_NAME: &str = "delima-keyring-prompt";
const DIALOG_TITLE: &str = "Unlock Keyring";
const WRONG_PASSPHRASE: &str = "Incorrect passphrase. Please try again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptAction {
    Unlock,
    CreateItem,
}

impl PromptAction {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "" | "unlock" => Ok(Self::Unlock),
            "create-item" => Ok(Self::CreateItem),
            other => Err(format!("unknown prompt action '{other}'")),
        }
    }

    fn message(self, collection_label: &str) -> String {
        let label = if collection_label.trim().is_empty() {
            "keyring"
        } else {
            collection_label.trim()
        };
        match self {
            Self::Unlock => format!("Unlock the {label} keyring to continue."),
            Self::CreateItem => format!("Unlock the {label} keyring to save a new secret."),
        }
    }
}

#[derive(Clone, Debug)]
struct PromptMetadata {
    id: u64,
    action: PromptAction,
    collection: String,
    label: String,
    vault_dir: Option<PathBuf>,
}

impl Default for PromptMetadata {
    fn default() -> Self {
        Self {
            id: 0,
            action: PromptAction::Unlock,
            collection: String::new(),
            label: String::new(),
            vault_dir: None,
        }
    }
}

fn env_compat(name: &str, legacy: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var(legacy)
                .ok()
                .filter(|value| !value.is_empty())
        })
}

fn parse_metadata_json(raw: &str) -> Result<PromptMetadata, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| format!("invalid prompt metadata JSON: {error}"))?;
    let id = value.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    let action_raw = value
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("unlock");
    let action = PromptAction::parse(action_raw)?;
    let collection = value
        .get("collection")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let label = value
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let vault_dir = value
        .get("vault_dir")
        .and_then(|v| v.as_str())
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    Ok(PromptMetadata {
        id,
        action,
        collection,
        label,
        vault_dir,
    })
}

fn metadata_from_env() -> Result<Option<PromptMetadata>, String> {
    let action = env_compat(
        "DELIMA_KEYRING_PROMPT_ACTION",
        "CHERRY_KEYRING_PROMPT_ACTION",
    );
    let label = env_compat("DELIMA_KEYRING_PROMPT_LABEL", "CHERRY_KEYRING_PROMPT_LABEL");
    let collection = env_compat(
        "DELIMA_KEYRING_PROMPT_COLLECTION",
        "CHERRY_KEYRING_PROMPT_COLLECTION",
    );
    let id = env_compat("DELIMA_KEYRING_PROMPT_ID", "CHERRY_KEYRING_PROMPT_ID");
    if action.is_none() && label.is_none() && collection.is_none() && id.is_none() {
        return Ok(None);
    }
    let action = PromptAction::parse(action.as_deref().unwrap_or("unlock"))?;
    let id = id
        .as_deref()
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|error| format!("invalid prompt id: {error}"))?
        .unwrap_or(0);
    let vault_dir = env_compat(
        "DELIMA_KEYRING_PROMPT_VAULT_DIR",
        "CHERRY_KEYRING_PROMPT_VAULT_DIR",
    )
    .map(PathBuf::from);
    Ok(Some(PromptMetadata {
        id,
        action,
        collection: collection.unwrap_or_default(),
        label: label.unwrap_or_default(),
        vault_dir,
    }))
}

fn load_metadata() -> Result<PromptMetadata, String> {
    if let Some(metadata) = metadata_from_env()? {
        return Ok(metadata);
    }
    if !std::io::stdin().is_terminal() {
        let mut raw = String::new();
        std::io::stdin()
            .read_to_string(&mut raw)
            .map_err(|error| format!("cannot read prompt metadata from stdin: {error}"))?;
        if !raw.trim().is_empty() {
            return parse_metadata_json(&raw);
        }
    }
    Ok(PromptMetadata::default())
}

/// Verify a candidate passphrase when the vault is initialized. A pre-initialization
/// first-login vault accepts the passphrase without checking.
fn verify_candidate(dir: &Path, passphrase: &[u8]) -> Result<bool, String> {
    if !Vault::is_initialized(dir) {
        return Ok(true);
    }
    Vault::verify_passphrase(dir, passphrase).map_err(|error| error.to_string())
}

#[derive(Clone)]
struct PromptUi {
    inner: Rc<Inner>,
}

struct Inner {
    dialog: TupaiDialog,
    entry: PasswordEntry,
    error_label: Label,
    unlock_button: Button,
    cancel_button: Button,
    busy: Cell<bool>,
    done: Cell<bool>,
    exit_code: Rc<Cell<i32>>,
}

impl PromptUi {
    fn new(metadata: &PromptMetadata, exit_code: Rc<Cell<i32>>) -> Self {
        let _prompt_id = metadata.id;
        let dialog = TupaiDialog::new(None::<&gtk::Window>, DIALOG_TITLE, 440, 300);
        dialog.set_min_size(380, 250);
        dialog.window().set_modal(true);

        let body = GtkBox::new(Orientation::Vertical, 10);
        body.set_margin_top(14);
        body.set_margin_bottom(12);
        body.set_margin_start(14);
        body.set_margin_end(14);
        body.set_vexpand(true);

        let label_text = if metadata.label.trim().is_empty() {
            if metadata.collection.trim().is_empty() {
                "Keyring"
            } else {
                metadata.collection.trim()
            }
        } else {
            metadata.label.trim()
        };
        let collection_label = Label::new(Some(label_text));
        collection_label.set_wrap(true);
        collection_label.set_xalign(0.0);
        collection_label.set_halign(Align::Start);
        collection_label.add_css_class("tupai-heading");
        body.append(&collection_label);

        let message = Label::new(Some(&metadata.action.message(label_text)));
        message.set_wrap(true);
        message.set_xalign(0.0);
        message.set_halign(Align::Start);
        message.add_css_class("tupai-caption");
        body.append(&message);

        let error_label = Label::new(None);
        error_label.set_wrap(true);
        error_label.set_xalign(0.0);
        error_label.set_halign(Align::Start);
        error_label.add_css_class("tupai-inline-warning");
        error_label.set_visible(false);
        body.append(&error_label);

        let entry = PasswordEntry::new();
        // Always obscured, with no reveal peephole that could expose the passphrase.
        entry.set_show_peek_icon(false);
        entry.set_placeholder_text(Some("Passphrase"));
        entry.set_hexpand(true);
        body.append(&entry);

        dialog.content().append(&body);

        let cancel_button = Button::with_label("Cancel");
        let unlock_button = Button::with_label("Unlock");
        unlock_button.add_css_class(style::PRIMARY);
        unlock_button.set_receives_default(true);
        dialog.add_action(&cancel_button);
        dialog.add_action(&unlock_button);

        let ui = Self {
            inner: Rc::new(Inner {
                dialog,
                entry,
                error_label,
                unlock_button,
                cancel_button,
                busy: Cell::new(false),
                done: Cell::new(false),
                exit_code,
            }),
        };

        {
            let entry = ui.inner.entry.clone();
            let ui = ui.clone();
            let metadata = metadata.clone();
            entry.connect_activate(move |_| ui.submit_with_metadata(&metadata));
        }
        {
            let button = ui.inner.unlock_button.clone();
            let ui = ui.clone();
            let metadata = metadata.clone();
            button.connect_clicked(move |_| ui.submit_with_metadata(&metadata));
        }
        {
            let button = ui.inner.cancel_button.clone();
            let ui = ui.clone();
            button.connect_clicked(move |_| ui.cancel());
        }
        {
            let window = ui.inner.dialog.window().clone();
            let ui = ui.clone();
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            keys.connect_key_pressed(move |_, keyval, _, _| match keyval {
                gtk::gdk::Key::Escape => {
                    ui.cancel();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            });
            window.add_controller(keys);
        }
        {
            let window = ui.inner.dialog.window().clone();
            let ui = ui.clone();
            window.connect_close_request(move |_| {
                if ui.inner.done.get() {
                    glib::Propagation::Proceed
                } else {
                    ui.cancel();
                    glib::Propagation::Stop
                }
            });
        }
        ui
    }

    fn present(&self) {
        self.inner.dialog.present();
        self.inner.entry.grab_focus();
    }

    fn show_error(&self, message: &str) {
        if message.is_empty() {
            self.inner.error_label.set_text("");
            self.inner.error_label.set_visible(false);
        } else {
            self.inner.error_label.set_text(message);
            self.inner.error_label.set_visible(true);
        }
    }

    fn set_busy(&self, busy: bool) {
        self.inner.busy.set(busy);
        let editable = !busy && !self.inner.done.get();
        self.inner.entry.set_sensitive(editable);
        self.inner.unlock_button.set_sensitive(editable);
        self.inner.cancel_button.set_sensitive(!self.inner.done.get());
    }

    fn submit_with_metadata(&self, metadata: &PromptMetadata) {
        if self.inner.busy.get() || self.inner.done.get() {
            return;
        }
        let text = self.inner.entry.text();
        let passphrase = Zeroizing::new(text.as_bytes().to_vec());
        self.inner.entry.set_text("");
        if passphrase.is_empty() {
            self.show_error("Enter your passphrase.");
            return;
        }
        self.show_error("");
        self.set_busy(true);

        let Some(dir) = metadata.vault_dir.clone() else {
            self.finish_success(&passphrase);
            return;
        };
        if !Vault::is_initialized(&dir) {
            self.finish_success(&passphrase);
            return;
        }
        let ui = self.clone();
        let (tx, rx) = async_channel::bounded::<(Result<bool, String>, Zeroizing<Vec<u8>>)>(1);
        std::thread::spawn(move || {
            let result = verify_candidate(&dir, &passphrase);
            let _ = tx.send_blocking((result, passphrase));
        });
        glib::timeout_add_local(Duration::from_millis(20), move || {
            match rx.try_recv() {
                Ok((Ok(true), passphrase)) => {
                    ui.finish_success(&passphrase);
                    glib::ControlFlow::Break
                }
                Ok((Ok(false), passphrase)) => {
                    drop(passphrase);
                    ui.show_error(WRONG_PASSPHRASE);
                    ui.set_busy(false);
                    ui.inner.entry.grab_focus();
                    glib::ControlFlow::Break
                }
                Ok((Err(message), passphrase)) => {
                    drop(passphrase);
                    ui.show_error(&format!("Could not read the keyring: {message}"));
                    ui.set_busy(false);
                    ui.inner.entry.grab_focus();
                    glib::ControlFlow::Break
                }
                Err(async_channel::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(async_channel::TryRecvError::Closed) => {
                    ui.show_error("Could not check the passphrase.");
                    ui.set_busy(false);
                    ui.inner.entry.grab_focus();
                    glib::ControlFlow::Break
                }
            }
        });
    }

    fn finish_success(&self, passphrase: &[u8]) {
        if self.inner.done.replace(true) {
            return;
        }
        self.inner.exit_code.set(0);
        let mut stdout = std::io::stdout().lock();
        let written = stdout
            .write_all(passphrase)
            .and_then(|()| stdout.write_all(b"\n"))
            .and_then(|()| stdout.flush());
        if let Err(error) = written {
            eprintln!("{PROGRAM_NAME}: cannot write passphrase to daemon: {error}");
            self.inner.exit_code.set(1);
        }
        self.inner.dialog.close();
    }

    fn cancel(&self) {
        if self.inner.done.replace(true) {
            return;
        }
        self.inner.exit_code.set(1);
        self.inner.dialog.close();
    }
}

fn usage() -> String {
    format!(
        "{PROGRAM_NAME} — Tupai keyring unlock dialog\n\n\
         Reads DELIMA_KEYRING_PROMPT_ID/ACTION/COLLECTION/LABEL (and optional\n\
         DELIMA_KEYRING_PROMPT_VAULT_DIR) or JSON metadata on stdin, then writes the\n\
         passphrase to stdout. Exit status 0 = submitted, non-zero = cancelled.\n"
    )
}

fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }
    let metadata = match load_metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            eprintln!("{PROGRAM_NAME}: {error}");
            return glib::ExitCode::from(1);
        }
    };
    let exit_code = Rc::new(Cell::new(1));
    let app_id = format!("org.delima.KeyringPrompt.p{}", std::process::id());
    let app = TupaiApplication::new(&app_id);
    let application = app.application().clone();
    let activated = Rc::new(Cell::new(false));
    {
        let metadata = metadata.clone();
        let exit_code = Rc::clone(&exit_code);
        let activated = Rc::clone(&activated);
        app.connect_activate(move |_app, _theme| {
            if activated.replace(true) {
                return;
            }
            let ui = PromptUi::new(&metadata, Rc::clone(&exit_code));
            ui.present();
        });
    }
    let _exit = application.run_with_args(&[PROGRAM_NAME]);
    glib::ExitCode::from(exit_code.get().clamp(0, 255) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_json_and_action_messages() {
        let metadata = parse_metadata_json(
            r#"{"id":7,"action":"create-item","collection":"login","label":"Login","vault_dir":"/tmp/v"}"#,
        )
        .unwrap();
        assert_eq!(metadata.id, 7);
        assert_eq!(metadata.action, PromptAction::CreateItem);
        assert_eq!(metadata.collection, "login");
        assert_eq!(metadata.label, "Login");
        assert_eq!(metadata.vault_dir.as_deref(), Some(Path::new("/tmp/v")));
        assert!(
            PromptAction::CreateItem
                .message("Login")
                .contains("save a new secret")
        );
        assert!(PromptAction::Unlock.message("Login").contains("to continue"));
        assert!(parse_metadata_json(r#"{"action":"bogus"}"#).is_err());
    }

    #[test]
    fn vault_verification_detects_wrong_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let params = delima_keyring::crypto::KdfParams {
            m_cost: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        };
        Vault::create_with_params(&path, b"correct-horse", params).unwrap();
        assert!(verify_candidate(&path, b"correct-horse").unwrap());
        assert!(!verify_candidate(&path, b"wrong").unwrap());
    }

    #[gtk::test]
    fn wrong_passphrase_keeps_dialog_open_and_shows_inline_error() {
        let dir = tempfile::tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let params = delima_keyring::crypto::KdfParams {
            m_cost: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        };
        Vault::create_with_params(&vault_dir, b"right-pass", params).unwrap();
        let metadata = PromptMetadata {
            id: 2,
            action: PromptAction::Unlock,
            collection: "login".to_string(),
            label: "Login".to_string(),
            vault_dir: Some(vault_dir),
        };
        let exit_code = Rc::new(Cell::new(1));
        let ui = PromptUi::new(&metadata, Rc::clone(&exit_code));
        ui.inner.entry.set_text("wrong-pass");
        ui.submit_with_metadata(&metadata);
        assert!(ui.inner.busy.get());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ui.inner.error_label.get_visible() && std::time::Instant::now() < deadline {
            while glib::MainContext::default().iteration(false) {}
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ui.inner.error_label.get_visible(), "inline error must appear");
        assert_eq!(ui.inner.error_label.text().as_str(), WRONG_PASSPHRASE);
        assert!(!ui.inner.done.get(), "wrong passphrase must keep the dialog open");
        assert!(!ui.inner.busy.get());
        assert!(ui.inner.entry.is_sensitive(), "entry must allow retry");
        assert_eq!(ui.inner.entry.text().as_str(), "", "entry must be cleared");
        ui.cancel();
        assert_eq!(exit_code.get(), 1);
    }

    #[gtk::test]
    fn dialog_is_masked_and_cancel_sets_nonzero_exit() {
        let metadata = PromptMetadata {
            id: 1,
            action: PromptAction::Unlock,
            collection: "login".to_string(),
            label: "Login".to_string(),
            vault_dir: None,
        };
        let exit_code = Rc::new(Cell::new(1));
        let ui = PromptUi::new(&metadata, Rc::clone(&exit_code));
        assert_eq!(ui.inner.dialog.window().title().as_deref(), Some(DIALOG_TITLE));
        assert!(!ui.inner.entry.shows_peek_icon());
        assert!(!ui.inner.error_label.get_visible());
        assert_eq!(ui.inner.cancel_button.label().as_deref(), Some("Cancel"));
        assert_eq!(ui.inner.unlock_button.label().as_deref(), Some("Unlock"));
        ui.show_error(WRONG_PASSPHRASE);
        assert!(ui.inner.error_label.get_visible());
        ui.submit_with_metadata(&metadata);
        // Empty entry yields an inline prompt, not a closing dialog.
        assert!(ui.inner.error_label.get_visible());
        ui.cancel();
        assert_eq!(exit_code.get(), 1);
        assert!(ui.inner.done.get());
    }
}
