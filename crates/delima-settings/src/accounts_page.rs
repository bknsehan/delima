//! Accounts page: local accounts plus profile and administrator management.
//!
//! Discovery and mutation logic lives in [`delima_settings::accounts`]. The
//! page renders the current account and other human accounts, including
//! squircle avatars or initials and account type. Profile photo, display name,
//! account creation and account type changes go through AccountsService and
//! `delima-polkit-agent`; mocked runs render fixture data and never mutate the
//! host.

use std::cell::Cell;
use std::f64::consts::FRAC_PI_2;
use std::path::Path;
use std::rc::Rc;

use delima_settings::accounts::{
    Account, AccountOpError, AccountType, AccountsSnapshot, AccountsSource, create_account,
    fixture_snapshot, load_accounts, remove_current_avatar, set_account_type, set_display_name,
    update_current_avatar, validate_display_name, validate_username,
};
use gtk::gdk::prelude::GdkCairoContextExt;
use gtk::gdk_pixbuf::{InterpType, Pixbuf};
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, DrawingArea, DropDown, Entry, Label, Orientation,
    PasswordEntry,
};
use tupai::{
    TupaiDialog, TupaiFileFilter, TupaiFilePicker, TupaiFilePickerMode, style,
};

use crate::ui::{card, heading, label, padded};

/// Stylesheet scoped under `.delima-account-*` classes, using Tupai tokens.
const ACCOUNTS_CSS: &str = r#"
.delima-account-row {
  padding: 4px 0;
}

.delima-account-avatar-frame {
  border: 1px solid @cr_border;
  border-radius: 8px;
  background-color: @cr_accent_soft;
  padding: 0;
}

.delima-account-avatar {
  border-radius: 8px;
  border: 1px solid @cr_border;
  background-color: @cr_accent_soft;
  color: @cr_accent;
  font-weight: 700;
  padding: 0;
}

.delima-account-actions {
  margin-top: 2px;
}

.delima-account-status {
  padding: 8px 10px;
  border: 1px solid @cr_border;
  border-radius: 8px;
  background-color: @cr_surface;
  color: @cr_text;
}

.delima-account-status.delima-account-error {
  border-color: alpha(@cr_destructive, 0.6);
  background-color: alpha(@cr_destructive, 0.12);
  color: @cr_destructive;
}

.delima-account-form-error {
  color: @cr_destructive;
}
"#;

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// Installs the Accounts page stylesheet on the active display once.
fn install_style() {
    STYLE_INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let provider = gtk::CssProvider::new();
        provider.load_from_string(ACCOUNTS_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            // Above Tupai's provider (USER + 10) so the avatar tokens resolve.
            gtk::STYLE_PROVIDER_PRIORITY_USER + 11,
        );
        installed.set(true);
    });
}

#[derive(Clone)]
enum ReloadMode {
    Live,
    Static(AccountsSnapshot),
}

/// Page-scoped callbacks hold weak widget handles, avoiding a widget/closure
/// reference cycle while still updating the live page.
#[derive(Clone)]
struct PageContext {
    body: gtk::glib::WeakRef<GtkBox>,
    status: gtk::glib::WeakRef<Label>,
    mode: Rc<ReloadMode>,
    read_only: bool,
}

impl PageContext {
    fn new(body: &GtkBox, status: &Label, mode: ReloadMode, read_only: bool) -> Self {
        let weak_body = gtk::glib::WeakRef::new();
        weak_body.set(Some(body));
        let weak_status = gtk::glib::WeakRef::new();
        weak_status.set(Some(status));
        Self {
            body: weak_body,
            status: weak_status,
            mode: Rc::new(mode),
            read_only,
        }
    }

    fn show_status(&self, text: &str, error: bool) {
        let Some(status) = self.status.upgrade() else {
            return;
        };
        status.set_label(text);
        status.set_visible(!text.is_empty());
        if error {
            status.add_css_class("delima-account-error");
        } else {
            status.remove_css_class("delima-account-error");
        }
    }

    fn refuse_if_read_only(&self) -> bool {
        if self.read_only {
            self.show_status(
                "Preview mode: account changes are disabled and nothing was modified.",
                false,
            );
            true
        } else {
            false
        }
    }

