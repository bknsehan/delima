//! Language & Input page: keyboard layouts, compose key, IME status, region &
//! 24-hour clock, pointer/touchpad speed, and pen tablet orientation.
//!
//! Keyboard/pointer settings communicate live with `delima-compositor` via
//! [`CompositorBridge`] (`RequestInputConfig` / `ApplyInputConfig` /
//! `SwitchKeyboardLayout`). The 24-hour clock switch writes directly through
//! [`ThemeManager::set_clock_24h`] so the shell clock updates live.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use delima_ipc::InputConfigRecord;
use delima_settings::ipc::{BridgeStatus, CompositorBridge, fallback_input_config};
use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Button, DropDown, Entry, Label, Orientation, Scale, SpinButton};
use tupai::i18n::{self, tr, tr_args};
use tupai::{ThemeManager, TupaiCard, TupaiSwitch, style};

use crate::ui::{card, heading, key_value, label, padded, row};

/// Compose key options matching `delima-compositor`'s `input.conf` keys.
const COMPOSE_OPTIONS: [(&str, &str); 7] = [
    ("input.compose.none", "none"),
    ("input.compose.ralt", "ralt"),
    ("input.compose.caps", "caps"),
    ("input.compose.menu", "menu"),
    ("input.compose.lwin", "lwin"),
    ("input.compose.rwin", "rwin"),
    ("input.compose.scroll", "scroll"),
];

/// Languages offered by the Settings language selector.
const LANGUAGE_CODES: [&str; 3] = ["en", "id", "es"];
/// Catalog keys naming each offered language (endonyms in every catalog).
const LANGUAGE_KEYS: [&str; 3] = ["language.en", "language.id", "language.es"];

/// Popular layouts shown first in the quick-add dropdown.
const POPULAR_LAYOUT_CODES: [&str; 15] = [
    "us", "id", "gb", "de", "fr", "jp", "kr", "cn", "ara", "es", "pt", "it", "nl", "ru", "ar",
];

