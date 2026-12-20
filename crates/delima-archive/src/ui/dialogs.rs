//! Tupai-styled modal dialogs used by the Archive Manager window.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use tupai::{
    TupaiDialog, TupaiFilePicker, TupaiFilePickerMode, dialog_caption as caption, style,
};
use gtk::gio;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DropDown, Entry, Grid, Label, Orientation, PasswordEntry,
    PolicyType, ScrolledWindow, Separator,
};

use crate::backend::{ArchiveFormat, ArchiveStats, archive_output_path, format_size};

fn dialog_body(spacing: i32) -> GtkBox {
    let body = GtkBox::new(Orientation::Vertical, spacing);
    body.set_margin_top(14);
    body.set_margin_bottom(12);
    body.set_margin_start(14);
    body.set_margin_end(14);
    body
}

fn wrap_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_wrap(true);
    label.set_selectable(true);
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label
}

/// Shows a scrollable message dialog with a single Close action.
pub fn show_message(parent: &gtk::Window, title: &str, message: &str) {
    let dialog = TupaiDialog::new(Some(parent), title, 470, 250);
    dialog.set_min_size(380, 180);
    dialog.window().set_modal(true);

    let body = dialog_body(8);
    let text = wrap_label(message);
    let scroller = ScrolledWindow::new();
    scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroller.set_vexpand(true);
    scroller.set_child(Some(&text));
    body.append(&scroller);
    dialog.content().append(&body);

    let close = Button::with_label("Close");
    close.add_css_class(style::PRIMARY);
    let handle = dialog.clone();
    close.connect_clicked(move |_| handle.close());
    dialog.add_action(&close);
    dialog.present();
}

/// Shows the archive properties dialog with summary statistics.
pub fn show_archive_properties(
    parent: &gtk::Window,
    archive: &Path,
    format: ArchiveFormat,
    encrypted: bool,
    encrypted_entries: usize,
    stats: ArchiveStats,
) {
    let dialog = TupaiDialog::new(Some(parent), "Archive Properties", 500, 430);
    dialog.set_min_size(420, 330);
    dialog.window().set_modal(true);

    let body = dialog_body(10);
    body.set_vexpand(true);

    let grid = Grid::new();
    grid.set_column_spacing(18);
    grid.set_row_spacing(8);
    grid.set_hexpand(true);

    let add_row = |row: i32, name: &str, value: &str, selectable: bool| {
        let caption = Label::new(Some(name));
        caption.add_css_class("tupai-caption");
        caption.set_halign(Align::Start);
        caption.set_valign(Align::Start);
        let value = Label::new(Some(value));
        value.set_halign(Align::Start);
        value.set_xalign(0.0);
        value.set_hexpand(true);
        value.set_wrap(true);
        value.set_selectable(selectable);
        grid.attach(&caption, 0, row, 1, 1);
        grid.attach(&value, 1, row, 1, 1);
    };

    add_row(0, "Path", &archive.display().to_string(), true);
    add_row(1, "Format", format.label(), false);
    let encrypted_text = if encrypted {
        if encrypted_entries > 0 {
            format!(
                "Yes — {} encrypted item{}",
                encrypted_entries,
                if encrypted_entries == 1 { "" } else { "s" }
            )
        } else {
            "Yes".to_string()
        }
    } else {
        "No".to_string()
    };
    add_row(2, "Encrypted", &encrypted_text, false);

    let separator = Separator::new(Orientation::Horizontal);
    separator.set_margin_top(2);
    separator.set_margin_bottom(2);
    grid.attach(&separator, 0, 3, 2, 1);

    add_row(4, "Files", &stats.total_files.to_string(), false);
    add_row(5, "Folders", &stats.total_folders.to_string(), false);
    add_row(
        6,
        "Uncompressed size",
        &format_size(stats.uncompressed_bytes),
        false,
    );
    add_row(7, "Packed size", &format_size(stats.packed_bytes), false);
    add_row(
        8,
        "Compression ratio",
        &format!("{:.1}%", stats.compression_ratio_percent),
        false,
    );

    body.append(&grid);
    dialog.content().append(&body);

    let reveal = Button::with_label("Open Containing Folder");
    let archive_for_reveal = archive.to_path_buf();
    reveal.connect_clicked(move |_| open_containing_folder(&archive_for_reveal));

    let close = Button::with_label("Close");
    close.add_css_class(style::PRIMARY);
    let handle = dialog.clone();
    close.connect_clicked(move |_| handle.close());

    dialog.add_action(&reveal);
    dialog.add_action(&close);
    dialog.present();
}

