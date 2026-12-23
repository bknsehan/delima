use super::*;
use backend::Target;
use tupai::{TupaiDialog, dialog_scrolled, style};

/// The Flatpak helper argv for one installation. Every target in the group is
/// resolved by the same libflatpak transaction.
pub fn transaction_argv(scope: &str, targets: &[Target]) -> Vec<String> {
    let mut argv = vec![
        "/usr/bin/python".into(),
        "-I".into(),
        "-u".into(),
        "-c".into(),
        include_str!("transaction.py").into(),
        scope.into(),
    ];
    for target in targets {
        argv.push(target.action.into());
        argv.push(target.remote.clone());
        argv.push(target.reference.clone());
    }
    argv
}

// Keep the transaction alive in libflatpak's ready callback while the dialog
// is open. Closing the pipe or the dialog never grants approval.
pub async fn transaction(ui: &Library, scope: &str, targets: &[Target]) -> Result<String, String> {
    if targets.is_empty() {
        return Err("No selected Flatpak changes.".into());
    }
    let argv = transaction_argv(scope, targets);
    let args: Vec<&std::ffi::OsStr> = argv.iter().map(|s| s.as_ref()).collect();
    let process = gio::Subprocess::newv(
        &args,
        gio::SubprocessFlags::STDIN_PIPE | gio::SubprocessFlags::STDOUT_PIPE,
    )
    .map_err(|e| e.to_string())?;
    let input = gio::DataInputStream::new(&process.stdout_pipe().unwrap());
    let mut outcome = None;
    while let Some(line) = input
        .read_line_future(glib::Priority::DEFAULT)
        .await
        .map_err(|e| e.to_string())?
    {
        let line = String::from_utf8_lossy(&line);
        let Some((tag, data)) = line.split_once(' ') else {
            continue;
        };
        let text = String::from_utf8_lossy(&glib::base64_decode(data)).into_owned();
        match tag {
            "REVIEW" => {
                let title = format!("Review Flatpak changes · {}", backend::scope_name(scope));
                let removing = targets.iter().any(|t| t.action == "remove");
                let approve = ask(
                    ui,
                    &title,
                    &text,
                    Some(if removing { "Remove" } else { "Apply" }),
                );
                let response = if approve { "approve\n" } else { "cancel\n" };
                process
                    .stdin_pipe()
                    .unwrap()
                    .write_all(response.as_bytes(), None::<&gio::Cancellable>)
                    .map_err(|e| e.to_string())?;
            }
            "PROGRESS" => ui.set_progress(&text),
            "DONE" => outcome = Some(Ok(text)),
            "ERROR" => outcome = Some(Err(text)),
            _ => {}
        }
    }
    let status = process.wait_check_future().await;
    if let Some(Err(message)) = outcome {
        return Err(message);
    }
    status.map_err(|e| format!("Flatpak helper failed. Check Python GObject and Flatpak. {e}"))?;
    outcome.unwrap_or_else(|| Err("No Flatpak result received".into()))
}

/// Shows a Tupai dialog with an opaque, theme-aware body and scrollable text.
///
/// Returns `true` when the action button was chosen. Closing the dialog, or
/// `Escape` with no action, returns `false`.
pub fn ask(ui: &Library, title: &str, text: &str, action: Option<&str>) -> bool {
    ask_window(ui.window.window().upcast_ref(), title, text, action)
}