/// Comprehensive fallback list when `/usr/share/X11/xkb/rules/evdev.lst` is
/// absent or unreadable.
const FALLBACK_LAYOUTS: [(&str, &str); 31] = [
    ("us", "English (US)"),
    ("gb", "English (UK)"),
    ("id", "Indonesian"),
    ("de", "German"),
    ("fr", "French"),
    ("es", "Spanish"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("nl", "Dutch"),
    ("ru", "Russian"),
    ("jp", "Japanese"),
    ("kr", "Korean"),
    ("cn", "Chinese"),
    ("ara", "Arabic"),
    ("ar", "Arabic (Algeria)"),
    ("in", "Indian"),
    ("tr", "Turkish"),
    ("pl", "Polish"),
    ("se", "Swedish"),
    ("no", "Norwegian"),
    ("dk", "Danish"),
    ("fi", "Finnish"),
    ("cz", "Czech"),
    ("sk", "Slovak"),
    ("hu", "Hungarian"),
    ("ro", "Romanian"),
    ("gr", "Greek"),
    ("il", "Hebrew"),
    ("th", "Thai"),
    ("ua", "Ukrainian"),
    ("vn", "Vietnamese"),
];

/// Default path to the installed XKB layout catalog.
const EVDEV_LST_PATH: &str = "/usr/share/X11/xkb/rules/evdev.lst";

/// Builds the Language & Input page.
pub(crate) fn build(theme: &ThemeManager, bridge: &CompositorBridge) -> GtkBox {
    build_page(theme, bridge, false)
}
pub(crate) fn pointer(theme: &ThemeManager, bridge: &CompositorBridge) -> GtkBox {
    build_page(theme, bridge, true)
}
fn build_page(theme: &ThemeManager, bridge: &CompositorBridge, mouse: bool) -> GtkBox {
    let page = padded();
    populate_page(&page, theme, bridge, mouse);
    page
}

/// Builds (or rebuilds after a language switch) the page contents in `page`.
fn populate_page(page: &GtkBox, theme: &ThemeManager, bridge: &CompositorBridge, mouse: bool) {
    clear_box(page);
    let subtitle = if mouse {
        "Pointer speed, touchpad gestures and pen tablet.".to_string()
    } else {
        tr("input.subtitle")
    };
    heading(page, &subtitle);

    let state = Rc::new(InputPage::new(bridge.clone()));
    page.append(state.banner_card.widget());
    if mouse {
        page.append(state.pointer_card.widget());
    } else {
        page.append(state.keyboard_card.widget());
        page.append(ime_card().widget());
        let on_language_changed: Rc<dyn Fn()> = {
            let weak = page.downgrade();
            let theme = theme.clone();
            let bridge = bridge.clone();
            Rc::new(move || {
                let weak = weak.clone();
                let theme = theme.clone();
                let bridge = bridge.clone();
                gtk::glib::idle_add_local_once(move || {
                    if let Some(page) = weak.upgrade() {
                        populate_page(&page, &theme, &bridge, false);
                    }
                });
            })
        };
        page.append(region_clock_card(theme, on_language_changed).widget());
    }

    state.refresh_from_bridge();
    if bridge.is_live() {
        bridge.request_input_config();
    }

    {
        let state = Rc::clone(&state);
        bridge.connect_input_changed(move || {
            state.refresh_from_bridge();
        });
    }
    {
        let state = Rc::clone(&state);
        bridge.connect_layout_changed(move || {
            state.sync_active_layout_from_bridge();
        });
    }
    {
        let state = Rc::clone(&state);
        bridge.connect_status_changed(move |_| {
            state.refresh_from_bridge();
        });
    }
}

struct InputPage {
    bridge: CompositorBridge,
    banner_card: TupaiCard,
    banner_label: Label,
    keyboard_card: TupaiCard,
    layout_list_box: GtkBox,
    next_layout_btn: Button,
    preset_dropdown: DropDown,
    add_preset_btn: Button,
    custom_code_entry: Entry,
    custom_variant_entry: Entry,
    add_custom_btn: Button,
    compose_dropdown: DropDown,
    delay_spin: SpinButton,
    rate_spin: SpinButton,
    keyboard_status: Label,
    pointer_card: TupaiCard,
    pointer_scale: Scale,
    pointer_value: Label,
    touchpad_scale: Scale,
    touchpad_value: Label,
    natural_scroll_switch: TupaiSwitch,
    tap_to_click_switch: TupaiSwitch,
    tablet_left_handed_switch: TupaiSwitch,
    alt_drag_switch: TupaiSwitch,
    apply_btn: Button,
    refresh_btn: Button,
    pointer_status: Label,
    record: RefCell<InputConfigRecord>,
    syncing: Cell<bool>,
    /// Last `(layouts, variants, active_layout)` rendered into
    /// `layout_list_box`; identical refreshes skip rebuilding the list.
    rendered_layouts: RefCell<(String, String, usize)>,
    /// Layout codes backing `preset_dropdown`, aligned with its rows.
    layout_choices: Rc<RefCell<Vec<(String, String)>>>,
    /// True once the controls were populated from the first record.
    populated: Cell<bool>,
}

impl InputPage {
    fn new(bridge: CompositorBridge) -> Self {
        let banner_card = card(&tr("input.banner.title"), None);
        let banner_label = label("", Some("tupai-caption"));
        banner_card.add(&banner_label);

        let keyboard_card = card(
            &tr("input.keyboard.title"),
            Some(&tr("input.keyboard.subtitle")),
        );
        let layout_list_box = GtkBox::new(Orientation::Vertical, 6);
        keyboard_card.add(&layout_list_box);

        let switch_row = row(8);
        let next_layout_btn = Button::with_label(&tr("input.next_layout"));
        next_layout_btn.add_css_class(style::SECONDARY);
        switch_row.append(&next_layout_btn);
        keyboard_card.add(&switch_row);

        let add_section = GtkBox::new(Orientation::Vertical, 6);
        add_section.append(&label(&tr("input.add_layout"), Some("tupai-caption")));
        let preset_row = row(8);
        let available_layouts = available_layouts();
        let preset_labels: Vec<String> = available_layouts
            .iter()
            .map(|(code, name)| format!("{code} — {name}"))
            .collect();
        let preset_label_refs: Vec<&str> = preset_labels.iter().map(String::as_str).collect();
        let preset_dropdown = DropDown::from_strings(&preset_label_refs);
        preset_row.append(&preset_dropdown);
        let add_preset_btn = Button::with_label(&tr("input.add_preset"));
        add_preset_btn.add_css_class(style::SECONDARY);
        preset_row.append(&add_preset_btn);
        add_section.append(&preset_row);

        let custom_row = row(8);
        let custom_code_entry = Entry::new();
        custom_code_entry.set_placeholder_text(Some(&tr("input.xkb_code_placeholder")));
        custom_code_entry.set_width_chars(16);
        custom_row.append(&custom_code_entry);

        let custom_variant_entry = Entry::new();
        custom_variant_entry.set_placeholder_text(Some(&tr("input.variant_placeholder")));
        custom_variant_entry.set_width_chars(16);
        custom_row.append(&custom_variant_entry);

        let add_custom_btn = Button::with_label(&tr("input.add_custom"));
        add_custom_btn.add_css_class(style::FLAT);
        custom_row.append(&add_custom_btn);
        add_section.append(&custom_row);
        keyboard_card.add(&add_section);

        let compose_box = GtkBox::new(Orientation::Vertical, 4);
        compose_box.append(&label(&tr("input.compose_key"), Some("tupai-caption")));
        let compose_labels: Vec<String> = COMPOSE_OPTIONS
            .iter()
            .map(|(key, _)| tr(key))
            .collect();
        let compose_label_refs: Vec<&str> = compose_labels.iter().map(String::as_str).collect();
        let compose_dropdown = DropDown::from_strings(&compose_label_refs);
        compose_dropdown.set_halign(Align::Start);
        compose_box.append(&compose_dropdown);
        keyboard_card.add(&compose_box);

        let repeat_row = row(12);
        repeat_row.append(&label(&tr("input.repeat_delay"), Some("tupai-popover-key")));
        let delay_spin = SpinButton::with_range(1.0, 5000.0, 25.0);
        delay_spin.set_digits(0);
        delay_spin.set_width_chars(5);
        repeat_row.append(&delay_spin);

        repeat_row.append(&label(&tr("input.repeat_rate"), Some("tupai-popover-key")));
        let rate_spin = SpinButton::with_range(1.0, 200.0, 1.0);
        rate_spin.set_digits(0);
        rate_spin.set_width_chars(4);
        repeat_row.append(&rate_spin);
        keyboard_card.add(&repeat_row);

        let keyboard_status = label("", Some("tupai-caption"));
        keyboard_card.add(&keyboard_status);

        let pointer_card = card(
            "Mouse, Touchpad & Pen Tablet",
            Some(
                "Pointer/touchpad acceleration, touchpad gestures, and pen tablet orientation. \
                 wl_touch and zwp_tablet_manager_v2 (pressure, tilt, eraser) plus bottom-edge \
                 swipe up are active in delima-compositor.",
            ),
        );

        let (pointer_section, pointer_value, pointer_scale) = speed_slider("Pointer Speed");
        pointer_card.add(&pointer_section);

        let (touchpad_section, touchpad_value, touchpad_scale) = speed_slider("Touchpad Speed");
        pointer_card.add(&touchpad_section);

        let (natural_row, natural_scroll_switch) = switch_row_widget("Natural Scrolling");
        pointer_card.add(&natural_row);

        let (tap_row, tap_to_click_switch) = switch_row_widget("Tap to Click");
        pointer_card.add(&tap_row);

        let (tablet_row, tablet_left_handed_switch) =
            switch_row_widget("Pen Tablet Left-Handed Mode");
        pointer_card.add(&tablet_row);

        let (alt_drag_row, alt_drag_switch) =
            switch_row_widget("Alt + Drag Window Move / Resize");
        pointer_card.add(&alt_drag_row);
        pointer_card.add(&label(
            "Hold Alt and left-drag anywhere on a window to move it, or right-drag to resize. Automatically paused in fullscreen X11 games.",
            Some("tupai-caption"),
        ));

        let actions = row(8);
        let apply_btn = Button::with_label("Apply Input Settings");
        apply_btn.add_css_class(style::PRIMARY);
        let refresh_btn = Button::with_label("Refresh");
        refresh_btn.add_css_class(style::SECONDARY);
        actions.append(&apply_btn);
        actions.append(&refresh_btn);
        pointer_card.add(&actions);

        let pointer_status = label("", Some("tupai-caption"));
        pointer_card.add(&pointer_status);

        let layout_choices = Rc::new(RefCell::new(available_layouts));
        Self {
            bridge,
            banner_card,
            banner_label,
            keyboard_card,
            layout_list_box,
            next_layout_btn,
            preset_dropdown,
            add_preset_btn,
            custom_code_entry,
            custom_variant_entry,
            add_custom_btn,
            compose_dropdown,
            delay_spin,
            rate_spin,
            keyboard_status,
            pointer_card,
            pointer_scale,
            pointer_value,
            touchpad_scale,
            touchpad_value,
            natural_scroll_switch,
            tap_to_click_switch,
            tablet_left_handed_switch,
            alt_drag_switch,
            apply_btn,
            refresh_btn,
            pointer_status,
            record: RefCell::new(fallback_input_config()),
            syncing: Cell::new(false),
            rendered_layouts: RefCell::new((String::new(), String::new(), usize::MAX)),
            layout_choices,
            populated: Cell::new(false),
        }
    }

    fn refresh_from_bridge(self: &Rc<Self>) {
        let status = self.bridge.status();
        self.banner_label.set_label(&match status {
            BridgeStatus::Connected => tr("input.banner.connected"),
            BridgeStatus::Mocked => tr("input.banner.mocked"),
            BridgeStatus::Disconnected => tr("input.banner.disconnected"),
        });
        self.banner_card
            .widget()
            .set_visible(banner_visible(status));

        let rec = if self.bridge.is_live() {
            self.bridge
                .input_config()
                .unwrap_or_else(fallback_input_config)
        } else {
            fallback_input_config()
        };
        let unchanged = self.populated.get() && *self.record.borrow() == rec;
        *self.record.borrow_mut() = rec.clone();
        if !unchanged {
            self.populate_from_record(&rec);
            self.populated.set(true);
        }
        self.wire_actions_once();
    }

    fn sync_active_layout_from_bridge(self: &Rc<Self>) {
        let Some(layout_state) = self.bridge.keyboard_layout() else {
            return;
        };
        let mut rec = self.record.borrow().clone();
        rec.active_layout = layout_state.active;
        *self.record.borrow_mut() = rec.clone();
        self.render_layout_list(&rec);
        self.keyboard_status.set_label(&tr_args(
            "input.active_layout_status",
            &[("name", &layout_state.name), ("code", &layout_state.code)],
        ));
    }

    fn populate_from_record(self: &Rc<Self>, rec: &InputConfigRecord) {
        self.syncing.set(true);
        let live = self.bridge.is_live();

        self.render_layout_list(rec);
        let layout_count = parse_layout_pairs(&rec.layouts, &rec.variants).len();
        self.next_layout_btn.set_sensitive(live && layout_count > 1);
        self.preset_dropdown.set_sensitive(live);
        self.add_preset_btn.set_sensitive(live);
        self.custom_code_entry.set_sensitive(live);
        self.custom_variant_entry.set_sensitive(live);
        self.add_custom_btn.set_sensitive(live);

        let compose_idx = COMPOSE_OPTIONS
            .iter()
            .position(|(_, key)| *key == rec.compose_key.as_str())
            .unwrap_or(0);
        self.compose_dropdown.set_selected(compose_idx as u32);
        self.compose_dropdown.set_sensitive(live);

        self.delay_spin.set_value(f64::from(rec.repeat_delay));
        self.delay_spin.set_sensitive(live);
        self.rate_spin.set_value(f64::from(rec.repeat_rate));
        self.rate_spin.set_sensitive(live);

        self.pointer_scale.set_value(rec.pointer_speed);
        self.pointer_value
            .set_label(&format_speed(rec.pointer_speed));
        self.pointer_scale.set_sensitive(live);

        self.touchpad_scale.set_value(rec.touchpad_speed);
        self.touchpad_value
            .set_label(&format_speed(rec.touchpad_speed));
        self.touchpad_scale.set_sensitive(live);

        self.natural_scroll_switch.set_active(rec.natural_scroll);
        self.natural_scroll_switch.widget().set_sensitive(live);

        self.tap_to_click_switch.set_active(rec.tap_to_click);
        self.tap_to_click_switch.widget().set_sensitive(live);

        self.tablet_left_handed_switch
            .set_active(rec.tablet_left_handed);
        self.tablet_left_handed_switch.widget().set_sensitive(live);

        self.alt_drag_switch.set_active(rec.alt_drag);
        self.alt_drag_switch.widget().set_sensitive(live);

        self.apply_btn.set_sensitive(live);

        if !live {
            self.pointer_status.set_label(match self.bridge.status() {
                BridgeStatus::Mocked => "Mocked run: input writes are disabled.",
                BridgeStatus::Disconnected => {
                    "Read-only fallback: launch inside delima-compositor to apply changes."
                }
                BridgeStatus::Connected => "",
            });
        } else if self.pointer_status.text().contains("Read-only")
            || self.pointer_status.text().contains("Mocked")
        {
            self.pointer_status.set_label("");
        }

        self.syncing.set(false);
    }

    fn render_layout_list(self: &Rc<Self>, rec: &InputConfigRecord) {
        let active = rec.active_layout.min(
            parse_layout_pairs(&rec.layouts, &rec.variants)
                .len()
                .saturating_sub(1),
        );
        {
            let mut rendered = self.rendered_layouts.borrow_mut();
            if *rendered == (rec.layouts.clone(), rec.variants.clone(), active) {
                return;
            }
            *rendered = (rec.layouts.clone(), rec.variants.clone(), active);
        }
        clear_box(&self.layout_list_box);
        let pairs = parse_layout_pairs(&rec.layouts, &rec.variants);
        let live = self.bridge.is_live();
        let can_remove = pairs.len() > 1;

        for (index, (code, variant)) in pairs.iter().enumerate() {
            let is_active = index == rec.active_layout.min(pairs.len().saturating_sub(1));
            let row_box = GtkBox::new(Orientation::Horizontal, 8);
            row_box.add_css_class("tupai-card");

            let text_col = GtkBox::new(Orientation::Vertical, 2);
            text_col.set_hexpand(true);
            let display_name = layout_display_name(code);
            let title = if variant.is_empty() {
                format!("{display_name} ({code})")
            } else {
                format!("{display_name} ({code} · {variant})")
            };
            text_col.append(&label(&title, Some("tupai-value")));
            text_col.append(&label(
                &tr(if is_active {
                    "input.layout_active"
                } else {
                    "input.layout_configured"
                }),
                Some("tupai-caption"),
            ));
            row_box.append(&text_col);

            let activate_btn = Button::with_label(&tr(if is_active {
                "input.layout_active_btn"
            } else {
                "input.layout_activate_btn"
            }));
            activate_btn.set_valign(Align::Center);
            if is_active {
                activate_btn.add_css_class(style::PRIMARY);
            } else {
                activate_btn.add_css_class(style::SECONDARY);
            }
            activate_btn.set_sensitive(live && !is_active);
            {
                let this = Rc::clone(self);
                activate_btn.connect_clicked(move |_| {
                    this.set_active_layout(index);
                });
            }
            row_box.append(&activate_btn);

            let remove_btn = Button::with_label(&tr("input.layout_remove_btn"));
            remove_btn.set_valign(Align::Center);
            remove_btn.add_css_class(style::DESTRUCTIVE);
            remove_btn.set_sensitive(live && can_remove);
            if !can_remove {
                remove_btn.set_tooltip_text(Some(&tr("input.layout_remove_tooltip")));
            }
            {
                let this = Rc::clone(self);
                remove_btn.connect_clicked(move |_| {
                    this.remove_layout(index);
                });
            }
            row_box.append(&remove_btn);

            self.layout_list_box.append(&row_box);
        }
    }

    fn wire_actions_once(self: &Rc<Self>) {
        if self.apply_btn.tooltip_text().is_some() {
            return;
        }
        self.apply_btn
            .set_tooltip_text(Some(&tr("input.apply_tooltip")));
        self.refresh_btn
            .set_tooltip_text(Some("Re-query current input configuration from compositor"));

        {
            let this = Rc::clone(self);
            self.next_layout_btn.connect_clicked(move |_| {
                if this.bridge.switch_keyboard_layout() {
                    this.keyboard_status
                        .set_label(&tr("input.switched_next"));
                }
            });
        }

        {
            let this = Rc::clone(self);
            self.add_preset_btn.connect_clicked(move |_| {
                let idx = this.preset_dropdown.selected() as usize;
                let code = this
                    .layout_choices
                    .borrow()
                    .get(idx)
                    .map(|(code, _)| code.clone());
                if let Some(code) = code {
                    this.add_layout(&code, "");
                }
            });
        }

        {
            let this = Rc::clone(self);
            self.add_custom_btn.connect_clicked(move |_| {
                let code = this.custom_code_entry.text().trim().to_string();
                let variant = this.custom_variant_entry.text().trim().to_string();
                if code.is_empty() || code.contains([',', ' ']) {
                    this.custom_code_entry.add_css_class("tupai-invalid");
                    this.keyboard_status
                        .set_label(&tr("input.invalid_xkb_code"));
                    return;
                }
                this.custom_code_entry.remove_css_class("tupai-invalid");
                this.add_layout(&code, &variant);
                this.custom_code_entry.set_text("");
                this.custom_variant_entry.set_text("");
            });
        }

        {
            let this = Rc::clone(self);
            self.compose_dropdown.connect_selected_notify(move |dd| {
                if this.syncing.get() || !this.bridge.is_live() {
                    return;
                }
                if let Some((_, key)) = COMPOSE_OPTIONS.get(dd.selected() as usize) {
                    this.update_and_apply(|rec| rec.compose_key = (*key).to_string());
                }
            });
        }

        {
            let this = Rc::clone(self);
            self.delay_spin.connect_value_changed(move |spin| {
                if this.syncing.get() || !this.bridge.is_live() {
                    return;
                }
                let val = spin.value().round().clamp(1.0, 5000.0) as u32;
                this.update_and_apply(|rec| rec.repeat_delay = val);
            });
        }

        {
            let this = Rc::clone(self);
            self.rate_spin.connect_value_changed(move |spin| {
                if this.syncing.get() || !this.bridge.is_live() {
                    return;
                }
                let val = spin.value().round().clamp(1.0, 200.0) as u32;
                this.update_and_apply(|rec| rec.repeat_rate = val);
            });
        }

        {
            let this = Rc::clone(self);
            self.pointer_scale.connect_value_changed(move |scale| {
                let rounded = (scale.value() * 20.0).round() / 20.0;
                this.pointer_value.set_label(&format_speed(rounded));
                if this.syncing.get() || !this.bridge.is_live() {
                    return;
                }
                this.update_and_apply(|rec| rec.pointer_speed = rounded);
            });
        }

        {
            let this = Rc::clone(self);
            self.touchpad_scale.connect_value_changed(move |scale| {
                let rounded = (scale.value() * 20.0).round() / 20.0;
                this.touchpad_value.set_label(&format_speed(rounded));
                if this.syncing.get() || !this.bridge.is_live() {
                    return;
                }
                this.update_and_apply(|rec| rec.touchpad_speed = rounded);
            });
        }

        {
            let this = Rc::clone(self);
            self.natural_scroll_switch.connect_toggled(move |enabled| {
                if this.syncing.get() || !this.bridge.is_live() {
                    return;
                }
                this.update_and_apply(|rec| rec.natural_scroll = enabled);
            });
        }

        {
            let this = Rc::clone(self);
            self.tap_to_click_switch.connect_toggled(move |enabled| {
                if this.syncing.get() || !this.bridge.is_live() {
                    return;
                }
                this.update_and_apply(|rec| rec.tap_to_click = enabled);
            });
        }

        {
            let this = Rc::clone(self);
            self.tablet_left_handed_switch
                .connect_toggled(move |enabled| {
                    if this.syncing.get() || !this.bridge.is_live() {
                        return;
                    }
                    this.update_and_apply(|rec| rec.tablet_left_handed = enabled);
                });
        }

        {
            let this = Rc::clone(self);
            self.alt_drag_switch.connect_toggled(move |enabled| {
                if this.syncing.get() || !this.bridge.is_live() {
                    return;
                }
                this.update_and_apply(|rec| rec.alt_drag = enabled);
            });
        }

        {
            let this = Rc::clone(self);
            self.apply_btn.connect_clicked(move |_| {
                this.apply_current();
            });
        }

        {
            let this = Rc::clone(self);
            self.refresh_btn.connect_clicked(move |_| {
                if this.bridge.status() == BridgeStatus::Mocked {
                    this.pointer_status
                        .set_label("Mocked run: showing default input settings.");
                    return;
                }
                if !this.bridge.is_live() {
                    this.bridge.reconnect();
                }
                if this.bridge.request_input_config() {
                    this.pointer_status
                        .set_label("Requested current input configuration from compositor…");
                } else {
                    this.pointer_status.set_label(
                        "Compositor socket not reachable; showing read-only local fallback.",
                    );
                }
            });
        }
    }

    fn add_layout(self: &Rc<Self>, code: &str, variant: &str) {
        let mut pairs = {
            let rec = self.record.borrow();
            parse_layout_pairs(&rec.layouts, &rec.variants)
        };
        pairs.push((code.trim().to_string(), variant.trim().to_string()));
        let (layouts, variants) = join_layout_pairs(&pairs);
        self.update_and_apply(|rec| {
            rec.layouts = layouts;
            rec.variants = variants;
        });
        let updated = self.record.borrow().clone();
        self.render_layout_list(&updated);
        self.next_layout_btn
            .set_sensitive(self.bridge.is_live() && pairs.len() > 1);
    }

    fn remove_layout(self: &Rc<Self>, index: usize) {
        let mut pairs = {
            let rec = self.record.borrow();
            parse_layout_pairs(&rec.layouts, &rec.variants)
        };
        if pairs.len() <= 1 || index >= pairs.len() {
            return;
        }
        pairs.remove(index);
        let (layouts, variants) = join_layout_pairs(&pairs);
        self.update_and_apply(|rec| {
            rec.layouts = layouts;
            rec.variants = variants;
            if rec.active_layout >= pairs.len() {
                rec.active_layout = 0;
            }
        });
        let updated = self.record.borrow().clone();
        self.render_layout_list(&updated);
        self.next_layout_btn
            .set_sensitive(self.bridge.is_live() && pairs.len() > 1);
    }

    fn set_active_layout(self: &Rc<Self>, index: usize) {
        self.update_and_apply(|rec| rec.active_layout = index);
        let updated = self.record.borrow().clone();
        self.render_layout_list(&updated);
    }

    fn update_and_apply(&self, mutate: impl FnOnce(&mut InputConfigRecord)) {
        {
            let mut rec = self.record.borrow_mut();
            mutate(&mut rec);
        }
        self.apply_current();
    }

    fn apply_current(&self) {
        if !self.bridge.is_live() {
            return;
        }
        let rec = self.record.borrow().clone();
        if self.bridge.apply_input_config(rec) {
            self.keyboard_status
                .set_label(&tr("input.saved_live"));
            self.pointer_status
                .set_label("Saved to ~/.config/delima/input.conf and applied live.");
        } else {
            self.keyboard_status
                .set_label(&tr("input.apply_failed"));
            self.pointer_status
                .set_label("Failed to send ApplyInputConfig to compositor.");
        }
    }
}

/// IME / Multilingual Input Card probing `fcitx5`, `ibus`, and IM env vars.
fn ime_card() -> TupaiCard {
    let card = card(
        &tr("input.ime.title"),
        Some(&tr("input.ime.subtitle")),
    );
    let fcitx5 = delima_system::tool_available("fcitx5");
    let ibus = delima_system::tool_available("ibus");
    card.add(&key_value(
        &tr("input.ime.fcitx5"),
        &tr(if fcitx5 {
            "input.ime.installed_ready"
        } else {
            "input.ime.not_installed"
        }),
    ));
    card.add(&key_value(
        &tr("input.ime.ibus"),
        &tr(if ibus {
            "input.ime.installed"
        } else {
            "input.ime.not_installed"
        }),
    ));
    card.add(&key_value("GTK_IM_MODULE", &env_or_unset("GTK_IM_MODULE")));
    card.add(&key_value("QT_IM_MODULE", &env_or_unset("QT_IM_MODULE")));
    card
}

fn language_name(code: &str) -> String {
    match code {
        "en" => tr("language.en"),
        "id" => tr("language.id"),
        "es" => tr("language.es"),
        other => other.to_string(),
    }
}

fn active_language_label(code: &str) -> String {
    let name = language_name(code);
    tr_args("input.active_language", &[("language", &name)])
}

fn language_dropdown(active: &str) -> DropDown {
    let labels: Vec<String> = LANGUAGE_KEYS.iter().map(|key| tr(key)).collect();
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let dropdown = DropDown::from_strings(&refs);
    let index = LANGUAGE_CODES
        .iter()
        .position(|code| *code == active)
        .unwrap_or(0);
    dropdown.set_selected(index as u32);
    dropdown
}

/// Region & Clock Card with language selection, active language readout and
/// live 24-hour clock switch.
fn region_clock_card(theme: &ThemeManager, on_language_changed: Rc<dyn Fn()>) -> TupaiCard {
    let card = card(
        &tr("input.region.title"),
        Some(&tr("input.region.subtitle")),
    );
    let active_language = i18n::current_language();
    let language_row = GtkBox::new(Orientation::Horizontal, 10);
    let language_key = label(&tr("input.language"), Some("tupai-popover-key"));
    language_key.set_width_chars(22);
    language_row.append(&language_key);
    let dropdown = language_dropdown(&active_language);
    language_row.append(&dropdown);
    card.add(&language_row);
    let active_label = label(
        &active_language_label(&active_language),
        Some("tupai-caption"),
    );
    card.add(&active_label);
    {
        let active_label = active_label.clone();
        dropdown.connect_selected_notify(move |dropdown| {
            let Some(code) = LANGUAGE_CODES.get(dropdown.selected() as usize) else {
                return;
            };
            match i18n::write_locale_conf(code) {
                Ok(_) => {
                    let language = i18n::reload();
                    active_label.set_label(&active_language_label(&language));
                    on_language_changed();
                }
                Err(error) => {
                    let message = error.to_string();
                    active_label.set_label(&tr_args(
                        "input.locale_write_failed",
                        &[("error", &message)],
                    ));
                }
            }
        });
    }

    let line = GtkBox::new(Orientation::Horizontal, 8);
    line.set_halign(Align::Fill);
    let title = label(&tr("input.clock_24h"), None);
    title.set_wrap(false);
    title.set_hexpand(true);
    line.append(&title);
    let switch = TupaiSwitch::with_active(theme.clock_24h());
    line.append(switch.widget());
    card.add(&line);

    let hint = label(&clock_hint(theme.clock_24h()), Some("tupai-caption"));
    card.add(&hint);

    let syncing = Rc::new(Cell::new(false));
    {
        let theme = theme.clone();
        let hint = hint.clone();
        let syncing = syncing.clone();
        switch.connect_toggled(move |enabled| {
            if syncing.get() {
                return;
            }
            theme.set_clock_24h(enabled);
            hint.set_label(&clock_hint(enabled));
        });
    }
    let watched = theme.clone();
    theme.connect_appearance_changed(move || {
        let enabled = watched.clock_24h();
        hint.set_label(&clock_hint(enabled));
        if switch.is_active() == enabled {
            return;
        }
        syncing.set(true);
        switch.set_active(enabled);
        syncing.set(false);
    });
    card
}

fn clock_hint(clock_24h: bool) -> String {
    tr(if clock_24h {
        "input.clock_hint_24"
    } else {
        "input.clock_hint_12"
    })
}

fn env_or_unset(name: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|val| !val.trim().is_empty())
        .unwrap_or_else(|| tr("input.ime.unset"))
}