    fn reload(&self) {
        match &*self.mode {
            ReloadMode::Static(snapshot) => {
                if let Some(body) = self.body.upgrade() {
                    render_into(&body, snapshot, self);
                }
            }
            ReloadMode::Live => {
                let ctx = self.clone();
                gtk::glib::spawn_future_local(async move {
                    let snapshot = gtk::gio::spawn_blocking(load_accounts).await;
                    let Some(body) = ctx.body.upgrade() else {
                        return;
                    };
                    match snapshot {
                        Ok(snapshot) => render_into(&body, &snapshot, &ctx),
                        Err(_) => ctx.show_status("Account discovery failed unexpectedly.", true),
                    }
                });
            }
        }
    }

    fn run_task<F>(&self, progress: &str, task: F)
    where
        F: FnOnce() -> Result<String, AccountOpError> + Send + 'static,
    {
        if self.refuse_if_read_only() {
            return;
        }
        self.show_status(progress, false);
        let ctx = self.clone();
        gtk::glib::spawn_future_local(async move {
            let outcome = gtk::gio::spawn_blocking(task).await;
            match outcome {
                Ok(Ok(message)) => ctx.show_status(&message, false),
                Ok(Err(error)) => ctx.show_status(&error.message(), true),
                Err(_) => ctx.show_status("The account operation could not be started.", true),
            }
            ctx.reload();
        });
    }
}

fn status_label() -> Label {
    let status = label("", Some("delima-account-status"));
    status.set_visible(false);
    status
}

/// Builds the Accounts page, loading live account data off the GTK thread.
///
/// Mocked runs render static fixture data so tests and verification never
/// touch the host's AccountsService or account files.
pub(crate) fn build() -> GtkBox {
    if delima_system::mock() {
        return build_with_snapshot(&fixture_snapshot());
    }

    let page = padded();
    heading(
        &page,
        "Manage your local account, profile photo, display name and account types through \
         AccountsService; privileged changes ask for authorization through delima-polkit-agent.",
    );
    install_style();

    let status = status_label();
    page.append(&status);
    let body = GtkBox::new(Orientation::Vertical, 16);
    page.append(&body);
    body.append(&label("Loading accounts…", Some("tupai-caption")));

    let ctx = PageContext::new(&body, &status, ReloadMode::Live, false);
    ctx.reload();
    page
}

/// Builds the page from an already-loaded snapshot (tests and fixture runs).
pub(crate) fn build_with_snapshot(snapshot: &AccountsSnapshot) -> GtkBox {
    build_static(snapshot.clone())
}

/// Static/mock page: never calls AccountsService mutations.
fn build_static(snapshot: AccountsSnapshot) -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Local human accounts from AccountsService, with a read-only /etc/passwd fallback when \
         the service is unavailable. Profile and administrator changes require AccountsService \
         authorization through delima-polkit-agent.",
    );
    install_style();

    let status = status_label();
    page.append(&status);
    let body = GtkBox::new(Orientation::Vertical, 16);
    page.append(&body);

    let ctx = PageContext::new(
        &body,
        &status,
        ReloadMode::Static(snapshot.clone()),
        true,
    );
    render_into(&body, &snapshot, &ctx);
    page
}

/// Replaces the page body with cards for `snapshot`.
fn render_into(container: &GtkBox, snapshot: &AccountsSnapshot, ctx: &PageContext) {
    clear(container);
    container.append(backend_card(snapshot).widget());
    container.append(current_card(snapshot, ctx).widget());
    container.append(other_accounts_card(snapshot, ctx).widget());
    container.append(management_card(ctx).widget());
}

/// Backend/source card, including every explicit notice.
fn backend_card(snapshot: &AccountsSnapshot) -> tupai::TupaiCard {
    let card = card("Accounts Backend", None);
    let source = match snapshot.source {
        AccountsSource::AccountsService => {
            "Read from AccountsService (org.freedesktop.Accounts) over the system bus."
        }
        AccountsSource::LocalFallback => {
            "Showing local human accounts from /etc/passwd; AccountsService was not used for this list."
        }
        AccountsSource::Fixture => {
            "Mocked run: showing sample accounts without reading the host account database."
        }
    };
    card.add(&label(source, Some("tupai-caption")));
    for notice in &snapshot.notices {
        card.add(&label(&notice.message(), Some("tupai-caption")));
    }
    card
}

