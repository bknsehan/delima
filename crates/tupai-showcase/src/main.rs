//! Tupai showcase: interactive demo of the design system plus a live
//! resident-set-size indicator for footprint checks.

mod paint;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use tupai::{
    AccentColor, TupaiApplication, TupaiCard, TupaiSidebar, TupaiSwitch, TupaiWindow,
    ColorScheme, HeaderMode, SurfaceMode, ThemeManager, style,
};
use gtk::gio::prelude::InputStreamExt;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, DrawingArea, Entry, Grid, Image, Label, MenuButton,
    Orientation, Popover, ScrolledWindow, Stack, glib,
};

const APP_ID: &str = "io.delima.TupaiShowcase";
/// Application id of the clipboard probe.
///
/// Distinct on purpose: see `main`.
const PROBE_APP_ID: &str = "io.delima.TupaiShowcase.ClipboardProbe";
/// Linux pages are 4 KiB on the architectures DELIMA targets.
const PAGE_SIZE_BYTES: u64 = 4096;

/// Command-line switches of the showcase.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    /// Start with the glass chrome treatment switched off.
    no_glass: bool,
    /// Open the existing design-system showcase instead of the Paint prototype.
    showcase: bool,
    /// Clipboard probe report path. The probe is command-driven (see
    /// `run_clipboard_probe`), so several independent clients can be driven by
    /// one verification run.
    clipboard_probe: Option<String>,
    /// Probe role (`alpha`, `beta`, `gamma`, `delta`, or `x11`). Each role gets
    /// its own application id and window title so GApplication forwarding can
    /// never merge two probes and the compositor can focus them by name.
    clipboard_probe_role: String,
    /// File the verification writes the next command into.
    clipboard_probe_control: Option<String>,
}

impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut options = Self::default();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                 "--no-glass" => options.no_glass = true,
                "--showcase" => options.showcase = true,
                "--clipboard-probe" => options.clipboard_probe = iter.next(),
                "--clipboard-probe-role" => {
                    if let Some(role) = iter.next() {
                        options.clipboard_probe_role = role;
                    }
                }
                "--clipboard-probe-control" => options.clipboard_probe_control = iter.next(),
                _ => {}
            }
        }
        options
    }
}

/// Text the clipboard probe publishes as its own selection.
///
/// Multi-line and non-ASCII on purpose: it is the payload the compositor has to
/// carry across the newline-framed IPC socket intact.
const PROBE_COPY_TEXT: &str = "delima probe ✓\nsecond line";
/// Distinct text client `beta` copies after the compositor replay.
const PROBE_DISTINCT_TEXT: &str = "distinct copy from B ✓\nsecond line";
/// Text the compositor replays; client `alpha` later copies these exact bytes.
const PROBE_REPLAY_TEXT: &str = "replayed from history ✓\nwith a second line";
/// Text client `alpha` publishes as a PRIMARY selection.
const PROBE_PRIMARY_TEXT: &str = "primary selection ✓\nline two";
/// Bytes client `delta` publishes as a strictly non-text `image/png` offer.
const PROBE_IMAGE_BYTES: &[u8] = b"\x89PNG\r\n\x1a\ndelima-verify-image-payload";
/// MIME type of the non-text probe offer.
const PROBE_IMAGE_MIME: &str = "image/png";

/// Formats one clipboard read result as a `key=value` report line.
///
/// Text is written as a Rust debug literal so newlines and Unicode survive the
/// line-oriented report; the compositor unescapes it before comparing.
fn probe_text_field(key: &str, result: Result<Option<glib::GString>, glib::Error>) -> String {
    match result {
        Ok(Some(text)) => format!("{key}={text:?}"),
        Ok(None) => format!("{key}=none"),
        Err(error) => format!("{key}=error {error}"),
    }
}