fn speed_slider(title: &str) -> (GtkBox, Label, Scale) {
    let section = GtkBox::new(Orientation::Vertical, 4);
    let header = row(8);
    header.append(&label(title, None));
    let readout = label("0.00", Some("tupai-caption"));
    header.append(&readout);
    section.append(&header);

    let scale = Scale::with_range(Orientation::Horizontal, -1.0, 1.0, 0.05);
    scale.set_value(0.0);
    scale.set_hexpand(true);
    scale.set_draw_value(false);
    section.append(&scale);
    (section, readout, scale)
}

fn switch_row_widget(title_text: &str) -> (GtkBox, TupaiSwitch) {
    let line = GtkBox::new(Orientation::Horizontal, 8);
    line.set_halign(Align::Fill);
    let title = label(title_text, None);
    title.set_wrap(false);
    title.set_hexpand(true);
    line.append(&title);
    let switch = TupaiSwitch::new();
    line.append(switch.widget());
    (line, switch)
}

fn format_speed(speed: f64) -> String {
    if speed.abs() < 0.005 {
        "0.00 (neutral)".to_string()
    } else {
        format!("{speed:+.2}")
    }
}

/// Parses comma-separated `layouts` and `variants` into aligned pairs.
pub(crate) fn parse_layout_pairs(layouts: &str, variants: &str) -> Vec<(String, String)> {
    let codes: Vec<String> = layouts
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let codes = if codes.is_empty() {
        vec!["us".to_string()]
    } else {
        codes
    };
    let vars: Vec<String> = variants.split(',').map(|s| s.trim().to_string()).collect();
    codes
        .into_iter()
        .enumerate()
        .map(|(i, code)| (code, vars.get(i).cloned().unwrap_or_default()))
        .collect()
}