/// Current login account card.
fn current_card(snapshot: &AccountsSnapshot, ctx: &PageContext) -> tupai::TupaiCard {
    let card = card(
        "Current Account",
        Some("The local account running this desktop session."),
    );
    match snapshot.current() {
        Some(account) => {
            card.add(&account_row(account, 56, ctx));
            let actions = GtkBox::new(Orientation::Horizontal, 8);
            actions.add_css_class("delima-account-actions");
            actions.set_halign(Align::Start);
            // Align the action buttons under the identity block, not under the
            // avatar, so they stay grouped with the profile controls.
            actions.set_margin_start(56 + 12);

            let change = Button::with_label("Change Photo…");
            change.add_css_class(style::SECONDARY);
            change.set_tooltip_text(Some("Pick a square PNG, JPEG or WebP profile photo"));
            {
                let ctx = ctx.clone();
                let username = account.username.clone();
                change.connect_clicked(move |button| {
                    if ctx.refuse_if_read_only() {
                        return;
                    }
                    let parent = button
                        .root()
                        .and_then(|root| root.downcast::<gtk::Window>().ok());
                    let picker =
                        TupaiFilePicker::new(parent.as_ref(), TupaiFilePickerMode::OpenFiles);
                    picker.set_title("Choose a profile photo");
                    picker.set_accept_label("Use Photo");
                    picker.set_filters(&[TupaiFileFilter {
                        label: "Images".to_string(),
                        patterns: ["*.png", "*.jpg", "*.jpeg", "*.webp"]
                            .into_iter()
                            .map(str::to_string)
                            .collect(),
                    }]);
                    let home = gtk::glib::home_dir();
                    if home.is_dir() {
                        picker.set_initial_folder(&home);
                    }
                    let ctx = ctx.clone();
                    let username = username.clone();
                    picker.connect_accept(move |paths| {
                        let Some(path) = paths.into_iter().next() else {
                            return;
                        };
                        let username = username.clone();
                        ctx.run_task("Updating profile photo…", move || {
                            let update = update_current_avatar(&path, &username)?;
                            Ok(update
                                .notice
                                .unwrap_or_else(|| "Profile photo updated.".to_string()))
                        });
                    });
                    picker.present();
                });
            }
            actions.append(&change);

            let remove = Button::with_label("Remove Photo");
            remove.add_css_class(style::SECONDARY);
            remove.set_sensitive(account.avatar_path.is_some());
            remove.set_tooltip_text(Some("Remove the current profile photo"));
            {
                let ctx = ctx.clone();
                let username = account.username.clone();
                remove.connect_clicked(move |_| {
                    let username = username.clone();
                    ctx.run_task("Removing profile photo…", move || {
                        let update = remove_current_avatar(&username)?;
                        Ok(update
                            .notice
                            .unwrap_or_else(|| "Profile photo removed.".to_string()))
                    });
                });
            }
            actions.append(&remove);

            let edit = Button::with_label("Edit Name…");
            edit.add_css_class(style::SECONDARY);
            edit.set_tooltip_text(Some("Change the current account's display name"));
            {
                let ctx = ctx.clone();
                let username = account.username.clone();
                let display_name = account.display_name.clone();
                edit.connect_clicked(move |button| {
                    open_edit_name_dialog(button, &username, &display_name, &ctx);
                });
            }
            actions.append(&edit);
            card.add(&actions);
        }
        None => card.add(&label(
            "The current login account could not be determined.",
            Some("tupai-caption"),
        )),
    }
    card
}

/// Other human accounts card.
fn other_accounts_card(snapshot: &AccountsSnapshot, ctx: &PageContext) -> tupai::TupaiCard {
    let card = card(
        "Other Accounts",
        Some("Human accounts on this machine. System and service accounts are hidden."),
    );
    let others: Vec<&Account> = snapshot.others().collect();
    if others.is_empty() {
        card.add(&label(
            "No other human accounts were reported.",
            Some("tupai-caption"),
        ));
    } else {
        for account in others {
            card.add(&account_row(account, 40, ctx));
        }
    }
    card
}

