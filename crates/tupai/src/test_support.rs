//! Shared helpers for the rendered Tupai tests.
//!
//! Only compiled for `cfg(test)`. The helpers present real widgets on the
//! active GDK display, snapshot them through GTK's own renderer and return
//! straight RGBA8 pixels so tests can assert on what the compositor would show.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use gtk::prelude::*;

use crate::css::theme_css;
use crate::theme::{AccentColor, Appearance, SurfaceMode};

thread_local! {
    /// One reusable provider per GTK test thread.
    static TEST_PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
}

/// Installs the complete Tupai stylesheet for `dark`/`mode` on the display.
pub(crate) fn install_theme(dark: bool, mode: SurfaceMode) {
    let display = gtk::gdk::Display::default().expect("rendered test needs a display");
    let css = theme_css(
        dark,
        mode,
        AccentColor::DELIMA,
        false,
        Appearance::DEFAULT_GLASS_OPACITY,
    );
    TEST_PROVIDER.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(provider) = slot.as_ref() {
            provider.load_from_string(&css);
            return;
        }
        let provider = gtk::CssProvider::new();
        provider.load_from_string(&css);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            // Above every other provider in the test binary.
            gtk::STYLE_PROVIDER_PRIORITY_USER + 20,
        );
        *slot = Some(provider);
    });
}