/// Lower-case hex, used to carry raw image bytes through the text report.
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Runs one command from the verification script.
fn execute_probe_command(
    role: &str,
    cmd: &str,
    ack: &str,
    clipboard: &gtk::gdk::Clipboard,
    primary: &gtk::gdk::Clipboard,
    write: &Rc<dyn Fn(String)>,
) {
    let finish = |text: String| {
        write(text);
        write(format!("ack={ack}"));
    };
    match cmd {
        "copy_plain" => {
            clipboard.set_text(PROBE_COPY_TEXT);
            finish(format!("copied={PROBE_COPY_TEXT:?}"));
        }
        "read_own" => {
            let line = write.clone();
            let token = ack.to_string();
            let clip = clipboard.clone();
            clip.read_text_async(gtk::gio::Cancellable::NONE, move |result| {
                line(probe_text_field("first", result));
                line(format!("ack={token}"));
            });
        }
        "read_plain" => {
            let key = if role == "x11" { "x11_plain" } else { "plain" };
            let line = write.clone();
            let token = ack.to_string();
            let clip = clipboard.clone();
            clip.read_text_async(gtk::gio::Cancellable::NONE, move |result| {
                line(probe_text_field(key, result));
                line(format!("ack={token}"));
            });
        }
        "copy_distinct" => {
            clipboard.set_text(PROBE_DISTINCT_TEXT);
            finish(format!("distinct_copied={PROBE_DISTINCT_TEXT:?}"));
        }
        "read_distinct" => {
            let line = write.clone();
            let token = ack.to_string();
            let clip = clipboard.clone();
            clip.read_text_async(gtk::gio::Cancellable::NONE, move |result| {
                line(probe_text_field("distinct", result));
                line(format!("ack={token}"));
            });
        }
        "copy_replay_bytes" => {
            clipboard.set_text(PROBE_REPLAY_TEXT);
            finish(format!("recopy_copied={PROBE_REPLAY_TEXT:?}"));
        }
        "read_replay" => {
            let key = match role {
                "alpha" => "second",
                "gamma" => "replay2",
                "x11" => "x11_replay",
                _ => "replay",
            };
            let line = write.clone();
            let token = ack.to_string();
            let clip = clipboard.clone();
            if role == "x11" {
                // Ask for exactly one target. GTK's X11 text conversion
                // requests UTF8_STRING, COMPOUND_TEXT and TEXT together, and
                // Smithay's XWM keeps only the newest transfer per requestor;
                // a single explicit target avoids that self-cancelling burst
                // while still exercising the X11 selection-request path.
                clip.read_async(
                    &["text/plain;charset=utf-8"],
                    glib::Priority::DEFAULT,
                    gtk::gio::Cancellable::NONE,
                    move |result| match result {
                        Ok((stream, _mime)) => {
                            let line = line.clone();
                            let token = token.clone();
                            stream.read_bytes_async(
                                1024 * 1024,
                                glib::Priority::DEFAULT,
                                gtk::gio::Cancellable::NONE,
                                move |bytes| {
                                    match bytes {
                                        Ok(bytes) => {
                                            let text = String::from_utf8_lossy(bytes.as_ref());
                                            line(format!("{key}={text:?}"));
                                        }
                                        Err(error) => {
                                            line(format!("{key}=error {error}"));
                                        }
                                    }
                                    line(format!("ack={token}"));
                                },
                            );
                        }
                        Err(error) => {
                            line(format!("{key}=error {error}"));
                            line(format!("ack={token}"));
                        }
                    },
                );
                return;
            }
            clip.read_text_async(gtk::gio::Cancellable::NONE, move |result| {
                line(probe_text_field(key, result));
                line(format!("ack={token}"));
            });
        }
        "publish_image" => {
            let provider = gtk::gdk::ContentProvider::for_bytes(
                PROBE_IMAGE_MIME,
                &glib::Bytes::from_static(PROBE_IMAGE_BYTES),
            );
            match clipboard.set_content(Some(&provider)) {
                Ok(()) => finish("image_published=ok".to_string()),
                Err(error) => finish(format!("image_published=error {error}")),
            }
        }
        "read_image" => {
            let clip = clipboard.clone();
            let clip_for_callback = clipboard.clone();
            let line = write.clone();
            let token = ack.to_string();
            clip.read_async(
                &[PROBE_IMAGE_MIME],
                glib::Priority::DEFAULT,
                gtk::gio::Cancellable::NONE,
                move |result| match result {
                    Ok((stream, mime)) => {
                        let clip = clip_for_callback.clone();
                        let line = line.clone();
                        let token = token.clone();
                        stream.read_bytes_async(
                            1024 * 1024,
                            glib::Priority::DEFAULT,
                            gtk::gio::Cancellable::NONE,
                            move |bytes| {
                                match bytes {
                                    Ok(bytes) => {
                                        line(format!("image_mime={mime}"));
                                        line(format!(
                                            "image_payload_hex={}",
                                            hex_encode(bytes.as_ref())
                                        ));
                                    }
                                    Err(error) => {
                                        line(format!("image_read_error={error}"));
                                    }
                                }
                                let line_text = line.clone();
                                let token_text = token.clone();
                                clip.read_text_async(
                                    gtk::gio::Cancellable::NONE,
                                    move |text| {
                                        line_text(probe_text_field("image_text", text));
                                        line_text(format!("ack={token_text}"));
                                    },
                                );
                            },
                        );
                    }
                    Err(error) => {
                        line(format!("image_read_error={error}"));
                        line(format!("ack={token}"));
                    }
                },
            );
        }
        "copy_primary" => {
            primary.set_text(PROBE_PRIMARY_TEXT);
            finish(format!("primary_copied={PROBE_PRIMARY_TEXT:?}"));
        }
        "read_primary" => {
            let line = write.clone();
            let token = ack.to_string();
            let clip = primary.clone();
            clip.read_text_async(gtk::gio::Cancellable::NONE, move |result| {
                line(probe_text_field("primary", result));
                line(format!("ack={token}"));
            });
        }
        other => {
            finish(format!("unknown_command={other}"));
        }
    }
}