/// Joins `(code, variant)` pairs back into `input.conf` comma-separated strings.
pub(crate) fn join_layout_pairs(pairs: &[(String, String)]) -> (String, String) {
    let layouts = pairs
        .iter()
        .map(|(code, _)| code.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let has_any_variant = pairs.iter().any(|(_, var)| !var.is_empty());
    let variants = if has_any_variant {
        pairs
            .iter()
            .map(|(_, var)| var.as_str())
            .collect::<Vec<_>>()
            .join(",")
    } else {
        String::new()
    };
    (layouts, variants)
}

fn layout_display_name(code: &str) -> &'static str {
    match code.trim().to_ascii_lowercase().as_str() {
        "us" => "English (US)",
        "id" => "Indonesian",
        "gb" => "English (UK)",
        "de" => "German",
        "fr" => "French",
        "jp" => "Japanese",
        "es" => "Spanish",
        "it" => "Italian",
        "pt" => "Portuguese",
        "ru" => "Russian",
        "kr" => "Korean",
        "cn" => "Chinese",
        "nl" => "Dutch",
        "se" => "Swedish",
        "pl" => "Polish",
        "ara" => "Arabic",
        "ar" => "Arabic (Algeria)",
        "tr" => "Turkish",
        "in" => "Indian",
        "gr" => "Greek",
        "il" => "Hebrew",
        "th" => "Thai",
        "ua" => "Ukrainian",
        "vn" => "Vietnamese",
        "cz" => "Czech",
        "dk" => "Danish",
        "fi" => "Finnish",
        "hu" => "Hungarian",
        "no" => "Norwegian",
        "ro" => "Romanian",
        "sk" => "Slovak",
        _ => "Custom Layout",
    }
}