/// Pumps queued GTK work for one short tick.
pub(crate) fn settle() {
    let context = gtk::glib::MainContext::default();
    for _ in 0..4 {
        while context.pending() {
            let _ = context.iteration(false);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Pumps the main context until `predicate` is true or `timeout` elapses.
pub(crate) fn pump_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let context = gtk::glib::MainContext::default();
    let deadline = Instant::now() + timeout;
    while !predicate() {
        while context.pending() {
            let _ = context.iteration(false);
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Waits until `widget` is mapped and laid out, then settles one frame.
pub(crate) fn wait_for_layout(widget: &gtk::Widget) -> bool {
    let mapped = pump_until(
        || widget.is_mapped() && widget.width() > 0 && widget.height() > 0,
        Duration::from_secs(3),
    );
    if mapped {
        settle();
    }
    mapped
}

/// Renders an already laid-out widget, returning straight RGBA8 rows.
pub(crate) fn snapshot_widget(widget: &gtk::Widget) -> Option<(i32, i32, Vec<u8>)> {
    let (width, height) = (widget.width(), widget.height());
    if width <= 0 || height <= 0 {
        return None;
    }
    let paintable = gtk::WidgetPaintable::new(Some(widget));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
    let node = snapshot.to_node()?;

    let renderer = gtk::gsk::CairoRenderer::new();
    renderer
        .realize(None)
        .expect("a Cairo renderer always realizes without a surface");
    let texture = renderer.render_texture(
        &node,
        Some(&gtk::graphene::Rect::new(
            0.0,
            0.0,
            width as f32,
            height as f32,
        )),
    );
    renderer.unrealize();

    let stride = texture.width() as usize * 4;
    let mut data = vec![0u8; stride * texture.height() as usize];
    texture.download(&mut data, stride);
    let format = texture.format();
    let bgra = format == gtk::gdk::MemoryFormat::B8g8r8a8
        || format == gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied;
    let premultiplied = format == gtk::gdk::MemoryFormat::B8g8r8a8Premultiplied
        || format == gtk::gdk::MemoryFormat::R8g8b8a8Premultiplied;
    for pixel in data.as_chunks_mut::<4>().0 {
        if bgra {
            pixel.swap(0, 2);
        }
        if premultiplied && pixel[3] > 0 && pixel[3] < 255 {
            let alpha = u32::from(pixel[3]);
            for channel in &mut pixel[..3] {
                *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Some((width, height, data))
}

/// Reads one straight RGBA8 pixel.
pub(crate) fn pixel(data: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
    assert!(x >= 0 && y >= 0 && width > 0, "pixel out of range: {x},{y}");
    let width_usize = width as usize;
    let height = data.len() / (width_usize * 4);
    assert!(
        (x as usize) < width_usize && (y as usize) < height,
        "pixel {x},{y} outside {width_usize}x{height}"
    );
    let offset = (y as usize * width_usize + x as usize) * 4;
    [
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ]
}

/// Composites a straight RGBA8 pixel over an opaque background.
pub(crate) fn over(pixel: [u8; 4], background: [u8; 3]) -> [u8; 3] {
    let alpha = u32::from(pixel[3]);
    let mix = |channel: u8, backdrop: u8| -> u8 {
        ((u32::from(channel) * alpha + u32::from(backdrop) * (255 - alpha) + 127) / 255) as u8
    };
    [
        mix(pixel[0], background[0]),
        mix(pixel[1], background[1]),
        mix(pixel[2], background[2]),
    ]
}

/// Origin of `widget` in `target`'s coordinate space, rounded to pixels.
pub(crate) fn origin_in(widget: &gtk::Widget, target: &gtk::Widget) -> (i32, i32) {
    let point = widget
        .compute_point(target, &gtk::graphene::Point::new(0.0, 0.0))
        .expect("widgets share a toplevel");
    (point.x().round() as i32, point.y().round() as i32)
}

/// Asserts the rendered dialog geometry: internal body/footer seams are
/// square and opaque over any desktop contrast, exterior corners keep their
/// 8px transparent curve, and a visible footer stays fully opaque.
pub(crate) fn verify_dialog_chrome(
    dialog: &crate::dialog::TupaiDialog,
    dark: bool,
    mode: SurfaceMode,
    with_footer: bool,
    label: &str,
) {
    let window = dialog.window();
    let shell = window.child().expect("dialog shell");
    assert!(
        wait_for_layout(&shell),
        "{label}: dialog shell must be mapped and laid out"
    );
    let (width, height, data) = snapshot_widget(&shell).expect("a presented dialog shell renders");
    let body = dialog.content().upcast_ref::<gtk::Widget>();
    let (body_x, body_y) = origin_in(body, &shell);
    let (body_w, body_h) = (body.width(), body.height());

    // The body's top edge sits under the header: it must stay square and
    // opaque there in both footer states.
    let top_seam = pixel(&data, width, body_x + body_w - 2, body_y + 1);
    assert_eq!(
        top_seam[3], 255,
        "{label} ({dark}/{mode:?}/footer={with_footer}): body/header seam must be opaque, got {top_seam:?}"
    );
    let black = over(top_seam, [0, 0, 0]);
    let white = over(top_seam, [255, 255, 255]);
    assert_eq!(
        black, white,
        "{label} ({dark}/{mode:?}/footer={with_footer}): body/header seam shifts with the backdrop"
    );

    if with_footer {
        // One pixel inside each bottom corner of the body, just above the
        // footer seam. Inherited `.tupai-content` / `.tupai-sidebar` radii
        // used to leave these transparent, showing the desktop as a notch.
        for (name, x, y) in [
            (
                "body bottom-right seam",
                body_x + body_w - 2,
                body_y + body_h - 2,
            ),
            ("body bottom-left seam", body_x + 1, body_y + body_h - 2),
        ] {
            let sample = pixel(&data, width, x, y);
            assert_eq!(
                sample[3], 255,
                "{label} ({dark}/{mode:?}/footer={with_footer}): {name} must be opaque, got {sample:?}"
            );
            // Opaque pixels must composite identically over black and white
            // backgrounds; a partially transparent seam would shift with contrast.
            let black = over(sample, [0, 0, 0]);
            let white = over(sample, [255, 255, 255]);
            assert_eq!(
                black, white,
                "{label} ({dark}/{mode:?}/footer={with_footer}): {name} shifts with the backdrop"
            );
        }
    } else {
        // With no footer the body itself is the exterior bottom edge, so its
        // bottom corners carry the 8px curve.
        for (name, x, y) in [
            ("body bottom-left exterior", body_x, body_y + body_h - 1),
            (
                "body bottom-right exterior",
                body_x + body_w - 1,
                body_y + body_h - 1,
            ),
        ] {
            let sample = pixel(&data, width, x.min(width - 1), y.min(height - 1));
            assert!(
                sample[3] < 128,
                "{label} ({dark}/{mode:?}/footer={with_footer}): {name} lost its 8px curve, got {sample:?}"
            );
        }
    }

    // The exterior bottom corners remain rounded, so the desktop shows there.
    for (name, x, y) in [
        ("bottom-left exterior", 0, height - 1),
        ("bottom-right exterior", width - 1, height - 1),
    ] {
        let sample = pixel(&data, width, x, y);
        assert!(
            sample[3] < 128,
            "{label} ({dark}/{mode:?}/footer={with_footer}): {name} lost its 8px curve, got {sample:?}"
        );
    }

    if with_footer {
        let footer_parent = dialog.actions().parent().expect("footer exists");
        let footer = footer_parent.upcast_ref::<gtk::Widget>();
        let (footer_x, footer_y) = origin_in(footer, &shell);
        let (footer_w, footer_h) = (footer.width(), footer.height());
        assert!(footer_w > 8 && footer_h > 8, "{label}: footer laid out");
        let sample = pixel(&data, width, footer_x + 4, footer_y + footer_h / 2);
        assert_eq!(
            sample[3], 255,
            "{label} ({dark}/{mode:?}): the footer must stay opaque in Transparent mode, got {sample:?}"
        );
    }
}