/// Runs the command-driven clipboard probe, writing progress to `report`.
///
/// The showcase is a real client here: `set_text` publishes a `wl_data_source`
/// (or X11 selection) and `read_text_async` performs a genuine clipboard read,
/// so every direction of the bridge is exercised over the protocol instead of
/// being simulated. The verification writes `{sequence}:{command}` into
/// `control`; a command only starts once the window holds keyboard focus (or a
/// bounded 3 s wait expires), because the compositor rejects `set_selection`
/// from an unfocused client. Each command appends its own `ack=` line so the
/// script never relies on a fixed delay.
///
/// Report fields beyond the legacy `copied=`, `first=`, and `second=`:
/// `role=`, `pid=`, `started`, `ready=`, `ack=`, `plain=`, `replay=`,
/// `replay2=`, `distinct_copied=`, `distinct=`, `recopy_copied=`,
/// `image_published=`, `image_mime=`, `image_payload_hex=`,
/// `image_read_error=`, `image_text=`, `primary_copied=`, `primary=`,
/// `focus=`, `x11_plain=`, and `x11_replay=`.
fn run_clipboard_probe(report: &str, control: &str, role: &str, window: &TupaiWindow) {
    let path = Rc::new(std::path::PathBuf::from(report));
    let write: Rc<dyn Fn(String)> = {
        let path = path.clone();
        Rc::new(move |line: String| {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path.as_path())
            {
                let _ = writeln!(file, "{line}");
            }
        })
    };
    let Some(display) = gtk::gdk::Display::default() else {
        write("display=none".to_string());
        return;
    };
    let clipboard = display.clipboard();
    let primary = display.primary_clipboard();
    let control_path = Rc::new(std::path::PathBuf::from(control));
    write(format!("role={role}"));
    write(format!("pid={}", std::process::id()));
    write("started".to_string());

    // Commands are polled on the GTK main loop. A command that arrives before
    // the window holds focus waits (bounded) for activation first, so a
    // selection is never set by an unfocused client.
    let last = Rc::new(RefCell::new(String::new()));
    let pending: Rc<RefCell<Option<(String, Instant)>>> = Rc::new(RefCell::new(None));
    let gtk_window = window.window().clone();
    let role_owned = role.to_string();
    let write_loop = write.clone();
    glib::timeout_add_local(Duration::from_millis(30), move || {
        {
            let mut slot = pending.borrow_mut();
            if slot.is_none() {
                if let Ok(content) = std::fs::read_to_string(control_path.as_path()) {
                    let content = content.trim().to_string();
                    if !content.is_empty() && last.borrow().as_str() != content {
                        *last.borrow_mut() = content.clone();
                        *slot = Some((content, Instant::now()));
                    }
                }
            }
        }
        let ready = pending.borrow().as_ref().is_some_and(|(_, at)| {
            gtk_window.is_active() || at.elapsed() > Duration::from_millis(3_000)
        });
        if !ready {
            return glib::ControlFlow::Continue;
        }
        let Some((content, _)) = pending.borrow_mut().take() else {
            return glib::ControlFlow::Continue;
        };
        write_loop(format!(
            "focus={content}:{}",
            if gtk_window.is_active() { "active" } else { "timeout" }
        ));
        let cmd = content
            .split_once(':')
            .map_or(content.as_str(), |(_, command)| command);
        execute_probe_command(
            &role_owned,
            cmd,
            &content,
            &clipboard,
            &primary,
            &write_loop,
        );
        glib::ControlFlow::Continue
    });
    write(format!("ready={role}"));
}

fn main() -> glib::ExitCode {
    let options = Options::parse(std::env::args().skip(1));
    // GApplication is single-instance per id: a probe started while another
    // showcase is already running would forward to that instance and exit
    // without ever opening a window. Every probe role also gets the process id
    // so an overlapping run can never silently hand its commands to a stale
    // client of the same role.
    let app_id = if options.clipboard_probe.is_some() {
        let role = if options.clipboard_probe_role.is_empty() {
            "alpha"
        } else {
            options.clipboard_probe_role.as_str()
        };
        format!("{PROBE_APP_ID}.{role}{}", std::process::id())
    } else {
        APP_ID.to_string()
    };
     let app = TupaiApplication::new(&app_id);
    let activation_options = options.clone();
    app.connect_activate(move |gtk_app, theme| {
        if activation_options.clipboard_probe.is_some() || activation_options.showcase {
            build(gtk_app, theme, activation_options.clone());
        } else {
            paint::build(gtk_app, theme, activation_options.no_glass);
        }
    });
    // Hand GTK only the program name: our parser owns the CLI, otherwise
    // GApplication rejects `--no-glass` before activation.
    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "tupai-showcase".into());
    app.application().run_with_args(&[program])
}

