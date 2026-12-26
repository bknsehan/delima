//! About System, desktop components and refreshable hardware details.
#![forbid(unsafe_code)]

use gtk::{Align, Box as GtkBox, Button, Image, Orientation, gio, glib, prelude::*};
use tupai::TupaiCard;

use crate::about_probe::{self as probe, Gpu, Icon, System};
use crate::ui::{card, label, padded, row};

pub fn build() -> GtkBox {
    let page = padded();
    let stack = gtk::Stack::new();
    stack.set_vhomogeneous(false);
    let tabs = gtk::StackSwitcher::new();
    tabs.set_stack(Some(&stack));
    tabs.set_halign(Align::Center);
    page.append(&tabs);
    page.append(&stack);

    let system = column();
    let hardware = column();
    let details = column();
    let refresh = Button::with_label("Refresh Hardware");
    refresh.set_halign(Align::Start);
    hardware.append(&refresh);
    hardware.append(&details);
    stack.add_titled(&system, Some("system"), "System");
    stack.add_titled(&desktop(), Some("delima"), "DELIMA (DE5)");
    stack.add_titled(&hardware, Some("hardware"), "Hardware");

    // Tupai styles the checked state of flat toggle buttons with the accent.
    let mut child = tabs.first_child();
    while let Some(tab) = child {
        tab.add_css_class("tupai-flat");
        child = tab.next_sibling();
    }
    system.append(&label("Reading system details…", Some("tupai-dim")));

    // Settings constructs every page at startup. Wait until About is shown.
    refresh.connect_clicked(move |button| {
        let (system, details, button) = (system.clone(), details.clone(), button.clone());
        button.set_sensitive(false);
        button.set_label("Refreshing…");
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(probe::probe).await;
            clear(&system);
            clear(&details);
            if let Ok(snapshot) = result {
                system_cards(&system, &snapshot);
                hardware_cards(&details, &snapshot);
            } else {
                for target in [&system, &details] {
                    target.append(&label(
                        "Could not read system details. Try Refresh Hardware.",
                        Some("tupai-dim"),
                    ));
                }
            }
            button.set_label("Refresh Hardware");
            button.set_sensitive(true);
        });
    });
    page.connect_map(move |_| {
        if refresh.is_sensitive() {
            refresh.emit_clicked();
        }
    });
    page
}

