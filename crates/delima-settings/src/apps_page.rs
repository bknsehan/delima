//! Default Apps page: pick the handlers for files, links, media and terminals.
//!
//! Selections update `delima/default-apps.conf`, `mimeapps.list` and
//! `xdg-terminals.list` atomically through [`delima_settings::DefaultApps`].

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use delima_settings::default_apps::{
    application_dirs_from_env, entries_by_id, scan_desktop_entries, terminal_entries,
};
use delima_settings::{
    Category, DELIMA_FILES_DESKTOP, DELIMA_TERMINAL_DESKTOP, DELIMA_VIEWER_DESKTOP, DefaultApps,
};
use gtk::gio;
use gtk::gio::prelude::AppInfoExt as _;
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, DropDown, StringList};
use tupai::style;

use crate::ui::{card, heading, label, padded, row};

#[derive(Clone, Debug)]
struct Handler {
    id: String,
    name: String,
}

#[derive(Clone)]
struct Control {
    dropdown: DropDown,
    handlers: Rc<Vec<Handler>>,
}

/// Builds the Default Apps page.
pub(crate) fn build() -> GtkBox {
    let page = padded();
    heading(
        &page,
        "Choose the default applications for files, links, media and terminals. Changes are \
         written atomically to mimeapps.list, delima-mimeapps.list, xdg-terminals.list and \
         delima/default-apps.conf.",
    );

    let apps = DefaultApps::from_env();
    let sync_gio = !delima_system::mock();
    let syncing = Rc::new(Cell::new(false));

    let mut cards: Vec<tupai::TupaiCard> = Vec::new();
    let mut file_manager: Option<Control> = None;
    let mut terminal: Option<Control> = None;
    let mut image_viewer: Option<Control> = None;

    for category in Category::ALL {
        let (category_card, control) = category_card(category, &apps, &syncing, sync_gio);
        match category {
            Category::FileManager => file_manager = control,
            Category::Terminal => terminal = control,
            Category::ImageViewer => image_viewer = control,
            _ => {}
        }
        cards.push(category_card);
    }

    page.append(
        quick_defaults_card(
            &apps,
            sync_gio,
            &syncing,
            file_manager.as_ref(),
            terminal.as_ref(),
            image_viewer.as_ref(),
        )
        .widget(),
    );
    for category_card in cards {
        page.append(category_card.widget());
    }
    page
}