fn build(application: &gtk::Application, theme: &ThemeManager, options: Options) {
    let probe_title = if options.clipboard_probe.is_some() {
        let role = if options.clipboard_probe_role.is_empty() {
            "alpha"
        } else {
            options.clipboard_probe_role.as_str()
        };
        format!("Clipboard Probe {role}")
    } else {
        "Tupai Showcase".to_string()
    };
    let window = TupaiWindow::new(application, &probe_title);
    if let Some(report) = options.clipboard_probe.as_deref() {
        let role = if options.clipboard_probe_role.is_empty() {
            "alpha"
        } else {
            options.clipboard_probe_role.as_str()
        };
        let control = options
            .clipboard_probe_control
            .clone()
            .unwrap_or_else(|| format!("{report}.control"));
        run_clipboard_probe(report, &control, role, &window);
    }
    window.window().set_size_request(820, 560);
    window
        .header()
        .set_subtitle(Some("Design system · resource lab"));

    // Header: quick light/dark switch.
    let theme_icon = Image::from_icon_name(icon_for(theme.is_dark()));
    let theme_button = Button::new();
    theme_button.set_child(Some(&theme_icon));
    theme_button.set_tooltip_text(Some("Toggle light/dark"));
    theme_button.add_css_class(style::FLAT);
    window.header().pack_end(&theme_button);

    // Sidebar navigation.
    let sidebar = TupaiSidebar::new();
    sidebar.add_brand("Tupai", "DELIMA desktop shell");
    sidebar.add_heading("Navigate");
    let nav_overview = sidebar.add_item("view-grid-symbolic", "Overview");
    let nav_controls = sidebar.add_item("applications-system-symbolic", "Controls");
    let nav_appearance = sidebar.add_item("preferences-desktop-appearance-symbolic", "Appearance");

    let sidebar_rss = Label::new(None);
    sidebar_rss.add_css_class("tupai-value");
    sidebar_rss.set_halign(Align::Start);
    let sidebar_caption = Label::new(Some("RSS · every 2 s"));
    sidebar_caption.add_css_class("tupai-caption");
    sidebar_caption.set_halign(Align::Start);
    let footer = GtkBox::new(Orientation::Vertical, 1);
    footer.set_margin_start(10);
    footer.set_margin_end(10);
    footer.append(&sidebar_rss);
    footer.append(&sidebar_caption);
    sidebar.add_footer(&footer);

    // Pages.
    let stack = Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(150)
        .vexpand(true)
        .hexpand(true)
        .build();

    let rss_value = Label::new(None);
    rss_value.add_css_class("tupai-value");
    rss_value.add_css_class("tupai-h1");
    rss_value.set_halign(Align::Start);

    let palette_value = Label::new(Some(if theme.is_dark() { "Dark" } else { "Light" }));
    palette_value.add_css_class("tupai-value");

    let overview = build_overview(&rss_value, &palette_value);
    let controls = build_controls();
    let appearance = build_appearance(&window, theme, &sidebar, options);
    stack.add_named(&page(&overview), Some("overview"));
    stack.add_named(&page(&controls), Some("controls"));
    stack.add_named(&page(&appearance), Some("appearance"));

    nav_overview.set_selected(true);
    {
        let stack = stack.clone();
        nav_overview.connect_activated(move || stack.set_visible_child_name("overview"));
    }
    {
        let stack = stack.clone();
        nav_controls.connect_activated(move || stack.set_visible_child_name("controls"));
    }
    {
        let stack = stack.clone();
        nav_appearance.connect_activated(move || stack.set_visible_child_name("appearance"));
    }

    window.set_sidebar(&sidebar);
    window.content().set_spacing(0);
    window.content().append(&stack);

    // Header theme toggle + live palette label.
    {
        let theme = theme.clone();
        let icon = theme_icon.clone();
        let palette_value = palette_value.clone();
        theme_button.connect_clicked(move |_| {
            let next = if theme.is_dark() {
                ColorScheme::Light
            } else {
                ColorScheme::Dark
            };
            theme.set_scheme(next);
            icon.set_icon_name(Some(icon_for(theme.is_dark())));
            palette_value.set_label(if theme.is_dark() { "Dark" } else { "Light" });
        });
    }
    {
        let icon = theme_icon;
        let palette_value = palette_value.clone();
        theme.connect_changed(move |dark| {
            icon.set_icon_name(Some(icon_for(dark)));
            palette_value.set_label(if dark { "Dark" } else { "Light" });
        });
    }

    spawn_rss_probe(vec![rss_value, sidebar_rss]);
    window.present();
}