fn clear(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn column() -> GtkBox {
    GtkBox::new(Orientation::Vertical, 12)
}

fn wrapped(text: &str, class: Option<&str>) -> gtk::Label {
    let value = label(text, class);
    value.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    value.set_halign(Align::Fill);
    value.set_hexpand(true);
    value
}

fn field(card: &TupaiCard, key: &str, value: &str) {
    if value.is_empty() {
        return;
    }
    let line = row(12);
    line.set_halign(Align::Fill);
    let name = label(key, Some("tupai-dim"));
    name.set_width_chars(15);
    name.set_max_width_chars(15);
    name.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    name.set_valign(Align::Start);
    let value = wrapped(value, Some("tupai-value"));
    value.set_selectable(true);
    line.append(&name);
    line.append(&value);
    card.add(&line);
}

fn optional(card: &TupaiCard, key: &str, value: &Option<String>) {
    if let Some(value) = value {
        field(card, key, value);
    }
}

fn hero(title: &str, subtitle: &str, icons: &[Icon]) -> TupaiCard {
    let panel = TupaiCard::new();
    let line = row(16);
    line.set_halign(Align::Fill);
    let theme = gtk::IconTheme::for_display(&line.display());
    let logo = icons.iter().find_map(|icon| match icon {
        Icon::File(path) => Some(Image::from_file(path)),
        Icon::Theme(name) if theme.has_icon(name) => Some(tupai::app_icons::image(name, 64)),
        Icon::Theme(name) if name == probe::LOGO => {
            let bytes = glib::Bytes::from_static(include_bytes!(
                "../../../assets/icons/tupaicons/scalable/apps-color/delima-logo.svg"
            ));
            Some(Image::from_gicon(&gio::BytesIcon::new(&bytes)))
        }
        _ => None,
    });
    if let Some(logo) = logo {
        logo.set_pixel_size(64);
        line.append(&logo);
    } else {
        let badge = gtk::Label::new(Some("OS"));
        badge.add_css_class("tupai-card");
        badge.add_css_class("tupai-card-title");
        badge.set_size_request(60, 60);
        badge.set_valign(Align::Center);
        line.append(&badge);
    }
    let text = GtkBox::new(Orientation::Vertical, 4);
    text.set_valign(Align::Center);
    text.append(&wrapped(title, Some("tupai-h1")));
    if !subtitle.is_empty() {
        text.append(&wrapped(subtitle, Some("tupai-dim")));
    }
    line.append(&text);
    panel.add(&line);
    panel
}

fn desktop() -> GtkBox {
    let page = column();
    let hero = hero(
        "DELIMA Desktop Environment (DE5)",
        &format!("Version {}", probe::VERSION),
        &[Icon::Theme(probe::LOGO.into())],
    );
    page.append(hero.widget());
    let components = card("Core Components", None);
    for &(key, value) in probe::COMPONENTS {
        field(&components, key, value);
    }
    page.append(components.widget());
    let themes = card("Desktop Themes", None);
    field(&themes, "Sound theme", "Sleepy Fox");
    field(&themes, "Icon theme", "Tupaicons");
    page.append(themes.widget());
    let project = card("Project", None);
    field(&project, "License", "MIT OR Apache-2.0");
    let link = gtk::LinkButton::with_label("https://github.com/bknsehan/delima", "View Repository");
    link.set_halign(Align::Start);
    project.add(&link);
    page.append(project.widget());
    page
}

fn size(value: Option<u64>) -> String {
    match value {
        None => String::new(),
        Some(0) => "0 B".into(),
        Some(n) if n >= 1 << 30 => format!("{:.2} GiB", n as f64 / 1073741824.),
        Some(n) => format!("{:.1} MiB", n as f64 / 1048576.),
    }
}

fn gpu_name(g: &Gpu) -> &str {
    g.name
        .as_deref()
        .or(g.pci.as_deref())
        .or(g.driver.as_deref())
        .unwrap_or(&g.card)
}

fn system_cards(page: &GtkBox, s: &System) {
    let distro =
        s.os.get("PRETTY_NAME")
            .or_else(|| s.os.get("NAME"))
            .map_or("Linux", String::as_str);
    let subtitle =
        s.os.get("BUILD_ID")
            .map(|id| format!("Build {id}"))
            .or_else(|| s.os.get("VERSION_ID").map(|id| format!("Version {id}")))
            .unwrap_or_default();
    let os = hero(distro, &subtitle, &s.icons);
    let specs = card("System Specs", None);
    let uptime = s
        .uptime
        .map(|t| format!("{}d {}h {}m", t / 86400, t / 3600 % 24, t / 60 % 60));
    let session = match s.session.as_deref() {
        Some("wayland") => "Wayland",
        Some("x11") => "X11",
        other => other.unwrap_or_default(),
    };
    let desktop = s.desktop.as_deref().unwrap_or_default();
    let ram = size(s.memory.total);
    let mut summary = format!("{distro}\nDELIMA {}", probe::VERSION);
    for (panel, rows) in [
        (
            &os,
            vec![
                ("Kernel", s.kernel.as_deref()),
                ("Architecture", s.arch.as_deref()),
                ("Hostname", s.hostname.as_deref()),
                ("Uptime", uptime.as_deref()),
                ("Session", Some(session)),
                (
                    "Desktop",
                    Some(if desktop.eq_ignore_ascii_case("delima") {
                        "DELIMA"
                    } else {
                        desktop
                    }),
                ),
                ("Init", s.init.as_deref()),
            ],
        ),
        (
            &specs,
            vec![
                ("Device", Some(s.device.as_str())),
                ("Motherboard", Some(s.board.as_str())),
                ("Memory", Some(ram.as_str())),
                ("Processor", s.cpu.model.as_deref()),
                ("Graphics", s.graphics.first().map(gpu_name)),
            ],
        ),
    ] {
        for (key, value) in rows {
            if let Some(value) = value.filter(|s| !s.is_empty()) {
                field(panel, key, value);
                summary.push_str(&format!("\n{key}: {value}"));
            }
        }
        page.append(panel.widget());
    }
    let actions = row(10);
    let copy = Button::with_label("Copy System Summary");
    let status = label("", Some("tupai-dim"));
    actions.append(&copy);
    actions.append(&status);
    copy.connect_clicked(move |button| {
        button.clipboard().set_text(&summary);
        status.set_text("Copied");
    });
    specs.add(&actions);
}

fn hardware_cards(page: &GtkBox, s: &System) {
    let c = &s.cpu;
    let cpu = card("Processor", None);
    field(&cpu, "Model", c.model.as_deref().unwrap_or("Unavailable"));
    optional(&cpu, "Vendor", &c.vendor);
    optional(&cpu, "Architecture", &s.arch);
    for (key, value) in ["Family", "Model ID", "Stepping"]
        .into_iter()
        .zip(&c.signature)
    {
        optional(&cpu, key, value);
    }
    for (key, count) in [
        ("Packages", c.packages),
        ("Cores", c.cores),
        ("Threads", (c.threads > 0).then_some(c.threads)),
    ] {
        if let Some(count) = count {
            field(&cpu, key, &count.to_string());
        }
    }
    for (key, mhz) in ["Current clock", "Minimum clock", "Maximum clock"]
        .into_iter()
        .zip(c.clocks)
    {
        if let Some(mhz) = mhz {
            field(&cpu, key, &format!("{mhz:.1} MHz"));
        }
    }
    optional(&cpu, "Scaling driver", &c.driver);
    optional(&cpu, "Governor", &c.governor);
    for (level, capacity) in &c.cache {
        field(&cpu, &format!("{level} cache"), capacity);
    }
    field(&cpu, "Instructions", &c.flags);
    page.append(cpu.widget());
    let m = &s.memory;
    let mem = card("Memory", None);
    for (key, bytes) in [
        ("Total", m.total),
        ("Available", m.available),
        ("Swap total", m.swap),
        ("Swap free", m.swap_free),
    ] {
        field(&mem, key, &size(bytes));
    }
    if m.total.is_none() {
        mem.add(&label("Memory information unavailable.", Some("tupai-dim")));
    }
    page.append(mem.widget());

    if s.graphics.is_empty() {
        page.append(card("Graphics", Some("No DRM adapters detected.")).widget());
    }
    for gpu in &s.graphics {
        page.append(graphics_card(gpu).widget());
    }

    // Launch graphics utilities only when Hardware is actually visible.
    // Each snapshot owns its result slot, so a late result cannot overwrite a refresh.
    let slot = column();
    let started = std::cell::Cell::new(false);
    slot.connect_map(move |slot| {
        if started.replace(true) {
            return;
        }
        let slot = slot.downgrade();
        glib::spawn_future_local(async move {
            if let Ok(rows) = gio::spawn_blocking(probe::renderers).await
                && !rows.is_empty()
                && let Some(slot) = slot.upgrade()
            {
                let render = card("Graphics APIs", None);
                for (key, value) in rows {
                    field(&render, key, &value);
                }
                slot.append(render.widget());
            }
        });
    });
    page.append(&slot);
}

fn graphics_card(g: &Gpu) -> TupaiCard {
    let panel = card(&format!("Graphics · {}", g.card), None);
    field(&panel, "Adapter", gpu_name(g));
    optional(&panel, "Kernel driver", &g.driver);
    optional(&panel, "PCI ID", &g.pci);
    optional(&panel, "Subsystem", &g.subsystem);
    optional(&panel, "Revision", &g.revision);
    optional(&panel, "PCIe speed", &g.speed);
    if let Some(width) = &g.width {
        field(&panel, "PCIe width", &format!("×{width}"));
    }
    field(&panel, "VRAM total", &size(g.vram));
    field(&panel, "VRAM used", &size(g.used));
    for (sensor, temp) in &g.temperatures {
        field(&panel, "Temperature", &format!("{temp:.1} °C · {sensor}"));
    }
    if let Some(busy) = g.busy {
        field(&panel, "GPU busy", &format!("{busy}%"));
    }
    panel
}