/// Account management card: create accounts through AccountsService.
fn management_card(ctx: &PageContext) -> tupai::TupaiCard {
    let card = card(
        "Account Management",
        Some(
            "Create local accounts and change account types through AccountsService. \
             Administrator changes ask for authorization through delima-polkit-agent.",
        ),
    );
    let actions = GtkBox::new(Orientation::Horizontal, 8);
    actions.set_halign(Align::Start);
    let create = Button::with_label("Create Account…");
    create.add_css_class(style::PRIMARY);
    create.set_tooltip_text(Some("Create a local account with a standard or administrator role"));
    {
        let ctx = ctx.clone();
        create.connect_clicked(move |button| open_create_dialog(button, &ctx));
    }
    actions.append(&create);
    card.add(&actions);
    card.add(&label(
        "Profile photo and display name changes apply to the current account. Passwords set now \
         are hashed locally with openssl and only the hash is sent to AccountsService; the \
         plaintext never leaves the PasswordEntry.",
        Some("tupai-caption"),
    ));
    card
}

/// One account row: avatar or initials, display name, username, type and the
/// Standard/Administrator selector.
fn account_row(account: &Account, avatar_size: i32, ctx: &PageContext) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 12);
    row.add_css_class("delima-account-row");
    row.set_halign(Align::Fill);
    row.append(&avatar_widget(account, avatar_size));

    let text = GtkBox::new(Orientation::Vertical, 2);
    text.set_hexpand(true);
    let display_name = label(&account.display_name, Some("tupai-card-title"));
    display_name.set_wrap(false);
    text.append(&display_name);
    text.append(&label(
        &format!("@{}", account.username),
        Some("tupai-caption"),
    ));
    if let Some(account_type) = account.account_type_label() {
        text.append(&label(
            &format!("Account type: {account_type}"),
            Some("tupai-caption"),
        ));
    }
    if account.is_current {
        text.append(&label("Current account", Some("tupai-caption")));
    }
    row.append(&text);

    let current_index = account.account_type.as_ref().and_then(|account_type| {
        match account_type {
            AccountType::Standard => Some(0),
            AccountType::Administrator => Some(1),
            AccountType::Other(_) => None,
        }
    });
    let selector = DropDown::from_strings(&["Standard", "Administrator"]);
    selector.set_valign(Align::Center);
    selector.set_tooltip_text(Some("Account type (requires administrator authorization)"));
    selector.update_property(&[gtk::accessible::Property::Label(&format!(
        "Account type for {}",
        account.display_name
    ))]);
    if let Some(index) = current_index {
        selector.set_selected(index);
    } else {
        selector.set_sensitive(false);
    }
    {
        let ctx = ctx.clone();
        let username = account.username.clone();
        selector.connect_selected_notify(move |dropdown| {
            let selected = dropdown.selected();
            if Some(selected) == current_index {
                return;
            }
            let account_type = if selected == 1 {
                AccountType::Administrator
            } else {
                AccountType::Standard
            };
            let username = username.clone();
            ctx.run_task("Updating account type…", move || {
                set_account_type(&username, account_type)?;
                Ok("Account type updated.".to_string())
            });
        });
    }
    row.append(&selector);
    row
}

/// Avatar image in a rounded-square frame, else a squircle initials badge.
fn avatar_widget(account: &Account, size: i32) -> gtk::Widget {
    if let Some(path) = account.avatar_path.as_deref()
        && !path.as_os_str().is_empty()
        && Path::new(path).is_file()
        && let Ok(pixbuf) = Pixbuf::from_file(path)
    {
        return squircle_avatar(&pixbuf, size);
    }
    let badge = Label::new(Some(&account.initials()));
    badge.add_css_class("delima-account-avatar");
    badge.set_size_request(size, size);
    badge.set_hexpand(false);
    badge.set_halign(Align::Start);
    badge.set_valign(Align::Center);
    badge.set_xalign(0.5);
    badge.set_yalign(0.5);
    badge.upcast()
}