pub(crate) fn icon_for(dark: bool) -> &'static str {
    if dark {
        "display-brightness-symbolic"
    } else {
        "weather-clear-night-symbolic"
    }
}

fn page(content: &impl IsA<gtk::Widget>) -> ScrolledWindow {
    let scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .build();
    scroller.set_child(Some(content));
    scroller
}

fn padded() -> GtkBox {
    let page = GtkBox::new(Orientation::Vertical, 16);
    page.set_margin_top(24);
    page.set_margin_bottom(24);
    page.set_margin_start(24);
    page.set_margin_end(24);
    page
}

fn label(text: &str, class: Option<&str>) -> Label {
    let label = Label::new(Some(text));
    label.set_halign(Align::Start);
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_max_width_chars(72);
    if let Some(class) = class {
        label.add_css_class(class);
    }
    label
}

fn card(title: &str, subtitle: Option<&str>) -> TupaiCard {
    let card = TupaiCard::new();
    card.widget().set_hexpand(true);
    card.widget().set_valign(Align::Start);
    card.add(&label(title, Some("tupai-card-title")));
    if let Some(subtitle) = subtitle {
        card.add(&label(subtitle, Some("tupai-dim")));
    }
    card
}

fn build_overview(rss_value: &Label, palette_value: &Label) -> GtkBox {
    let page = padded();
    page.append(&label("Tupai", Some("tupai-h1")));
    page.append(&label(
        "A compact GTK4 design system for DELIMA: semi-boxy geometry, \
         desktop-neutral light/dark palettes and selective glass chrome.",
        Some("tupai-dim"),
    ));

    let cards = Grid::new();
    cards.set_column_spacing(16);
    cards.set_row_spacing(16);
    cards.set_column_homogeneous(true);

    // Resource card.
    let resource = card(
        "Resource footprint",
        Some("Resident set size of this process, sampled live."),
    );
    resource.add(rss_value);
    resource.add(&label(
        "Source: /proc/self/statm · refreshed every 2 s",
        Some("tupai-caption"),
    ));
    let palette_row = Grid::new();
    palette_row.set_column_spacing(12);
    let key = label("Palette", Some("tupai-popover-key"));
    palette_row.attach(&key, 0, 0, 1, 1);
    palette_row.attach(palette_value, 1, 0, 1, 1);
    resource.add(&palette_row);
    cards.attach(resource.widget(), 0, 0, 1, 1);

    // Geometry card.
    let geometry = card(
        "Semi-boxy geometry",
        Some("Crisp 1px strokes in both appearances; radii stay modest."),
    );
    let grid = Grid::new();
    grid.set_column_spacing(16);
    grid.set_row_spacing(8);
    let tokens = [
        ("Window / dialog", "8 px"),
        ("Card / sidebar item", "6 px"),
        ("Button / input", "5 px"),
        ("Border", "1 px solid"),
        ("Header height", "44 px"),
    ];
    for (row, (name, value)) in tokens.iter().enumerate() {
        let key = label(name, Some("tupai-popover-key"));
        let value = label(value, Some("tupai-value"));
        let row = row as i32;
        grid.attach(&key, 0, row, 1, 1);
        grid.attach(&value, 1, row, 1, 1);
    }
    geometry.add(&grid);
    cards.attach(geometry.widget(), 1, 0, 1, 1);

    // Glass card.
    let glass = card(
        "Selective glass",
        Some(
            "The .tupai-glass class tints chrome surfaces only: header bar, \
             sidebar and popovers. Content surfaces stay solid and sharp.",
        ),
    );
    let notes = GtkBox::new(Orientation::Vertical, 6);
    notes.append(&label(
        "Phase 1 fallback: low-alpha tint + hairline highlight",
        Some("tupai-caption"),
    ));
    notes.append(&label(
        "Transparent keeps the desktop visible through the chrome",
        Some("tupai-caption"),
    ));
    glass.add(&notes);
    cards.attach(glass.widget(), 0, 1, 2, 1);

    page.append(&cards);
    page
}

