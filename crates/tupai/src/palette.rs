//! Reusable Tupai color palette of tappable swatches.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{Align, DrawingArea, FlowBox, FlowBoxChild, GestureClick};

use crate::drawing_color::DrawingColor;

struct PaletteState {
    selected: Cell<Option<DrawingColor>>,
    watchers: RefCell<Vec<Rc<dyn Fn(DrawingColor)>>>,
}

/// A wrapping grid of color swatches with selection feedback.
///
/// Reusable in any Tupai color workflow; chosen colors are emitted through
/// [`connect_changed`](Self::connect_changed).
#[derive(Clone)]
pub struct TupaiPalette {
    root: FlowBox,
    swatches: Rc<RefCell<Vec<(DrawingColor, FlowBoxChild, DrawingArea)>>>,
    state: Rc<PaletteState>,
}

impl TupaiPalette {
    /// Builds a palette from `colors`, preferring `initial` as selected.
    pub fn new(colors: &[DrawingColor], initial: Option<DrawingColor>) -> Self {
        Self::with_columns(colors, initial, 8)
    }

    /// Builds a palette that wraps after at most `columns` swatches per row.
    pub fn with_columns(
        colors: &[DrawingColor],
        initial: Option<DrawingColor>,
        columns: usize,
    ) -> Self {
        let root = FlowBox::new();
        root.add_css_class("tupai-palette");
        root.set_selection_mode(gtk::SelectionMode::None);
        root.set_max_children_per_line(columns.max(1) as u32);
        root.set_min_children_per_line(1);
        root.set_row_spacing(4);
        root.set_column_spacing(4);
        root.set_halign(Align::Start);
        root.set_valign(Align::Start);
        root.update_property(&[gtk::accessible::Property::Label("Color palette")]);

        let state = Rc::new(PaletteState {
            selected: Cell::new(initial),
            watchers: RefCell::new(Vec::new()),
        });
        let swatches: Rc<RefCell<Vec<(DrawingColor, FlowBoxChild, DrawingArea)>>> =
            Rc::new(RefCell::new(Vec::new()));
        for &color in colors {
            let area = DrawingArea::new();
            area.set_content_width(22);
            area.set_content_height(22);
            area.add_css_class("tupai-palette-swatch");
            area.set_can_target(false);
            {
                let color = color;
                area.set_draw_func(move |_, cr, width, height| {
                    let (w, h) = (f64::from(width), f64::from(height));
                    // checkerboard under alpha
                    let cell: f64 = 5.0;
                    let mut row = 0usize;
                    let mut y = 0.0;
                    while y < h {
                        let mut col = 0usize;
                        let mut x = 0.0;
                        while x < w {
                            if (row + col) % 2 == 0 {
                                cr.set_source_rgb(0.92, 0.93, 0.95);
                            } else {
                                cr.set_source_rgb(0.80, 0.82, 0.86);
                            }
                            cr.rectangle(x, y, cell.min(w - x), cell.min(h - y));
                            let _ = cr.fill();
                            x += cell;
                            col += 1;
                        }
                        y += cell;
                        row += 1;
                    }
                    cr.set_source_rgba(
                        f64::from(color.r) / 255.0,
                        f64::from(color.g) / 255.0,
                        f64::from(color.b) / 255.0,
                        f64::from(color.a) / 255.0,
                    );
                    cr.rectangle(0.0, 0.0, w, h);
                    let _ = cr.fill();
                });
            }
            let child = FlowBoxChild::new();
            child.add_css_class("tupai-palette-swatch-wrap");
            child.set_child(Some(&area));
            child.set_focusable(true);
            child.set_has_tooltip(true);
            child.set_tooltip_text(Some(&format!("Use {}", color.to_hex())));
            child.update_property(&[gtk::accessible::Property::Label(&format!(
                "Palette color {}",
                color.to_hex()
            ))]);
            {
                let state = Rc::clone(&state);
                let swatches_for = Rc::clone(&swatches);
                let child_for = child.clone();
                let click = GestureClick::new();
                click.set_button(gtk::gdk::BUTTON_PRIMARY);
                click.connect_released(move |_, _, _, _| {
                    select_color(&state, &swatches_for, color);
                    child_for.add_css_class("tupai-palette-selected");
                });
                child.add_controller(click);
            }
            root.append(&child);
            swatches.borrow_mut().push((color, child, area));
        }
        let this = Self {
            root,
            swatches,
            state,
        };
        if let Some(initial) = initial {
            this.set_color(initial);
        }
        this
    }

    /// The wrapping swatch container.
    pub fn widget(&self) -> &FlowBox {
        &self.root
    }

    /// Marks `color` selected when it exists in the palette.
    pub fn set_color(&self, color: DrawingColor) {
        select_color(&self.state, &self.swatches, color);
    }

    /// Registers a callback fired whenever a swatch is chosen.
    pub fn connect_changed(&self, watcher: impl Fn(DrawingColor) + 'static) {
        self.state.watchers.borrow_mut().push(Rc::new(watcher));
    }
}

fn select_color(
    state: &PaletteState,
    swatches: &Rc<RefCell<Vec<(DrawingColor, FlowBoxChild, DrawingArea)>>>,
    color: DrawingColor,
) {
    state.selected.set(Some(color));
    let mut notify = false;
    for (entry_color, child, _area) in swatches.borrow().iter() {
        if *entry_color == color {
            child.add_css_class("tupai-palette-selected");
            notify = true;
        } else {
            child.remove_css_class("tupai-palette-selected");
        }
    }
    if notify {
        let watchers = state.watchers.borrow().clone();
        for watcher in watchers {
            watcher(color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    fn palette_selects_known_color_without_notifying_unknown() {
        let colors = [
            DrawingColor::from_rgb(255, 0, 0),
            DrawingColor::from_rgb(0, 255, 0),
        ];
        let palette = TupaiPalette::new(&colors, Some(colors[0]));
        let hits = Rc::new(RefCell::new(Vec::new()));
        let hits_clone = Rc::clone(&hits);
        palette.connect_changed(move |color| hits_clone.borrow_mut().push(color));
        palette.set_color(DrawingColor::from_rgb(12, 34, 56));
        assert!(hits.borrow().is_empty());
        palette.set_color(colors[1]);
        assert_eq!(&*hits.borrow(), &[colors[1]]);
        assert_eq!(palette.widget().observe_children().n_items(), 2);
    }
}