fn squircle_avatar(pixbuf: &Pixbuf, size: i32) -> gtk::Widget {
    let side = pixbuf.width().min(pixbuf.height()).max(1);
    let x = (pixbuf.width() - side) / 2;
    let y = (pixbuf.height() - side) / 2;
    let square = pixbuf.new_subpixbuf(x, y, side, side);
    let scaled = square
        .scale_simple(size * 2, size * 2, InterpType::Bilinear)
        .unwrap_or(square);

    let frame = GtkBox::new(Orientation::Vertical, 0);
    frame.add_css_class("delima-account-avatar-frame");
    frame.set_size_request(size, size);
    frame.set_hexpand(false);
    frame.set_halign(Align::Start);
    frame.set_valign(Align::Center);
    frame.set_overflow(gtk::Overflow::Hidden);

    let area = DrawingArea::new();
    area.set_content_width((size - 2).max(8));
    area.set_content_height((size - 2).max(8));
    area.set_hexpand(false);
    area.set_vexpand(false);
    area.set_halign(Align::Center);
    area.set_valign(Align::Center);
    area.set_draw_func(move |_, cr, width, height| {
        let w = f64::from(width);
        let h = f64::from(height);
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let radius = (w.min(h) * 0.30).clamp(6.0, 8.0);
        rounded_rect_path(cr, 0.0, 0.0, w, h, radius);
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
    frame.upcast()
}

fn rounded_rect_path(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, FRAC_PI_2, std::f64::consts::PI);
    cr.arc(x + r, y + r, r, std::f64::consts::PI, 3.0 * FRAC_PI_2);
    cr.close_path();
}

fn form_error(label: &Label, message: &str) {
    label.set_label(message);
    label.set_visible(true);
}

fn open_edit_name_dialog(
    anchor: &Button,
    username: &str,
    current_name: &str,
    ctx: &PageContext,
) {
    if ctx.refuse_if_read_only() {
        return;
    }
    let parent = anchor
        .root()
        .and_then(|root| root.downcast::<gtk::Window>().ok());
    let dialog = TupaiDialog::new(parent.as_ref(), "Edit Display Name", 430, 210);
    let body = GtkBox::new(Orientation::Vertical, 10);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);
    body.append(&label(
        "Sets the account's RealName through AccountsService. Authorization is requested \
         through delima-polkit-agent.",
        Some("tupai-caption"),
    ));
    let entry = Entry::new();
    entry.set_text(current_name);
    entry.set_activates_default(true);
    entry.update_property(&[gtk::accessible::Property::Label("Display name")]);
    body.append(&entry);
    let error = label("", Some("delima-account-form-error"));
    error.set_visible(false);
    body.append(&error);
    dialog.content().append(&body);

    let cancel = Button::with_label("Cancel");
    cancel.add_css_class(style::SECONDARY);
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }
    let save = Button::with_label("Save");
    save.add_css_class(style::PRIMARY);
    dialog.add_action(&cancel);
    dialog.add_action(&save);
    {
        let dialog = dialog.clone();
        let ctx = ctx.clone();
        let username = username.to_string();
        let entry = entry.clone();
        let error = error.clone();
        save.connect_clicked(move |_| {
            let display_name = entry.text().to_string();
            let display_name = match validate_display_name(&display_name) {
                Ok(name) => name,
                Err(message) => {
                    form_error(&error, &message);
                    return;
                }
            };
            error.set_visible(false);
            dialog.close();
            let username = username.clone();
            ctx.run_task("Updating display name…", move || {
                set_display_name(&username, &display_name)?;
                Ok("Display name updated.".to_string())
            });
        });
    }
    {
        let save = save.clone();
        entry.connect_activate(move |_| save.emit_clicked());
    }
    dialog.present();
    entry.grab_focus();
}