fn build_controls() -> GtkBox {
    let page = padded();
    page.append(&label("Controls", Some("tupai-h1")));
    page.append(&label(
        "Standard buttons, inputs and popover chrome under the Tupai palette.",
        Some("tupai-dim"),
    ));

    let status = label("No action yet.", Some("tupai-caption"));

    // Buttons.
    let buttons = card("Buttons", Some("Primary, secondary, destructive and flat."));
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.set_halign(Align::Start);
    for (text, class, log) in [
        ("Primary", Some(style::PRIMARY), "Primary"),
        ("Secondary", Some(style::SECONDARY), "Secondary"),
        ("Destructive", Some(style::DESTRUCTIVE), "Destructive"),
        ("Flat", Some(style::FLAT), "Flat"),
    ] {
        let button = Button::with_label(text);
        if let Some(class) = class {
            button.add_css_class(class);
        }
        let status = status.clone();
        button.connect_clicked(move |_| status.set_label(&format!("Clicked: {log}")));
        row.append(&button);
    }
    let disabled = Button::with_label("Disabled");
    disabled.set_sensitive(false);
    row.append(&disabled);
    buttons.add(&row);
    buttons.add(&status);
    page.append(buttons.widget());

    // Inputs.
    let inputs = card(
        "Inputs",
        Some("Entries and toggles use the same corner radius."),
    );
    let entry = Entry::new();
    entry.set_placeholder_text(Some("Type something…"));
    entry.set_hexpand(true);
    inputs.add(&entry);
    let toggles = GtkBox::new(Orientation::Horizontal, 18);
    toggles.set_halign(Align::Start);
    toggles.append(&CheckButton::with_label("Remember me"));
    let switch_row = GtkBox::new(Orientation::Horizontal, 8);
    switch_row.append(&label("Enable notifications", None));
    let switch = TupaiSwitch::with_active(true);
    switch_row.append(switch.widget());
    toggles.append(&switch_row);
    inputs.add(&toggles);
    page.append(inputs.widget());

    // Popover.
    let popover_card = card(
        "Popover",
        Some("An 8px popover with the glass tint; content stays solid."),
    );
    let popover = Popover::new();
    popover.add_css_class(style::GLASS);
    let popover_box = GtkBox::new(Orientation::Vertical, 6);
    popover_box.set_margin_top(4);
    popover_box.set_margin_bottom(4);
    popover_box.set_margin_start(4);
    popover_box.set_margin_end(4);
    popover_box.append(&label("Semi-boxy tokens", Some("tupai-card-title")));
    let grid = Grid::new();
    grid.set_column_spacing(20);
    grid.set_row_spacing(6);
    for (row, (name, value)) in [
        ("Window / dialog", "8 px"),
        ("Card / sidebar item", "6 px"),
        ("Button / input", "5 px"),
        ("Border", "1 px solid"),
    ]
    .iter()
    .enumerate()
    {
        let row = row as i32;
        grid.attach(&label(name, Some("tupai-popover-key")), 0, row, 1, 1);
        grid.attach(&label(value, Some("tupai-value")), 1, row, 1, 1);
    }
    popover_box.append(&grid);
    popover.set_child(Some(&popover_box));
    let menu = MenuButton::new();
    menu.set_label("Inspect tokens");
    menu.set_halign(Align::Start);
    menu.set_popover(Some(&popover));
    popover_card.add(&menu);
    page.append(popover_card.widget());

    page
}