/// Reveals `archive` in `delima-files --select`, falling back to `xdg-open`
/// on its parent directory when the file manager is unavailable.
fn open_containing_folder(archive: &Path) {
    let parent = archive
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let flags = gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE;
    let launcher = gio::SubprocessLauncher::new(flags);
    let argv = [
        OsStr::new("delima-files"),
        OsStr::new("--select"),
        archive.as_os_str(),
    ];
    match launcher.spawn(&argv) {
        Ok(process) => {
            process.wait_check_async(gio::Cancellable::NONE, move |result| {
                if result.is_err() {
                    spawn_xdg_open(&parent);
                }
            });
        }
        Err(_) => spawn_xdg_open(&parent),
    }
}

fn spawn_xdg_open(directory: &Path) {
    let flags = gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE;
    let launcher = gio::SubprocessLauncher::new(flags);
    let argv = [OsStr::new("xdg-open"), directory.as_os_str()];
    let _ = launcher.spawn(&argv);
}

/// Asks for confirmation before an action.
pub fn prompt_confirm(
    parent: &gtk::Window,
    title: &str,
    message: &str,
    confirm_label: &str,
    destructive: bool,
    on_confirm: impl Fn() + 'static,
) {
    let dialog = TupaiDialog::new(Some(parent), title, 440, 230);
    dialog.set_min_size(360, 170);
    dialog.window().set_modal(true);

    let body = dialog_body(8);
    let text = wrap_label(message);
    let scroller = ScrolledWindow::new();
    scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroller.set_vexpand(true);
    scroller.set_child(Some(&text));
    body.append(&scroller);
    dialog.content().append(&body);

    let cancel = Button::with_label("Cancel");
    let handle = dialog.clone();
    cancel.connect_clicked(move |_| handle.close());
    let confirm = Button::with_label(confirm_label);
    if destructive {
        confirm.add_css_class(style::DESTRUCTIVE);
    } else {
        confirm.add_css_class(style::PRIMARY);
    }
    let handle = dialog.clone();
    confirm.connect_clicked(move |_| {
        handle.close();
        on_confirm();
    });
    dialog.add_action(&cancel);
    dialog.add_action(&confirm);
    dialog.present();
}

/// Prompts for an archive password, calling `on_submit` with the entered text.
pub fn prompt_password(
    parent: &gtk::Window,
    title: &str,
    message: &str,
    on_submit: impl Fn(String) + 'static,
) {
    let dialog = TupaiDialog::new(Some(parent), title, 420, 215);
    dialog.set_min_size(360, 190);
    dialog.window().set_modal(true);

    let body = dialog_body(10);
    let text = wrap_label(message);
    body.append(&text);
    let entry = PasswordEntry::new();
    entry.set_show_peek_icon(true);
    entry.set_placeholder_text(Some("Archive password"));
    entry.set_hexpand(true);
    body.append(&entry);
    dialog.content().append(&body);

    let submit: Rc<dyn Fn(String)> = Rc::new(on_submit);
    let cancel = Button::with_label("Cancel");
    {
        let handle = dialog.clone();
        cancel.connect_clicked(move |_| handle.close());
    }
    let unlock = Button::with_label("Unlock");
    unlock.add_css_class(style::PRIMARY);
    {
        let handle = dialog.clone();
        let entry = entry.clone();
        let submit = Rc::clone(&submit);
        unlock.connect_clicked(move |_| {
            let password = entry.text().to_string();
            handle.close();
            submit(password);
        });
    }
    {
        let handle = dialog.clone();
        let activate_entry = entry.clone();
        let entry_for_activate = entry.clone();
        let submit = Rc::clone(&submit);
        activate_entry.connect_activate(move |_| {
            let password = entry_for_activate.text().to_string();
            handle.close();
            submit(password);
        });
    }
    dialog.add_action(&cancel);
    dialog.add_action(&unlock);
    dialog.present();
    entry.grab_focus();
}