/// All keyboard layouts available on this machine, popular codes first then
/// the rest alphabetically by code.
///
/// Reads the `! layout` section of `/usr/share/X11/xkb/rules/evdev.lst` so
/// every installed XKB layout appears in the dropdown; falls back to a static
/// list when that file is missing or unreadable.
fn available_layouts() -> Vec<(String, String)> {
    let path = std::env::var_os("DELIMA_EVDEV_LST")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(EVDEV_LST_PATH));
    let text = std::fs::read_to_string(&path).ok();
    let installed = text.as_deref().map(parse_evdev_layouts).unwrap_or_default();
    let source: Vec<(String, String)> = if installed.is_empty() {
        FALLBACK_LAYOUTS
            .iter()
            .map(|(code, name)| ((*code).to_string(), (*name).to_string()))
            .collect()
    } else {
        installed
    };
    order_layouts(source)
}

/// Parses the `! layout` section of `evdev.lst` into `(code, name)` pairs.
///
/// Stops at the next `!` section header and ignores malformed lines.
fn parse_evdev_layouts(text: &str) -> Vec<(String, String)> {
    let mut in_layout = false;
    let mut layouts: Vec<(String, String)> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('!') {
            in_layout = line.split_whitespace().nth(1) == Some("layout");
            continue;
        }
        if !in_layout {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(code) = parts.next() else {
            continue;
        };
        let name = parts.collect::<Vec<_>>().join(" ");
        if name.is_empty() || code.len() > 4 {
            continue;
        }
        layouts.push((code.to_string(), name));
    }
    layouts
}