fn ask_window(parent: &gtk::Window, title: &str, text: &str, action: Option<&str>) -> bool {
    let dialog = TupaiDialog::new(Some(parent), title, 640, 440);
    dialog.set_min_size(360, 220);
    dialog.window().set_modal(true);
    dialog.window().set_destroy_with_parent(true);

    let body = gtk::Box::new(Vertical, 0);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);
    body.set_vexpand(true);
    let text = Label::builder()
        .label(text)
        .selectable(true)
        .can_focus(false)
        .xalign(0.)
        .yalign(0.)
        .hexpand(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build();
    body.append(&dialog_scrolled(&text));
    dialog.content().append(&body);

    let approved = Rc::new(Cell::new(false));
    let main_loop = glib::MainLoop::new(None, false);
    let cancel = Button::with_label(if action.is_some() { "Cancel" } else { "Close" });
    cancel.add_css_class(style::SECONDARY);
    dialog.add_action(&cancel);
    let stop = main_loop.clone();
    cancel.connect_clicked(move |_| stop.quit());
    if let Some(action) = action {
        let accept = Button::with_label(action);
        accept.add_css_class(if action == "Remove" {
            "destructive-action"
        } else {
            style::PRIMARY
        });
        dialog.add_action(&accept);
        let answer = approved.clone();
        let stop = main_loop.clone();
        accept.connect_clicked(move |_| {
            answer.set(true);
            stop.quit();
        });
    }
    let stop = main_loop.clone();
    dialog.window().connect_close_request(move |_| {
        stop.quit();
        glib::Propagation::Proceed
    });
    let stop = main_loop.clone();
    dialog.window().connect_unmap(move |_| stop.quit());
    let keys = gtk::EventControllerKey::new();
    let stop = main_loop.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            stop.quit();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.window().add_controller(keys);
    dialog.present();
    main_loop.run();
    // Closing also emits window signals. Only an explicit action sets approval.
    dialog.close();
    approved.get()
}

impl Library {
    pub fn details(self: &Rc<Self>, row: Item) {
        let explanation = if row.native && row.installed {
            "System package · installed. System updates are reviewed in Updates → System."
        } else if row.native {
            "System package. Selected packages resolve together with any pending system upgrade after administrator authorization; signatures, configuration and hooks are enforced."
        } else if row.installed {
            "Installed"
        } else {
            "Flatpak application"
        };
        let text = format!(
            "{}\n{}\n\n{}\n\n{explanation}",
            row.title,
            row.source(),
            row.detail
        );
        let action = row.target.or(row.removal);
        let button = action.as_ref().map(|t| {
            if t.action == "remove" {
                return "Remove…";
            }
            if t.action == "install" {
                "Install…"
            } else {
                "Update…"
            }
        });
        if !ask(self, "Package details", &text, button) {
            return;
        }
        let Some(target) = action else { return };
        self.apply_targets(vec![target], false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(reference: &str, action: &'static str) -> Target {
        Target {
            scope: "--system".into(),
            remote: "flathub".into(),
            reference: reference.into(),
            action,
        }
    }

    #[gtk::test]
    fn only_explicit_apply_approves_the_review() {
        let parent = gtk::Window::new();
        for action in ["Apply", "Cancel", "Close"] {
            let owner = parent.clone();
            glib::idle_add_local_once(move || {
                let dialog = gtk::Window::list_toplevels()
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                    .find(|window| {
                        window.transient_for().as_ref() == Some(&owner) && window.is_visible()
                    })
                    .unwrap();
                if action == "Close" {
                    dialog.close();
                    return;
                }
                let mut widgets = vec![dialog.upcast::<gtk::Widget>()];
                while let Some(widget) = widgets.pop() {
                    if let Some(button) = widget.downcast_ref::<Button>()
                        && button.label().as_deref() == Some(action)
                    {
                        button.emit_clicked();
                        return;
                    }
                    let mut child = widget.first_child();
                    while let Some(item) = child {
                        child = item.next_sibling();
                        widgets.push(item);
                    }
                }
                panic!("Missing {action} button");
            });
            assert_eq!(
                ask_window(&parent, "Review", "Test package", Some("Apply")),
                action == "Apply"
            );
        }
        parent.close();
    }

    #[test]
    fn transaction_argv_carries_every_target_for_one_installation() {
        let argv = transaction_argv(
            "--system",
            &[
                target("app/org.example.One/x86_64/stable", "install"),
                target("app/org.example.Two/x86_64/stable", "update"),
            ],
        );
        assert_eq!(argv[0], "/usr/bin/python");
        assert_eq!(argv[5], "--system");
        assert_eq!(
            &argv[6..],
            [
                "install",
                "flathub",
                "app/org.example.One/x86_64/stable",
                "update",
                "flathub",
                "app/org.example.Two/x86_64/stable",
            ]
        );
    }
}