fn quick_defaults_card(
    apps: &DefaultApps,
    sync_gio: bool,
    syncing: &Rc<Cell<bool>>,
    file_manager: Option<&Control>,
    terminal: Option<&Control>,
    image_viewer: Option<&Control>,
) -> tupai::TupaiCard {
    let card = card(
        "DELIMA Defaults",
        Some(
            "Set DELIMA Files as the folder handler for DELIMA sessions and, when installed, \
             DELIMA Terminal and DELIMA Image Viewer as defaults. Folder handling is scoped to \
             delima-mimeapps.list so other desktops keep their own file manager. Updates \
             delima-mimeapps.list, mimeapps.list, xdg-terminals.list and default-apps.conf.",
        ),
    );
    let actions = row(8);
    let button = Button::with_label("Use DELIMA Apps for Defaults");
    button.add_css_class(style::PRIMARY);
    actions.append(&button);
    card.add(&actions);

    let hint = label(
        &format!("Current config: {}", apps.paths().delima_conf().display()),
        Some("tupai-caption"),
    );
    card.add(&hint);

    let apps = apps.clone();
    let syncing = syncing.clone();
    let file_manager = file_manager.cloned();
    let terminal = terminal.cloned();
    let image_viewer = image_viewer.cloned();
    button.connect_clicked(move |_| {
        let mut applied: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut select_file_manager = false;
        let mut select_terminal = false;
        let mut select_viewer = false;

        match apps.apply(Category::FileManager, DELIMA_FILES_DESKTOP, sync_gio) {
            Ok(()) => {
                applied.push("file manager".to_string());
                select_file_manager = true;
            }
            Err(error) => errors.push(error),
        }

        let terminal_available = terminal.as_ref().is_some_and(|control| {
            control
                .handlers
                .iter()
                .any(|h| h.id == DELIMA_TERMINAL_DESKTOP)
        });
        if terminal_available {
            match apps.apply(Category::Terminal, DELIMA_TERMINAL_DESKTOP, sync_gio) {
                Ok(()) => {
                    applied.push("terminal".to_string());
                    select_terminal = true;
                }
                Err(error) => errors.push(error),
            }
        }

        let viewer_available = image_viewer.as_ref().is_some_and(|control| {
            control
                .handlers
                .iter()
                .any(|h| h.id == DELIMA_VIEWER_DESKTOP)
        });
        if viewer_available {
            match apps.apply(Category::ImageViewer, DELIMA_VIEWER_DESKTOP, sync_gio) {
                Ok(()) => {
                    applied.push("image viewer".to_string());
                    select_viewer = true;
                }
                Err(error) => errors.push(error),
            }
        }

        syncing.set(true);
        if select_file_manager
            && let Some(control) = file_manager.as_ref()
            && let Some(index) = control
                .handlers
                .iter()
                .position(|handler| handler.id == DELIMA_FILES_DESKTOP)
        {
            control
                .dropdown
                .set_selected(u32::try_from(index).unwrap_or(0));
        }
        if select_terminal
            && let Some(control) = terminal.as_ref()
            && let Some(index) = control
                .handlers
                .iter()
                .position(|handler| handler.id == DELIMA_TERMINAL_DESKTOP)
        {
            control
                .dropdown
                .set_selected(u32::try_from(index).unwrap_or(0));
        }
        if select_viewer
            && let Some(control) = image_viewer.as_ref()
            && let Some(index) = control
                .handlers
                .iter()
                .position(|handler| handler.id == DELIMA_VIEWER_DESKTOP)
        {
            control
                .dropdown
                .set_selected(u32::try_from(index).unwrap_or(0));
        }
        syncing.set(false);

        if errors.is_empty() {
            hint.set_label(&format!(
                "Saved DELIMA defaults ({}) in delima-mimeapps.list, mimeapps.list, \
                 xdg-terminals.list and default-apps.conf.",
                applied.join(" + ")
            ));
        } else {
            hint.set_label(&format!("Could not save defaults: {}", errors.join("; ")));
        }
    });
    card
}

fn category_card(
    category: Category,
    apps: &DefaultApps,
    syncing: &Rc<Cell<bool>>,
    sync_gio: bool,
) -> (tupai::TupaiCard, Option<Control>) {
    let mimes = category.mime_types();
    let subtitle = if mimes.is_empty() {
        "Stored in xdg-terminals.list and delima/default-apps.conf for xdg-terminal-exec and \
         DELIMA tools."
            .to_string()
    } else if category == Category::FileManager {
        "Updates delima-mimeapps.list and delima/default-apps.conf for inode/directory. \
         Other desktops keep their own file manager."
            .to_string()
    } else {
        format!(
            "Updates mimeapps.list and delima/default-apps.conf for {}.",
            mimes.join(", ")
        )
    };
    let card = card(category.title(), Some(&subtitle));

    let current = apps.current(category);
    let mut handlers = handlers_for(category);
    if let Some(current_id) = current.as_deref()
        && !current_id.is_empty()
        && !handlers.iter().any(|handler| handler.id == current_id)
    {
        handlers.insert(
            0,
            Handler {
                id: current_id.to_string(),
                name: "Configured".to_string(),
            },
        );
    }

    if handlers.is_empty() {
        let dropdown = DropDown::from_strings(&["No installed handlers found"]);
        dropdown.set_halign(Align::Start);
        dropdown.set_sensitive(false);
        card.add(&dropdown);
        card.add(&label(
            "Install a desktop application for this category, then reopen Settings.",
            Some("tupai-caption"),
        ));
        return (card, None);
    }

    let labels: Vec<String> = handlers
        .iter()
        .map(|handler| {
            if handler.name.is_empty() || handler.name == handler.id {
                handler.id.clone()
            } else {
                format!("{} ({})", handler.name, handler.id)
            }
        })
        .collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let dropdown = DropDown::new(Some(StringList::new(&label_refs)), gtk::Expression::NONE);
    dropdown.set_halign(Align::Start);
    dropdown.set_hexpand(true);

    let selected = current
        .as_deref()
        .and_then(|current| handlers.iter().position(|handler| handler.id == current))
        .unwrap_or(0);
    dropdown.set_selected(u32::try_from(selected).unwrap_or(0));
    card.add(&dropdown);

    let hint = label(
        &initial_status(category, &handlers[selected]),
        Some("tupai-caption"),
    );
    card.add(&hint);

    let handlers = Rc::new(handlers);
    let handlers_for_control = handlers.clone();
    let apps = apps.clone();
    let syncing = syncing.clone();
    dropdown.connect_selected_notify(move |dropdown| {
        if syncing.get() {
            return;
        }
        let index = usize::try_from(dropdown.selected()).ok();
        let Some(handler) = index.and_then(|index| handlers.get(index)) else {
            return;
        };
        match apps.apply(category, &handler.id, sync_gio) {
            Ok(()) => hint.set_label(&format!(
                "Saved {} default: {}.",
                category.title(),
                handler.id
            )),
            Err(error) => hint.set_label(&format!("Could not save default: {error}")),
        }
    });

    let control = Control {
        dropdown,
        handlers: handlers_for_control,
    };
    (card, Some(control))
}