/// Orders `layouts` with the popular presets first, then the remainder sorted
/// by code, removing duplicates.
fn order_layouts(layouts: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut popular = Vec::new();
    let mut rest = Vec::new();
    for (code, name) in layouts {
        if POPULAR_LAYOUT_CODES.contains(&code.as_str()) {
            popular.push((code, name));
        } else {
            rest.push((code, name));
        }
    }
    popular.sort_by_key(|(code, _)| {
        POPULAR_LAYOUT_CODES
            .iter()
            .position(|popular| *popular == code)
            .unwrap_or(usize::MAX)
    });
    rest.sort_by(|left, right| left.0.cmp(&right.0));
    let mut ordered = popular;
    ordered.extend(rest);
    ordered
}

/// Whether the backend notice is shown for a compositor bridge state.
fn banner_visible(status: BridgeStatus) -> bool {
    status != BridgeStatus::Connected
}

fn clear_box(container: &GtkBox) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    static I18N_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn i18n_lock() -> std::sync::MutexGuard<'static, ()> {
        I18N_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn english_lock() -> std::sync::MutexGuard<'static, ()> {
        let guard = i18n_lock();
        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::english());
        guard
    }

    fn temp_conf(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "delima-settings-input-{name}-{}-{unique}.conf",
            std::process::id()
        ))
    }

    #[test]
    fn evdev_lst_parses_only_the_layout_section() {
        let text = "\
! model\n  pc104   Generic 104\n! layout\n  us      English (US)\n  de      German\n  id      Indonesian (Latin)\n! variant\n  nodeadkeys  German no dead keys\n";
        let layouts = parse_evdev_layouts(text);
        assert_eq!(
            layouts,
            vec![
                ("us".to_string(), "English (US)".to_string()),
                ("de".to_string(), "German".to_string()),
                ("id".to_string(), "Indonesian (Latin)".to_string()),
            ]
        );
    }

    #[test]
    fn available_layouts_orders_popular_codes_first_and_falls_back() {
        let fallback = FALLBACK_LAYOUTS.len();
        assert!(fallback >= 25, "comprehensive fallback list required");
        let ordered = order_layouts(
            FALLBACK_LAYOUTS
                .iter()
                .map(|(code, name)| ((*code).to_string(), (*name).to_string()))
                .collect(),
        );
        let codes: Vec<&str> = ordered.iter().map(|(code, _)| code.as_str()).collect();
        assert_eq!(codes[0], "us");
        assert_eq!(codes[1], "id");
        assert_eq!(codes[2], "gb");
        let rest = &codes[POPULAR_LAYOUT_CODES.len()..];
        let mut sorted = rest.to_vec();
        sorted.sort_unstable();
        assert_eq!(rest, sorted, "non-popular layouts sort by code");
    }

    #[gtk::test]
    fn toggling_clock_switch_inside_scrolled_page_preserves_scroll_offset() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let _guard = english_lock();
        let conf = temp_conf("scroll");
        let theme = ThemeManager::install_with_path(conf.clone());
        let bridge = CompositorBridge::connect_to(PathBuf::from("/tmp/nonexistent-delima.sock"));
        let page = build(&theme, &bridge);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .build();
        scroller.set_child(Some(&page));
        if let Some(viewport) = scroller.child().and_downcast::<gtk::Viewport>() {
            viewport.set_scroll_to_focus(false);
        }
        let window = gtk::Window::new();
        window.set_default_size(520, 360);
        window.set_child(Some(&scroller));
        window.present();
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while (!page.is_mapped() || page.height() <= 0) && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let vadj = scroller.vadjustment();
        vadj.set_value(vadj.upper().max(100.0) / 2.0);
        let before = vadj.value();
        assert!(
            before > 0.0,
            "page must be scrollable: upper={}",
            vadj.upper()
        );

        fn find_switch(widget: &gtk::Widget) -> Option<gtk::Switch> {
            if let Some(sw) = widget.downcast_ref::<gtk::Switch>() {
                if sw.is_sensitive() {
                    return Some(sw.clone());
                }
            }
            let mut child = widget.first_child();
            while let Some(c) = child {
                if let Some(found) = find_switch(&c) {
                    return Some(found);
                }
                child = c.next_sibling();
            }
            None
        }
        // The 24-Hour Clock switch is the last sensitive switch on the page
        // (pointer-card switches are insensitive in the offline fallback).
        let switch = find_switch(page.upcast_ref()).expect("clock switch");
        let was = theme.clock_24h();
        switch.set_active(!was);
        assert_eq!(theme.clock_24h(), !was);
        assert_eq!(
            vadj.value(),
            before,
            "toggling a switch must not jump the scroll viewport"
        );
        window.close();
        let _ = std::fs::remove_file(conf);
    }

    #[test]
    fn layout_pairs_parse_and_round_trip() {
        let pairs = parse_layout_pairs("us,de,id", ",nodeadkeys");
        assert_eq!(
            pairs,
            vec![
                ("us".into(), String::new()),
                ("de".into(), "nodeadkeys".into()),
                ("id".into(), String::new()),
            ]
        );
        let (layouts, variants) = join_layout_pairs(&pairs);
        assert_eq!(layouts, "us,de,id");
        assert_eq!(variants, ",nodeadkeys,");

        // All-empty variants serialize to empty string cleanly.
        let plain = parse_layout_pairs("us,jp", "");
        assert_eq!(join_layout_pairs(&plain), ("us,jp".into(), String::new()));

        // Empty layouts fallback to "us".
        assert_eq!(
            parse_layout_pairs("", ""),
            vec![("us".into(), String::new())]
        );
    }

    #[gtk::test]
    fn region_clock_switch_binds_both_ways_to_theme_manager() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let _guard = english_lock();
        let path = temp_conf("clock");
        let theme = ThemeManager::install_with_path(path.clone());
        let card = region_clock_card(&theme, Rc::new(|| {}));

        fn find_switch(widget: &gtk::Widget) -> Option<gtk::Switch> {
            if let Some(sw) = widget.downcast_ref::<gtk::Switch>() {
                return Some(sw.clone());
            }
            let mut child = widget.first_child();
            while let Some(c) = child {
                if let Some(found) = find_switch(&c) {
                    return Some(found);
                }
                child = c.next_sibling();
            }
            None
        }

        let sw = find_switch(card.widget().upcast_ref()).expect("clock switch");
        assert!(!sw.is_active());
        assert!(!theme.clock_24h());

        sw.set_active(true);
        assert!(theme.clock_24h());
        assert!(tupai::load_appearance(&path).clock_24h);

        theme.set_clock_24h(false);
        assert!(!sw.is_active());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn input_banner_is_hidden_only_when_the_compositor_is_connected() {
        assert!(!banner_visible(BridgeStatus::Connected));
        assert!(banner_visible(BridgeStatus::Mocked));
        assert!(banner_visible(BridgeStatus::Disconnected));
    }

    #[gtk::test]
    fn input_banner_card_is_visible_in_the_offline_fallback() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let _guard = english_lock();
        let bridge = CompositorBridge::connect_to(PathBuf::from("/tmp/nonexistent-delima.sock"));
        let state = Rc::new(InputPage::new(bridge));
        state.refresh_from_bridge();
        assert!(state.banner_card.widget().is_visible());
        assert!(state.banner_label.text().contains("socket not reachable"));
    }

    #[gtk::test]
    fn input_page_builds_cleanly_offline() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let _guard = english_lock();
        let conf = temp_conf("page");
        let theme = ThemeManager::install_with_path(conf.clone());
        let bridge = CompositorBridge::connect_to(PathBuf::from("/tmp/nonexistent-delima.sock"));
        let widget = build(&theme, &bridge);
        assert!(widget.first_child().is_some());

        let window = gtk::Window::new();
        window.set_default_size(640, 520);
        window.set_child(Some(&widget));
        window.present();
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut rendered = false;
        while std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            if widget.is_mapped()
                && widget.width() > 0
                && let height = widget.height()
                && height > 0
            {
                let paintable = gtk::WidgetPaintable::new(Some(&widget));
                let snapshot = gtk::Snapshot::new();
                paintable.snapshot(&snapshot, f64::from(widget.width()), f64::from(height));
                if snapshot.to_node().is_some() {
                    rendered = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if widget.is_mapped() && widget.width() > 0 && widget.height() > 0 {
            assert!(rendered, "the page must produce a render node");
        }
        window.close();
        let _ = std::fs::remove_file(conf);
    }

    #[test]
    fn language_selector_labels_and_active_readout_translate() {
        let _guard = english_lock();
        let dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("locale")];
        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::load_from_dirs("id", &dirs));
        assert_eq!(language_name("id"), "Bahasa Indonesia");
        assert_eq!(active_language_label("id"), "Bahasa aktif: Bahasa Indonesia");
        assert_eq!(clock_hint(true), "Format 24 jam (mis. 14:30) — disinkronkan langsung melalui appearance.conf.");

        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::load_from_dirs("es", &dirs));
        assert_eq!(active_language_label("es"), "Idioma activo: Español");

        tupai::i18n::set_default_catalog(tupai::i18n::Catalog::english());
        assert_eq!(active_language_label("en"), "Active language: English");
    }

    #[gtk::test]
    fn language_dropdown_selects_the_active_language() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let _guard = english_lock();
        let dropdown = language_dropdown("id");
        assert_eq!(dropdown.selected(), 1);
        let dropdown = language_dropdown("es");
        assert_eq!(dropdown.selected(), 2);
        let dropdown = language_dropdown("en");
        assert_eq!(dropdown.selected(), 0);
    }
}