fn open_create_dialog(anchor: &Button, ctx: &PageContext) {
    if ctx.refuse_if_read_only() {
        return;
    }
    let parent = anchor
        .root()
        .and_then(|root| root.downcast::<gtk::Window>().ok());
    let dialog = TupaiDialog::new(parent.as_ref(), "Create Account", 470, 450);
    let body = GtkBox::new(Orientation::Vertical, 10);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);
    body.append(&label(
        "Create a local account through AccountsService. Administrator changes prompt for \
         authorization through delima-polkit-agent.",
        Some("tupai-caption"),
    ));

    body.append(&label("Username", Some("tupai-caption")));
    let username_entry = Entry::new();
    username_entry.set_placeholder_text(Some("Username (e.g. alice)"));
    username_entry.update_property(&[gtk::accessible::Property::Label("Username")]);
    body.append(&username_entry);

    body.append(&label("Display name", Some("tupai-caption")));
    let name_entry = Entry::new();
    name_entry.set_placeholder_text(Some("Display name"));
    name_entry.update_property(&[gtk::accessible::Property::Label("Display name")]);
    body.append(&name_entry);

    body.append(&label("Account type", Some("tupai-caption")));
    let type_row = GtkBox::new(Orientation::Horizontal, 12);
    let standard = CheckButton::with_label("Standard");
    standard.set_active(true);
    let administrator = CheckButton::with_label("Administrator");
    administrator.set_group(Some(&standard));
    type_row.append(&standard);
    type_row.append(&administrator);
    body.append(&type_row);

    body.append(&label("Initial password", Some("tupai-caption")));
    let mode_row = GtkBox::new(Orientation::Horizontal, 12);
    let set_now = CheckButton::with_label("Set password now");
    set_now.set_active(true);
    let set_later = CheckButton::with_label("Set password at next login");
    set_later.set_group(Some(&set_now));
    mode_row.append(&set_now);
    mode_row.append(&set_later);
    body.append(&mode_row);

    let password_entry = PasswordEntry::new();
    password_entry.set_show_peek_icon(false);
    password_entry.set_placeholder_text(Some("New password"));
    password_entry.update_property(&[gtk::accessible::Property::Label("New password")]);
    {
        let password_entry = password_entry.clone();
        set_now.connect_toggled(move |checkbox| {
            password_entry.set_sensitive(checkbox.is_active());
            if !checkbox.is_active() {
                password_entry.set_text("");
            }
        });
    }
    body.append(&password_entry);

    let error = label("", Some("delima-account-form-error"));
    error.set_visible(false);
    body.append(&error);
    dialog.content().append(&body);

    let cancel = Button::with_label("Cancel");
    cancel.add_css_class(style::SECONDARY);
    {
        let dialog = dialog.clone();
        let password_entry = password_entry.clone();
        cancel.connect_clicked(move |_| {
            password_entry.set_text("");
            dialog.close();
        });
    }
    let create = Button::with_label("Create Account");
    create.add_css_class(style::PRIMARY);
    dialog.add_action(&cancel);
    dialog.add_action(&create);
    {
        let dialog = dialog.clone();
        let ctx = ctx.clone();
        let username_entry = username_entry.clone();
        let name_entry = name_entry.clone();
        let administrator = administrator.clone();
        let set_now = set_now.clone();
        let password_entry = password_entry.clone();
        let error = error.clone();
        create.connect_clicked(move |_| {
            let username = username_entry.text().trim().to_string();
            if let Err(message) = validate_username(&username) {
                form_error(&error, &message);
                return;
            }
            let display_name = name_entry.text().to_string();
            let display_name = match validate_display_name(&display_name) {
                Ok(name) => name,
                Err(message) => {
                    form_error(&error, &message);
                    return;
                }
            };
            let account_type = if administrator.is_active() {
                AccountType::Administrator
            } else {
                AccountType::Standard
            };
            let password_at_next_login = !set_now.is_active();
            let password = if password_at_next_login {
                None
            } else {
                let bytes = password_entry.text().as_bytes().to_vec();
                password_entry.set_text("");
                if bytes.is_empty() {
                    form_error(
                        &error,
                        "Enter a password or choose to set it at next login.",
                    );
                    return;
                }
                Some(bytes)
            };
            error.set_visible(false);
            dialog.close();
            let username_for_task = username.clone();
            ctx.run_task("Creating account…", move || {
                create_account(
                    &username_for_task,
                    &display_name,
                    account_type,
                    password,
                    password_at_next_login,
                )?;
                Ok(format!("Created account {username_for_task}."))
            });
        });
    }
    dialog.present();
    username_entry.grab_focus();
}