fn build_appearance(
    window: &TupaiWindow,
    theme: &ThemeManager,
    sidebar: &TupaiSidebar,
    options: Options,
) -> GtkBox {
    let page = padded();
    page.append(&label("Appearance", Some("tupai-h1")));
    page.append(&label(
        "Header behavior, palette and chrome treatment can be changed live.",
        Some("tupai-dim"),
    ));

    // Header mode.
    let header_card = card(
        "Header mode",
        Some("The header floats in an overlay; only Static reserves space."),
    );
    let description = label("", Some("tupai-caption"));
    let radio_static = CheckButton::with_label("Static");
    let radio_idle = CheckButton::with_label("Autohide on idle (1.5 s)");
    radio_idle.set_group(Some(&radio_static));
    let radio_edge = CheckButton::with_label("Autohide on top edge");
    radio_edge.set_group(Some(&radio_static));
    radio_static.set_active(true);
    for radio in [&radio_static, &radio_idle, &radio_edge] {
        radio.set_halign(Align::Start);
        header_card.add(radio);
    }
    header_card.add(&description);
    {
        let window = window.clone();
        let description = description.clone();
        radio_static.connect_toggled(move |radio| {
            if radio.is_active() {
                window.set_header_mode(HeaderMode::Static);
                description.set_label("Header always visible; content is laid out below it.");
            }
        });
    }
    {
        let window = window.clone();
        let description = description.clone();
        radio_idle.connect_toggled(move |radio| {
            if radio.is_active() {
                window.set_header_mode(HeaderMode::AutohideOnIdle {
                    timeout_ms: HeaderMode::DEFAULT_IDLE_TIMEOUT_MS,
                });
                description.set_label("Move the pointer in the window; hides after 1.5 s idle.");
            }
        });
    }
    {
        let window = window.clone();
        let description = description.clone();
        radio_edge.connect_toggled(move |radio| {
            if radio.is_active() {
                window.set_header_mode(HeaderMode::AutohideOnTopEdge);
                description.set_label("Header appears when the pointer hits the top edge.");
            }
        });
    }
    description.set_label("Header always visible; content is laid out below it.");
    page.append(header_card.widget());

    // Theme.
    let theme_card = card(
        "Palette",
        Some("Neutral desktop light and dark sets with one blue accent."),
    );
    let light = CheckButton::with_label("Light");
    let dark = CheckButton::with_label("Dark");
    dark.set_group(Some(&light));
    let system = CheckButton::with_label("System");
    system.set_group(Some(&light));
    for radio in [&light, &dark, &system] {
        radio.set_halign(Align::Start);
        theme_card.add(radio);
    }
    match theme.scheme() {
        ColorScheme::Light => light.set_active(true),
        ColorScheme::Dark => dark.set_active(true),
        ColorScheme::System => system.set_active(true),
    }
    {
        let theme = theme.clone();
        light.connect_toggled(move |radio| {
            if radio.is_active() {
                theme.set_scheme(ColorScheme::Light);
            }
        });
    }
    {
        let theme = theme.clone();
        dark.connect_toggled(move |radio| {
            if radio.is_active() {
                theme.set_scheme(ColorScheme::Dark);
            }
        });
    }
    {
        let theme = theme.clone();
        system.connect_toggled(move |radio| {
            if radio.is_active() {
                theme.set_scheme(ColorScheme::System);
            }
        });
    }
    {
        let light = light.clone();
        let dark = dark.clone();
        let system = system.clone();
        theme.connect_scheme_changed(move |scheme| {
            light.set_active(scheme == ColorScheme::Light);
            dark.set_active(scheme == ColorScheme::Dark);
            system.set_active(scheme == ColorScheme::System);
        });
    }
    page.append(theme_card.widget());

    // Surface treatment.
    let surface_card = card(
        "Surface",
        Some("Transparent keeps the tint without a GPU pass; Solid is fully opaque."),
    );
    let surface_row = GtkBox::new(Orientation::Horizontal, 12);
    let first = CheckButton::with_label(SurfaceMode::Transparent.label());
    let mut surface_radios = vec![(SurfaceMode::Transparent, first.clone())];
    for mode in [SurfaceMode::Solid] {
        let radio = CheckButton::with_label(mode.label());
        radio.set_group(Some(&first));
        surface_radios.push((mode, radio));
    }
    for (mode, radio) in &surface_radios {
        radio.set_active(theme.surface_mode() == *mode);
        let theme = theme.clone();
        let mode = *mode;
        radio.connect_toggled(move |radio| {
            if radio.is_active() {
                theme.set_surface_mode(mode);
            }
        });
        surface_row.append(radio);
    }
    surface_card.add(&surface_row);
    page.append(surface_card.widget());

    // Accent color.
    let accent_card = card(
        "Accent",
        Some("One primary color, shared live with the shell and every Tupai app."),
    );
    let swatches = GtkBox::new(Orientation::Horizontal, 6);
    for (name, color) in AccentColor::PRESETS {
        swatches.append(&accent_swatch(name, color, theme));
    }
    accent_card.add(&swatches);
    let hex_row = GtkBox::new(Orientation::Horizontal, 8);
    let hex_entry = Entry::new();
    hex_entry.set_placeholder_text(Some("#RRGGBB"));
    hex_entry.set_text(&theme.accent().to_hex());
    hex_entry.set_width_chars(8);
    hex_entry.set_max_width_chars(9);
    hex_row.append(&hex_entry);
    let accent_summary = label("", Some("tupai-caption"));
    hex_row.append(&accent_summary);
    accent_card.add(&hex_row);
    let hex_sync = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let syncing = hex_sync.clone();
        let entry = hex_entry.clone();
        entry.connect_changed(move |entry| {
            if syncing.get() {
                return;
            }
            let text = entry.text();
            if let Some(color) = AccentColor::from_hex(&text) {
                entry.remove_css_class("tupai-invalid");
                theme.set_accent(color);
            } else if text.trim().is_empty() {
                entry.remove_css_class("tupai-invalid");
            } else {
                entry.add_css_class("tupai-invalid");
            }
        });
    }
    {
        let connection = theme.clone();
        let theme = theme.clone();
        let entry = hex_entry;
        let summary = accent_summary;
        let syncing = hex_sync;
        let surface_radios = surface_radios.clone();
        let sync = move || {
            syncing.set(true);
            let text = theme.accent().to_hex();
            if entry.text() != text {
                entry.set_text(&text);
            }
            entry.remove_css_class("tupai-invalid");
            summary.set_label(&format!(
                "{} · {}",
                theme.surface_mode().label(),
                theme.accent().to_hex()
            ));
            for (mode, radio) in &surface_radios {
                radio.set_active(theme.surface_mode() == *mode);
            }
            syncing.set(false);
        };
        sync();
        connection.connect_appearance_changed(sync);
    }
    page.append(accent_card.widget());

    // Chrome.
    // Tinted surfaces. The old "Glass chrome" switch lived here and could
    // contradict Surface: turning it off left the chrome opaque while the
    // Surface radios still said Transparent. Glass now follows Surface alone,
    // so this card carries the one remaining chrome choice.
    let chrome_card = card(
        "Tinted surfaces",
        Some(
            "Derives low-chroma surface tones from the accent, like Material You. \
             Off keeps the pure neutral grays.",
        ),
    );
    let tinted_row = GtkBox::new(Orientation::Horizontal, 8);
    tinted_row.append(&label("Tinted Surfaces", None));
    let tinted_switch = TupaiSwitch::with_active(theme.tinted_surfaces());
    tinted_row.append(tinted_switch.widget());
    chrome_card.add(&tinted_row);
    let tinted_sync = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let syncing = tinted_sync.clone();
        tinted_switch.connect_toggled(move |enabled| {
            if !syncing.get() {
                theme.set_tinted_surfaces(enabled);
            }
        });
    }
    {
        let connection = theme.clone();
        let theme = theme.clone();
        let switch = tinted_switch;
        let syncing = tinted_sync;
        let sync = move || {
            if switch.is_active() == theme.tinted_surfaces() {
                return;
            }
            syncing.set(true);
            switch.set_active(theme.tinted_surfaces());
            syncing.set(false);
        };
        sync();
        connection.connect_appearance_changed(sync);
    }
    if options.no_glass {
        // Diagnostic switch: this window only, never the shared appearance.
        window.set_glass(false);
        sidebar.set_glass(false);
    }
    page.append(chrome_card.widget());

    page
}