fn initial_status(category: Category, handler: &Handler) -> String {
    let label = if handler.name.is_empty() || handler.name == handler.id {
        handler.id.as_str()
    } else {
        handler.name.as_str()
    };
    format!("Current {}: {} ({})", category.title(), label, handler.id)
}

fn handlers_for(category: Category) -> Vec<Handler> {
    if category == Category::Terminal {
        terminal_handlers()
    } else {
        mime_handlers(category)
    }
}

fn mime_handlers(category: Category) -> Vec<Handler> {
    let mut handlers: Vec<Handler> = Vec::new();
    for mime in category.mime_types() {
        for app in gio::AppInfo::all_for_type(mime) {
            let Some(id) = app.id() else {
                continue;
            };
            let id = id.to_string();
            if handlers.iter().any(|handler| handler.id == id) {
                continue;
            }
            let display = app.display_name().to_string();
            let name = if display.is_empty() {
                id.clone()
            } else {
                display
            };
            handlers.push(Handler { id, name });
        }
    }
    if let Some(preferred) = category.preferred_desktop()
        && let Some(index) = handlers.iter().position(|handler| handler.id == preferred)
    {
        let handler = handlers.remove(index);
        handlers.insert(0, handler);
    }
    handlers
}

fn terminal_handlers() -> Vec<Handler> {
    let dirs = application_dirs_from_env();
    let entries = scan_desktop_entries(&dirs);
    let by_id = entries_by_id(&entries);

    let mut handlers: Vec<Handler> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // Start from GIO's installed application list, then match each desktop
    // entry's Categories= for TerminalEmulator.
    for app in gio::AppInfo::all() {
        let Some(id) = app.id() else {
            continue;
        };
        let id = id.to_string();
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(entry) = by_id.get(&id) else {
            continue;
        };
        if !entry.is_terminal() {
            continue;
        }
        handlers.push(Handler {
            id,
            name: entry.name.clone(),
        });
    }

    // Include terminal entries the GIO menu list may omit (for example
    // NoDisplay entries that xdg-terminals.list still accepts).
    for entry in terminal_entries(&entries) {
        if seen.insert(entry.id.clone()) {
            handlers.push(Handler {
                id: entry.id,
                name: entry.name,
            });
        }
    }

    handlers.sort_by(|left, right| {
        let left_rank = left.id != DELIMA_TERMINAL_DESKTOP;
        let right_rank = right.id != DELIMA_TERMINAL_DESKTOP;
        left_rank
            .cmp(&right_rank)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.id.cmp(&right.id))
    });
    handlers
}
