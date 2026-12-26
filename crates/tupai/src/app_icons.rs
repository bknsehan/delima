//! Shared application paintables. Each size has its own GTK icon to avoid
//! rasterizing one SVG paintable at multiple sizes on GTK 4.20.
use crate::{AccentColor, IconBackground, IconStyle};
use gtk::{Image, gdk, gdk_pixbuf, gio, glib, prelude::*};
use std::{cell::RefCell, collections::HashMap};

#[derive(Clone, Copy, PartialEq)]
struct Tint {
    accent: AccentColor,
    layer: TintLayer,
}

#[derive(Clone, Copy, PartialEq)]
enum TintLayer {
    AccentFill,
    GradientFill,
    AccentStroke,
    GradientStroke,
}

#[derive(Default)]
struct Cache {
    tint: Option<Tint>,
    theme: String,
    // The model image owns the current paintable. GTK bindings disconnect
    // automatically when a launcher tile or panel button goes away.
    models: HashMap<(String, i32), Model>,
}

struct Model {
    image: Image,
    original: gdk::Paintable,
    template: Option<String>,
}

impl Model {
    fn paint(&self, tint: Option<Tint>, size: i32) -> gdk::Paintable {
        if let (Some(tint), Some(svg)) = (tint, &self.template)
            && let Some(texture) = tile(svg, tint, size)
        {
            return texture.upcast();
        }
        self.original.clone()
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

pub(crate) fn update(
    style: IconStyle,
    background: IconBackground,
    accent: AccentColor,
    theme: &str,
) {
    use IconBackground as Bg;
    use TintLayer::*;
    let layer = match (background, style) {
        (Bg::Accent, _) | (Bg::FollowStyle, IconStyle::Accent | IconStyle::Adaptive) => {
            Some(AccentFill)
        }
        (Bg::Gradient, _) => Some(GradientFill),
        (Bg::Monochrome | Bg::FollowStyle, IconStyle::Gradient) => Some(GradientStroke),
        (Bg::Monochrome, IconStyle::Accent | IconStyle::Adaptive) => Some(AccentStroke),
        (Bg::Monochrome | Bg::FollowStyle, IconStyle::Monochrome) => None,
    };
    let tint = layer.map(|layer| Tint { accent, layer });
    let changes = CACHE.with_borrow_mut(|cache| {
        let changed_theme = cache.theme != theme;
        if cache.tint == tint && !changed_theme {
            return Vec::new();
        }
        cache.tint = tint;
        theme.clone_into(&mut cache.theme);
        let mut changes = Vec::new();
        for ((name, size), model) in &mut cache.models {
            if changed_theme {
                (model.original, model.template) = resolve(name, *size);
            } else if model.template.is_none() {
                continue;
            }
            changes.push((model.image.clone(), model.paint(tint, *size)));
        }
        changes
    });
    // Property notifications may call back into the cache.
    for (image, paintable) in changes {
        image.set_paintable(Some(&paintable));
    }
}

fn model(name: &str, size: i32) -> Image {
    let key = (name.to_owned(), size.clamp(1, 512));
    CACHE.with_borrow_mut(|cache| {
        let tint = cache.tint;
        cache
            .models
            .entry(key)
            .or_insert_with_key(|(name, size)| {
                let (original, template) = resolve(name, *size);
                let model = Model {
                    image: Image::new(),
                    original,
                    template,
                };
                model.image.set_paintable(Some(&model.paint(tint, *size)));
                model
            })
            .image
            .clone()
    })
}

/// A themed application image that follows live appearance changes.
pub fn image(name: &str, size: i32) -> Image {
    let image = Image::new();
    image.set_pixel_size(size);
    model(name, size)
        .bind_property("paintable", &image, "paintable")
        .sync_create()
        .build();
    image
}

/// Current paintable for a one-off snapshot.
pub fn paintable(name: &str, size: i32) -> gdk::Paintable {
    model(name, size)
        .paintable()
        .expect("application icon model always has a paintable")
}

fn resolve(name: &str, size: i32) -> (gdk::Paintable, Option<String>) {
    let Some(display) = gdk::Display::default() else {
        return (gdk::Paintable::new_empty(size, size), None);
    };
    let icon = gtk::IconTheme::for_display(&display).lookup_icon(
        name,
        &[],
        size,
        1,
        gtk::TextDirection::None,
        gtk::IconLookupFlags::empty(),
    );
    let template = icon
        .file()
        .and_then(|file| file.path())
        .filter(|path| {
            path.parent()
                .is_some_and(|dir| dir.ends_with("tupaicons/scalable/apps-color"))
        })
        .and_then(|path| std::fs::read_to_string(path).ok());
    (icon.upcast(), template)
}

fn tile(svg: &str, tint: Tint, size: i32) -> Option<gdk::Texture> {
    // Only the bundled monochrome template uses this pair of paint values.
    if !svg.contains("fill=\"#202020\"") || !svg.contains("stroke=\"#fff\"") {
        return None;
    }
    let accent = tint.accent;
    let svg = match tint.layer {
        TintLayer::AccentFill => svg
            .replace("fill=\"#202020\"", &format!("fill=\"{}\"", accent.to_hex()))
            .replace(
                "stroke=\"#fff\"",
                &format!("stroke=\"{}\"", accent.on_accent()),
            ),
        TintLayer::AccentStroke => svg.replace(
            "stroke=\"#fff\"",
            &format!("stroke=\"{}\"", accent.icon_stroke().to_hex()),
        ),
        TintLayer::GradientFill | TintLayer::GradientStroke => {
            let (mut svg, defs) = if tint.layer == TintLayer::GradientFill {
                let svg = svg
                    .replace(r##"fill="#202020""##, r#"fill="url(#accent)""#)
                    .replace(
                        "stroke=\"#fff\"",
                        &format!("stroke=\"{}\"", accent.on_accent()),
                    );
                // The tile rect occupies (1, 1) through (31, 31).
                (
                    svg,
                    gradient_pattern(accent, accent.icon_background_gradient(), 1, 30),
                )
            } else {
                let svg = svg.replace(r##"stroke="#fff""##, r#"stroke="url(#accent)""#);
                let (base, sides) = accent.icon_gradient();
                // All strokes share the glyph's 24x24 coordinate space.
                (svg, gradient_pattern(base, sides, 0, 24))
            };
            svg = svg.replacen(r##" stroke="#919191" stroke-width=".65""##, "", 1);
            svg.insert_str(svg.find("<rect")?, &defs);
            svg
        }
    };
    let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(svg.into_bytes()));
    let pixels = gdk_pixbuf::Pixbuf::from_stream_at_scale(
        &stream,
        size * 2,
        size * 2,
        true,
        gio::Cancellable::NONE,
    )
    .ok()?;
    Some(gdk::Texture::for_pixbuf(&pixels))
}

fn gradient_pattern(
    base: AccentColor,
    [cool, warm]: [AccentColor; 2],
    origin: u8,
    span: u8,
) -> String {
    let mut defs = String::from("<defs>");
    for (id, x, y, radius, color) in [("cool", -4, 26, 84, cool), ("warm", 83, 104, 76, warm)] {
        let color = color.to_hex();
        defs.push_str(&format!(
            r#"<radialGradient id="{id}" cx="{x}%" cy="{y}%" r="{radius}%">
                <stop offset="0" stop-color="{color}" stop-opacity="0.95"/>
                <stop offset="24%" stop-color="{color}" stop-opacity="0.77"/>
                <stop offset="52%" stop-color="{color}" stop-opacity="0.43"/>
                <stop offset="79%" stop-color="{color}" stop-opacity="0.12"/>
                <stop offset="100%" stop-color="{color}" stop-opacity="0"/>
            </radialGradient>"#
        ));
    }
    defs.push_str(&format!(
        r#"<pattern id="accent" patternUnits="userSpaceOnUse" x="{origin}" y="{origin}" width="{span}" height="{span}" viewBox="0 0 100 100">
            <rect width="100" height="100" fill="{}"/>
            <rect width="100" height="100" fill="url(#cool)"/>
            <rect width="100" height="100" fill="url(#warm)"/>
        </pattern></defs>"#,
        base.to_hex()
    ));
    defs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    fn icon_style_recolors_existing_tiles_and_preserves_symbolic_icons() {
        let display = gdk::Display::default().unwrap();
        let theme = gtk::IconTheme::for_display(&display);
        let settings = gtk::Settings::default().unwrap();
        let old = settings.gtk_icon_theme_name();
        let paths = theme.search_path();
        theme.add_search_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/icons"));
        settings.set_gtk_icon_theme_name(Some(crate::DEFAULT_ICON_THEME));
        let change = |style, color| {
            update(
                style,
                IconBackground::FollowStyle,
                color,
                crate::DEFAULT_ICON_THEME,
            );
        };
        change(IconStyle::Monochrome, AccentColor::OCEAN);
        let app = image("delima-terminal", 32);
        let symbolic = image("audio-volume-high-symbolic", 16);
        assert!(app.paintable().unwrap().is::<gtk::IconPaintable>());
        change(IconStyle::Adaptive, AccentColor::OCEAN);
        let blue = app.paintable().unwrap().downcast::<gdk::Texture>().unwrap();
        assert_eq!(blue.width(), 64);
        assert!(symbolic.paintable().unwrap().is::<gtk::IconPaintable>());
        change(IconStyle::Accent, AccentColor::DELIMA);
        let red = app.paintable().unwrap().downcast::<gdk::Texture>().unwrap();
        assert_ne!(blue, red);
        assert_eq!(app.paintable(), Some(paintable("delima-terminal", 32)));
        change(IconStyle::Gradient, AccentColor::DELIMA);
        let gradient = app.paintable().unwrap().downcast::<gdk::Texture>().unwrap();
        let samples = |texture: &gdk::Texture| {
            let mut pixels = vec![0; 64 * 64 * 4];
            texture.download(&mut pixels, 64 * 4);
            let at = |x: usize, y: usize| {
                let offset = 4 * (64 * y + x);
                [pixels[offset], pixels[offset + 1], pixels[offset + 2]]
            };
            (at(11, 16), at(52, 16), at(16, 25), at(47, 39))
        };
        let (background, other_background, cool_stroke, warm_stroke) = samples(&gradient);
        assert_eq!(background, [32, 32, 32]);
        assert_eq!(background, other_background);
        assert_ne!(cool_stroke, background);
        assert_ne!(warm_stroke, background);
        assert_ne!(cool_stroke, warm_stroke);
        let apps = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/icons/tupaicons/scalable/apps-color");
        for entry in std::fs::read_dir(apps).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "svg") {
                let name = path.file_stem().unwrap().to_str().unwrap();
                assert!(paintable(name, 32).is::<gdk::Texture>(), "{name}");
            }
        }
        for style in [
            IconStyle::Monochrome,
            IconStyle::Accent,
            IconStyle::Adaptive,
            IconStyle::Gradient,
        ] {
            update(
                style,
                IconBackground::Gradient,
                AccentColor::DELIMA,
                crate::DEFAULT_ICON_THEME,
            );
            let colored = app.paintable().unwrap().downcast::<gdk::Texture>().unwrap();
            let (left, right, cool_glyph, warm_glyph) = samples(&colored);
            assert_ne!(left, right);
            assert_eq!(cool_glyph, [255; 3]);
            assert_eq!(warm_glyph, [255; 3]);

            update(
                style,
                IconBackground::Accent,
                AccentColor::DELIMA,
                crate::DEFAULT_ICON_THEME,
            );
            let colored = app.paintable().unwrap().downcast::<gdk::Texture>().unwrap();
            let (left, right, _, _) = samples(&colored);
            assert_ne!(left, [32; 3]);
            assert_eq!(left, right);
        }
        update(
            IconStyle::Accent,
            IconBackground::Monochrome,
            AccentColor::DELIMA,
            crate::DEFAULT_ICON_THEME,
        );
        let neutral = app.paintable().unwrap().downcast::<gdk::Texture>().unwrap();
        let (left, right, stroke, _) = samples(&neutral);
        assert_eq!(left, [32; 3]);
        assert_eq!(left, right);
        assert_ne!(stroke, left);
        change(IconStyle::Accent, AccentColor::DELIMA);
        let solid = app.paintable().unwrap().downcast::<gdk::Texture>().unwrap();
        let (start, end, _, _) = samples(&solid);
        assert_eq!(start, end);
        change(IconStyle::Monochrome, AccentColor::DELIMA);
        assert!(app.paintable().unwrap().is::<gtk::IconPaintable>());
        settings.set_gtk_icon_theme_name(old.as_deref());
        theme.set_search_path(&paths.iter().map(|p| p.as_path()).collect::<Vec<_>>());
    }
}
