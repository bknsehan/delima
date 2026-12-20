use super::*;
use backend::Target;

// Keep the transaction alive in libflatpak's ready callback while the dialog
// is open. Closing the pipe or the dialog never grants approval.
async fn transaction(ui: &Library, target: &Target) -> Result<String, String> {
    let argv = [
        "/usr/bin/python",
        "-I",
        "-u",
        "-c",
        include_str!("transaction.py"),
        &target.scope,
        target.action,
        &target.remote,
        &target.reference,
    ];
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
                let approve = review(ui, "Review Flatpak changes", &text, Some("Confirm")).await;
                let response = if approve { "approve\n" } else { "cancel\n" };
                process
                    .stdin_pipe()
                    .unwrap()
                    .write_all(response.as_bytes(), None::<&gio::Cancellable>)
                    .map_err(|e| e.to_string())?;
            }
            "PROGRESS" => ui.notice.set_text(&text),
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

// GTK AlertDialog cannot display a scrollable list of resolved operations.
#[allow(deprecated)]
pub async fn review(ui: &Library, title: &str, text: &str, action: Option<&str>) -> bool {
    let dialog = gtk::Dialog::builder()
        .title(title)
        .transient_for(ui.window.window())
        .modal(true)
        .destroy_with_parent(true)
        .default_width(610)
        .default_height(400)
        .build();
    let body = Label::builder()
        .label(text)
        .selectable(true)
        .xalign(0.)
        .yalign(0.)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    dialog.content_area().append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&body)
            .build(),
    );
    dialog.add_button(
        if action.is_some() { "Cancel" } else { "Close" },
        gtk::ResponseType::Cancel,
    );
    if let Some(action) = action {
        dialog.add_button(action, gtk::ResponseType::Accept);
    }
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let answer = dialog.run_future().await;
    dialog.close();
    answer == gtk::ResponseType::Accept
}

impl Library {
    pub fn details(self: &Rc<Self>, row: Item) {
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let explanation = if row.native {
                backend::READ_ONLY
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
            let button = row.target.as_ref().map(|t| {
                if t.action == "install" {
                    "Install…"
                } else {
                    "Update…"
                }
            });
            if !review(&ui, "Package details", &text, button).await {
                return;
            }
            let Some(target) = row.target else { return };
            if ui.busy.replace(true) {
                return;
            }
            ui.refresh.set_sensitive(false);
            ui.list.set_sensitive(false);
            ui.add.set_sensitive(false);
            ui.notice.set_visible(true);
            ui.notice.set_text("Resolving Flatpak changes…");
            let message = transaction(&ui, &target)
                .await
                .unwrap_or_else(|e| format!("Flatpak failed · {e}"));
            ui.busy.set(false);
            ui.reload(Change::Message(message));
        });
    }
}