/// Lets the user extract here or pick a destination folder.
pub fn prompt_extract(
    parent: &gtk::Window,
    extract_here_directory: PathBuf,
    summary: &str,
    on_destination: impl Fn(PathBuf) + 'static,
) {
    let dialog = TupaiDialog::new(Some(parent), "Extract", 470, 250);
    dialog.set_min_size(400, 180);
    dialog.window().set_modal(true);

    let body = dialog_body(8);
    body.append(&wrap_label(summary));
    let here = Label::new(Some(&format!(
        "Extract Here unpacks into:\n{}",
        extract_here_directory.display()
    )));
    here.set_wrap(true);
    here.set_halign(Align::Start);
    here.set_xalign(0.0);
    here.add_css_class("tupai-caption");
    body.append(&here);
    dialog.content().append(&body);

    let on_destination: Rc<dyn Fn(PathBuf)> = Rc::new(on_destination);
    let parent_window: gtk::Window = (*parent).clone();

    let cancel = Button::with_label("Cancel");
    {
        let handle = dialog.clone();
        cancel.connect_clicked(move |_| handle.close());
    }

    let here_button = Button::with_label("Extract Here");
    {
        let handle = dialog.clone();
        let directory = extract_here_directory.clone();
        let callback = Rc::clone(&on_destination);
        here_button.connect_clicked(move |_| {
            handle.close();
            callback(directory.clone());
        });
    }

    let choose_button = Button::with_label("Choose Folder…");
    choose_button.add_css_class(style::PRIMARY);
    {
        let handle = dialog.clone();
        let callback = Rc::clone(&on_destination);
        let initial = extract_here_directory.clone();
        let parent_window = parent_window.clone();
        choose_button.connect_clicked(move |_| {
            let picker =
                TupaiFilePicker::new(Some(&parent_window), TupaiFilePickerMode::OpenFolders);
            picker.set_title("Extract to Folder");
            picker.set_initial_folder(&initial);
            let handle = handle.clone();
            let callback = Rc::clone(&callback);
            picker.connect_accept(move |paths| {
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                handle.close();
                callback(path);
            });
            picker.present();
        });
    }

    dialog.add_action(&cancel);
    dialog.add_action(&here_button);
    dialog.add_action(&choose_button);
    dialog.present();
}

/// Values produced by the Create Archive dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateRequest {
    pub directory: PathBuf,
    pub name: String,
    pub format: ArchiveFormat,
    pub password: Option<String>,
    pub sources: Vec<PathBuf>,
}