/// Removes every child from `container`.
fn clear(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use delima_settings::accounts::{AccountNotice, AccountType};

    fn collect_labels(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<Label>() {
            out.push(label.label().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_labels(&current, out);
            child = current.next_sibling();
        }
    }

    fn count_avatar_frames(widget: &gtk::Widget) -> usize {
        let mut count = usize::from(widget.has_css_class("delima-account-avatar-frame"));
        let mut child = widget.first_child();
        while let Some(current) = child {
            count += count_avatar_frames(&current);
            child = current.next_sibling();
        }
        count
    }

    #[gtk::test]
    fn stylesheet_parses_without_errors() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let provider = gtk::CssProvider::new();
        let errors: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&errors);
        provider.connect_parsing_error(move |_, _section, error| {
            sink.borrow_mut().push(error.to_string());
        });
        provider.load_from_string(ACCOUNTS_CSS);
        assert!(
            errors.borrow().is_empty(),
            "CSS parse errors: {:?}",
            errors.borrow()
        );
    }

    #[gtk::test]
    fn fixture_page_shows_two_human_accounts_and_filters_the_system_account() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let page = build_with_snapshot(&fixture_snapshot());
        let mut labels = Vec::new();
        collect_labels(page.upcast_ref(), &mut labels);

        assert!(labels.iter().any(|text| text == "Alice Example"));
        assert!(labels.iter().any(|text| text == "Bob Example"));
        assert!(labels.iter().any(|text| text == "@alice"));
        assert!(labels.iter().any(|text| text == "@bob"));
        assert!(labels.iter().any(|text| text == "AE"));
        assert!(labels.iter().any(|text| text == "BE"));
        assert!(
            labels
                .iter()
                .any(|text| text == "Account type: Administrator")
        );
        assert!(labels.iter().any(|text| text == "Account type: Standard"));
        assert!(labels.iter().any(|text| text == "Current account"));
        assert!(labels.iter().any(|text| text == "Change Photo…"));
        assert!(labels.iter().any(|text| text == "Edit Name…"));
        assert!(labels.iter().any(|text| text == "Create Account…"));
        assert!(
            labels
                .iter()
                .all(|text| !text.contains("Greeter Service") && text != "@greeter"),
            "system account leaked into the page: {labels:?}"
        );
    }

    #[gtk::test]
    fn permission_and_incomplete_list_notices_are_visible() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let snapshot = AccountsSnapshot {
            current_username: "alice".to_string(),
            accounts: vec![Account {
                username: "alice".to_string(),
                display_name: "Alice Example".to_string(),
                uid: Some(1000),
                account_type: None,
                avatar_path: None,
                is_current: true,
            }],
            source: AccountsSource::LocalFallback,
            notices: vec![
                AccountNotice::PermissionDenied,
                AccountNotice::IncompleteList,
            ],
        };
        let page = build_with_snapshot(&snapshot);
        let mut labels = Vec::new();
        collect_labels(page.upcast_ref(), &mut labels);
        assert!(
            labels
                .iter()
                .any(|text| text.contains("Permission denied while reading AccountsService")),
            "permission notice missing: {labels:?}"
        );
        assert!(
            labels
                .iter()
                .any(|text| text.contains("returned an incomplete user list")),
            "incomplete-list notice missing: {labels:?}"
        );
        assert!(labels.iter().any(|text| text == "Alice Example"));
    }

    #[gtk::test]
    fn missing_avatar_file_falls_back_to_initials() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let snapshot = AccountsSnapshot {
            current_username: "alice".to_string(),
            accounts: vec![Account {
                username: "alice".to_string(),
                display_name: "Alice Example".to_string(),
                uid: Some(1000),
                account_type: Some(AccountType::Administrator),
                avatar_path: Some(PathBuf::from(
                    "/tmp/delima-settings-account-avatar-does-not-exist.png",
                )),
                is_current: true,
            }],
            source: AccountsSource::Fixture,
            notices: Vec::new(),
        };
        let page = build_with_snapshot(&snapshot);
        let mut labels = Vec::new();
        collect_labels(page.upcast_ref(), &mut labels);
        assert!(labels.iter().any(|text| text == "AE"));
        assert_eq!(
            count_avatar_frames(page.upcast_ref()),
            0,
            "unreadable avatar must fall back to the initials badge"
        );
    }

    #[gtk::test]
    fn readable_avatar_uses_the_squircle_frame() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "delima-settings-page-avatar-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let avatar = base.join("avatar.png");
        let pixbuf = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 64, 64)
            .expect("avatar pixbuf");
        pixbuf.fill(0x336699ff);
        pixbuf.savev(&avatar, "png", &[]).expect("avatar png");

        let snapshot = AccountsSnapshot {
            current_username: "alice".to_string(),
            accounts: vec![Account {
                username: "alice".to_string(),
                display_name: "Alice Example".to_string(),
                uid: Some(1000),
                account_type: Some(AccountType::Administrator),
                avatar_path: Some(avatar),
                is_current: true,
            }],
            source: AccountsSource::Fixture,
            notices: Vec::new(),
        };
        let page = build_with_snapshot(&snapshot);
        assert_eq!(count_avatar_frames(page.upcast_ref()), 1);
        let _ = std::fs::remove_dir_all(&base);
    }
}