fn accent_swatch(name: &'static str, color: AccentColor, theme: &ThemeManager) -> DrawingArea {
    let area = DrawingArea::new();
    area.set_content_width(24);
    area.set_content_height(24);
    area.set_tooltip_text(Some(&format!("{name} · {}", color.to_hex())));
    area.set_cursor_from_name(Some("pointer"));
    area.update_property(&[gtk::accessible::Property::Label(&format!("Accent {name}"))]);
    let (r, g, b) = (
        f64::from(color.r) / 255.0,
        f64::from(color.g) / 255.0,
        f64::from(color.b) / 255.0,
    );
    area.set_draw_func(move |_, cr, width, height| {
        let width = f64::from(width);
        let height = f64::from(height);
        let radius = (width.min(height) / 2.0 - 2.0).max(1.0);
        cr.set_source_rgb(r, g, b);
        cr.arc(
            width / 2.0,
            height / 2.0,
            radius,
            0.0,
            std::f64::consts::TAU,
        );
        let _ = cr.fill();
    });
    let click = gtk::GestureClick::new();
    let manager = theme.clone();
    click.connect_released(move |_, _, _, _| manager.set_accent(color));
    area.add_controller(click);
    area
}

fn spawn_rss_probe(labels: Vec<Label>) {
    refresh_rss(&labels);
    glib::timeout_add_seconds_local(2, move || {
        refresh_rss(&labels);
        glib::ControlFlow::Continue
    });
}

fn refresh_rss(labels: &[Label]) {
    let text = rss_text();
    for label in labels {
        label.set_label(&text);
    }
}

fn rss_text() -> String {
    match rss_mb() {
        Some(mb) => format!("{mb:.1} MB"),
        None => "n/a".into(),
    }
}

fn rss_mb() -> Option<f64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    resident_pages_from(&statm)
        .map(|pages| pages as f64 * PAGE_SIZE_BYTES as f64 / (1024.0 * 1024.0))
}

fn resident_pages_from(statm: &str) -> Option<u64> {
    statm.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::resident_pages_from;

    #[test]
    fn parses_resident_pages_from_statm() {
        assert_eq!(resident_pages_from("12345 678 90 1 0 200 0\n"), Some(678));
        assert_eq!(resident_pages_from("12345 678"), Some(678));
        assert_eq!(resident_pages_from("garbage"), None);
        assert_eq!(resident_pages_from(""), None);
    }
}