/// Opens the Create Archive dialog, optionally prefilled with dropped paths.
pub fn prompt_create_archive(
    parent: &gtk::Window,
    initial_sources: Vec<PathBuf>,
    initial_directory: PathBuf,
    on_create: impl Fn(CreateRequest) + 'static,
) {
    let dialog = TupaiDialog::new(Some(parent), "Create Archive", 560, 560);
    dialog.set_min_size(460, 440);
    dialog.window().set_modal(true);
    let parent_window: gtk::Window = (*parent).clone();

    let body = dialog_body(8);
    body.set_vexpand(true);

    body.append(&caption("Archive name"));
    let name_entry = Entry::new();
    name_entry.set_text("archive");
    name_entry.set_placeholder_text(Some("archive"));
    name_entry.set_hexpand(true);
    body.append(&name_entry);

    body.append(&caption("Destination folder"));
    let folder_row = GtkBox::new(Orientation::Horizontal, 6);
    let folder_entry = Entry::new();
    folder_entry.set_text(&initial_directory.display().to_string());
    folder_entry.set_hexpand(true);
    let browse_button = Button::with_label("Browse…");
    folder_row.append(&folder_entry);
    folder_row.append(&browse_button);
    body.append(&folder_row);

    body.append(&caption("Format"));
    let format_labels: Vec<&str> = ArchiveFormat::CREATE_FORMATS
        .iter()
        .map(|format| format.label())
        .collect();
    let format_dropdown = DropDown::from_strings(&format_labels);
    format_dropdown.set_selected(0);
    body.append(&format_dropdown);

    body.append(&caption("Password (optional, ZIP and 7Z only)"));
    let password_entry = PasswordEntry::new();
    password_entry.set_show_peek_icon(true);
    password_entry.set_placeholder_text(Some("Leave empty for no password"));
    password_entry.set_hexpand(true);
    body.append(&password_entry);

    body.append(&caption("Files and folders"));
    let source_box = GtkBox::new(Orientation::Vertical, 4);
    let source_scroller = ScrolledWindow::new();
    source_scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    source_scroller.set_min_content_height(110);
    source_scroller.set_vexpand(true);
    source_scroller.set_child(Some(&source_box));
    body.append(&source_scroller);

    let source_buttons = GtkBox::new(Orientation::Horizontal, 6);
    let add_files = Button::with_label("Add Files…");
    let add_folder = Button::with_label("Add Folder…");
    let clear = Button::with_label("Clear");
    source_buttons.append(&add_files);
    source_buttons.append(&add_folder);
    source_buttons.append(&clear);
    body.append(&source_buttons);

    let preview = Label::new(None);
    preview.add_css_class("tupai-caption");
    preview.set_halign(Align::Start);
    preview.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    body.append(&preview);

    dialog.content().append(&body);

    let cancel = Button::with_label("Cancel");
    {
        let handle = dialog.clone();
        cancel.connect_clicked(move |_| handle.close());
    }
    let create = Button::with_label("Create Archive");
    create.add_css_class(style::PRIMARY);

    let sources: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(initial_sources));

    let selected_format = {
        let dropdown = format_dropdown.clone();
        move || {
            let max = (ArchiveFormat::CREATE_FORMATS.len() as u32).saturating_sub(1);
            let index = dropdown.selected().min(max) as usize;
            ArchiveFormat::CREATE_FORMATS[index]
        }
    };

    let update: Rc<dyn Fn()> = {
        let name_entry = name_entry.clone();
        let folder_entry = folder_entry.clone();
        let password_entry = password_entry.clone();
        let preview = preview.clone();
        let create = create.clone();
        let sources = Rc::clone(&sources);
        let format_dropdown = format_dropdown.clone();
        Rc::new(move || {
            let max = (ArchiveFormat::CREATE_FORMATS.len() as u32).saturating_sub(1);
            let index = format_dropdown.selected().min(max) as usize;
            let format = ArchiveFormat::CREATE_FORMATS[index];
            password_entry.set_sensitive(format.supports_password());
            let name = name_entry.text().to_string();
            let folder_text = folder_entry.text().to_string();
            let folder = PathBuf::from(folder_text.trim());
            let output = archive_output_path(&folder, &name, format);
            preview.set_text(&format!("Output: {}", output.display()));
            let enabled = !sources.borrow().is_empty() && !name.trim().is_empty();
            create.set_sensitive(enabled);
        })
    };

    let refresh_sources: Rc<dyn Fn()> = {
        let sources = Rc::clone(&sources);
        let source_box = source_box.clone();
        let update = Rc::clone(&update);
        Rc::new(move || {
            while let Some(child) = source_box.first_child() {
                source_box.remove(&child);
            }
            let entries = sources.borrow().clone();
            if entries.is_empty() {
                let empty = Label::new(Some("No files or folders selected yet."));
                empty.add_css_class("tupai-dim");
                empty.set_halign(Align::Start);
                source_box.append(&empty);
            } else {
                for path in entries {
                    let row = Label::new(Some(&path.display().to_string()));
                    row.set_halign(Align::Start);
                    row.set_xalign(0.0);
                    row.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                    row.set_tooltip_text(Some(&path.display().to_string()));
                    source_box.append(&row);
                }
            }
            update();
        })
    };

    {
        let update = Rc::clone(&update);
        name_entry.connect_changed(move |_| update());
    }
    {
        let update = Rc::clone(&update);
        folder_entry.connect_changed(move |_| update());
    }
    {
        let update = Rc::clone(&update);
        format_dropdown.connect_selected_notify(move |_| update());
    }
    {
        let folder_entry = folder_entry.clone();
        let parent_window = parent_window.clone();
        browse_button.connect_clicked(move |_| {
            let picker =
                TupaiFilePicker::new(Some(&parent_window), TupaiFilePickerMode::OpenFolders);
            picker.set_title("Choose Destination Folder");
            let initial = PathBuf::from(folder_entry.text().trim());
            if !initial.as_os_str().is_empty() {
                picker.set_initial_folder(&initial);
            }
            let folder_entry = folder_entry.clone();
            picker.connect_accept(move |paths| {
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                folder_entry.set_text(&path.display().to_string());
            });
            picker.present();
        });
    }
    {
        let sources = Rc::clone(&sources);
        let refresh_sources = Rc::clone(&refresh_sources);
        let parent_window = parent_window.clone();
        add_files.connect_clicked(move |_| {
            let picker =
                TupaiFilePicker::new(Some(&parent_window), TupaiFilePickerMode::OpenFiles);
            picker.set_title("Add Files");
            picker.set_select_multiple(true);
            let sources = Rc::clone(&sources);
            let refresh_sources = Rc::clone(&refresh_sources);
            picker.connect_accept(move |paths| {
                let mut added = false;
                for path in paths {
                    let mut list = sources.borrow_mut();
                    if !list.contains(&path) {
                        list.push(path);
                        added = true;
                    }
                }
                if added {
                    refresh_sources();
                }
            });
            picker.present();
        });
    }
    {
        let sources = Rc::clone(&sources);
        let refresh_sources = Rc::clone(&refresh_sources);
        let parent_window = parent_window.clone();
        add_folder.connect_clicked(move |_| {
            let picker =
                TupaiFilePicker::new(Some(&parent_window), TupaiFilePickerMode::OpenFolders);
            picker.set_title("Add Folder");
            let sources = Rc::clone(&sources);
            let refresh_sources = Rc::clone(&refresh_sources);
            picker.connect_accept(move |paths| {
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                let mut list = sources.borrow_mut();
                if !list.contains(&path) {
                    list.push(path);
                    drop(list);
                    refresh_sources();
                }
            });
            picker.present();
        });
    }
    {
        let sources = Rc::clone(&sources);
        let refresh_sources = Rc::clone(&refresh_sources);
        clear.connect_clicked(move |_| {
            sources.borrow_mut().clear();
            refresh_sources();
        });
    }
    {
        let handle = dialog.clone();
        let name_entry = name_entry.clone();
        let folder_entry = folder_entry.clone();
        let password_entry = password_entry.clone();
        let sources = Rc::clone(&sources);
        let selected_format = Rc::new(selected_format);
        create.connect_clicked(move |_| {
            let name = name_entry.text().trim().to_string();
            let sources_list = sources.borrow().clone();
            if name.is_empty() || sources_list.is_empty() {
                return;
            }
            let format = selected_format();
            let directory = PathBuf::from(folder_entry.text().trim());
            let directory = if directory.is_absolute() {
                directory
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&directory))
                    .unwrap_or(directory)
            };
            let password = if format.supports_password() {
                let value = password_entry.text().to_string();
                (!value.is_empty()).then_some(value)
            } else {
                None
            };
            on_create(CreateRequest {
                directory,
                name,
                format,
                password,
                sources: sources_list,
            });
            handle.close();
        });
    }

    dialog.add_action(&cancel);
    dialog.add_action(&create);
    refresh_sources();
    dialog.present();
    name_entry.grab_focus();
}
