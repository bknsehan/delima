//! Reusable Tupai color palette of tappable swatches.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::glib::Propagation;
use gtk::{Align, DrawingArea, FlowBox, FlowBoxChild, GestureClick};

use crate::drawing_color::DrawingColor;

struct PaletteState {
    selected: Cell<Option<DrawingColor>>,
    watchers: RefCell<Vec<Rc<dyn Fn(DrawingColor)>>>,
    /// Secondary-click (context menu) watchers, given the swatch index.
    menu_watchers: RefCell<Vec<Rc<dyn Fn(usize)>>>,
}

/// A wrapping grid of color swatches with selection feedback.
///
/// Reusable in any Tupai color workflow; chosen colors are emitted through
/// [`connect_changed`](Self::connect_changed). Swatches can be added,
/// replaced and removed after construction.
#[derive(Clone)]
pub struct TupaiPalette {
    root: FlowBox,
    swatches: Rc<RefCell<Vec<(DrawingColor, FlowBoxChild)>>>,
    state: Rc<PaletteState>,
    /// Edge length of one swatch, in px.
    swatch_size: i32,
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
        Self::with_layout(colors, initial, columns, 22)
    }

    /// Builds a palette with `columns` swatches per row and square swatches
    /// of `swatch` px. Use it where the palette must fit a narrow column.
    pub fn with_layout(
        colors: &[DrawingColor],
        initial: Option<DrawingColor>,
        columns: usize,
        swatch: i32,
    ) -> Self {
        let swatch = swatch.max(8);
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
            menu_watchers: RefCell::new(Vec::new()),
        });
        let swatches: Rc<RefCell<Vec<(DrawingColor, FlowBoxChild)>>> =
            Rc::new(RefCell::new(Vec::new()));
        let this = Self {
            root,
            swatches,
            state,
            swatch_size: swatch,
        };
        for &color in colors {
            this.append(color);
        }
        if let Some(initial) = initial {
            this.set_color(initial);
        }
        this
    }

    /// The wrapping swatch container.
    pub fn widget(&self) -> &FlowBox {
        &self.root
    }

    /// Number of swatches.
    pub fn len(&self) -> usize {
        self.swatches.borrow().len()
    }

    /// `true` when the palette holds no swatches.
    pub fn is_empty(&self) -> bool {
        self.swatches.borrow().is_empty()
    }

    /// Appends a swatch.
    pub fn append(&self, color: DrawingColor) {
        self.insert(color, self.len());
    }

    /// Inserts a swatch at `index` (clamped to the end).
    pub fn insert(&self, color: DrawingColor, index: usize) {
        let child = swatch_child(
            color,
            self.swatch_size,
            Rc::clone(&self.state),
            Rc::clone(&self.swatches),
        );
        let len = self.len();
        self.root.insert(&child, index.min(len) as i32);
        self.swatches.borrow_mut().insert(index.min(len), (color, child));
    }

    /// Removes the swatch at `index`; a removed selected swatch clears the
    /// selection.
    pub fn remove(&self, index: usize) {
        let removed = self.swatches.borrow_mut().get(index).map(|(_, child)| child.clone());
        let Some(child) = removed else {
            return;
        };
        self.root.remove(&child);
        let was_selected = child.has_css_class("tupai-palette-selected");
        self.swatches.borrow_mut().remove(index);
        if was_selected {
            self.state.selected.set(None);
        }
    }

    /// Replaces every swatch with `colors`, keeping `color` selected when
    /// it is present.
    pub fn replace_all(&self, colors: &[DrawingColor], color: Option<DrawingColor>) {
        while !self.is_empty() {
            self.remove(0);
        }
        for &entry in colors {
            self.append(entry);
        }
        self.state.selected.set(color);
        if let Some(color) = color {
            select_color(&self.state, &self.swatches, color, false);
        }
    }

    /// Marks `color` selected when it exists in the palette.
    pub fn set_color(&self, color: DrawingColor) {
        select_color(&self.state, &self.swatches, color, true);
    }

    /// Registers a callback fired whenever a swatch is chosen.
    pub fn connect_changed(&self, watcher: impl Fn(DrawingColor) + 'static) {
        self.state.watchers.borrow_mut().push(Rc::new(watcher));
    }

    /// Registers a callback fired when a swatch is activated with the
    /// secondary button or the menu key, given its current index. Use it for
    /// per-swatch actions such as remove and reorder.
    pub fn connect_swatch_menu(&self, watcher: impl Fn(usize) + 'static) {
        self.state.menu_watchers.borrow_mut().push(Rc::new(watcher));
    }
}

fn swatch_child(
    color: DrawingColor,
    swatch: i32,
    state: Rc<PaletteState>,
    swatches: Rc<RefCell<Vec<(DrawingColor, FlowBoxChild)>>>,
) -> FlowBoxChild {
    let area = DrawingArea::new();
    area.set_content_width(swatch);
    area.set_content_height(swatch);
    area.add_css_class("tupai-palette-swatch");
    area.set_can_target(false);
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
    let child = FlowBoxChild::new();
    child.add_css_class("tupai-palette-swatch-wrap");
    child.set_child(Some(&area));
    child.set_focusable(true);
    let position = Rc::new(Cell::new(usize::MAX));
    child.set_has_tooltip(true);
    child.set_tooltip_text(Some(&format!("Use {}", color.to_hex())));
    child.update_property(&[gtk::accessible::Property::Label(&format!(
        "Palette color {}",
        color.to_hex()
    ))]);
    let state_for = Rc::clone(&state);
    let swatches_for = Rc::clone(&swatches);
    let child_for = child.clone();
    let click = GestureClick::new();
    click.set_button(gtk::gdk::BUTTON_PRIMARY);
    click.connect_released(move |_, _, _, _| {
        select_color(&state_for, &swatches_for, color, true);
        child_for.add_css_class("tupai-palette-selected");
    });
    child.add_controller(click);
    // Secondary click and the menu key open per-swatch actions. The index is
    // resolved from the swatch list at activation time, so it stays correct
    // after other swatches are inserted or removed.
    {
        let state = Rc::clone(&state);
        let swatches = Rc::clone(&swatches);
        let position = Rc::clone(&position);
        let child_for = child.clone();
        let secondary = GestureClick::new();
        secondary.set_button(gtk::gdk::BUTTON_SECONDARY);
        secondary.connect_released(move |_, _, _, _| {
            resolve_position(&swatches, &position, &child_for);
            notify_swatch_menu(&state, position.get());
        });
        child.add_controller(secondary);
    }
    {
        let state = Rc::clone(&state);
        let swatches = Rc::clone(&swatches);
        let position = Rc::clone(&position);
        let child_for = child.clone();
        let menu_key = gtk::EventControllerKey::new();
        menu_key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval != gtk::gdk::Key::Menu {
                return Propagation::Proceed;
            }
            resolve_position(&swatches, &position, &child_for);
            notify_swatch_menu(&state, position.get());
            Propagation::Stop
        });
        child.add_controller(menu_key);
    }
    child
}

/// Stores `child`'s current index in the swatch list into `position`.
fn resolve_position(
    swatches: &Rc<RefCell<Vec<(DrawingColor, FlowBoxChild)>>>,
    position: &Cell<usize>,
    child: &FlowBoxChild,
) {
    let index = swatches
        .borrow()
        .iter()
        .position(|(_, entry)| entry == child)
        .unwrap_or(usize::MAX);
    position.set(index);
}

/// Fires the swatch-menu watchers without holding the list borrow across the
/// callback, so a watcher may register another watcher.
fn notify_swatch_menu(state: &PaletteState, position: usize) {
    let watchers = state.menu_watchers.borrow().clone();
    for watcher in watchers {
        watcher(position);
    }
}

fn select_color(
    state: &PaletteState,
    swatches: &Rc<RefCell<Vec<(DrawingColor, FlowBoxChild)>>>,
    color: DrawingColor,
    notify: bool,
) {
    state.selected.set(Some(color));
    let mut present = false;
    for (entry_color, child) in swatches.borrow().iter() {
        if *entry_color == color {
            child.add_css_class("tupai-palette-selected");
            present = true;
        } else {
            child.remove_css_class("tupai-palette-selected");
        }
    }
    if notify && present {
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

    #[gtk::test]
    fn swatch_menu_watcher_can_register_another_watcher() {
        let colors = [
            DrawingColor::from_rgb(255, 0, 0),
            DrawingColor::from_rgb(0, 255, 0),
        ];
        let palette = TupaiPalette::new(&colors, None);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let palette_for_watcher = palette.clone();
        {
            let seen = Rc::clone(&seen);
            palette.connect_swatch_menu(move |index| {
                seen.borrow_mut().push(index);
                // Re-entrant registration while the notification is running.
                palette_for_watcher.connect_swatch_menu(|_| {});
            });
        }
        let child = palette.swatches.borrow()[1].1.clone();
        let controllers = child.observe_controllers();
        let key = (0..controllers.n_items())
            .filter_map(|index| controllers.item(index))
            .find_map(|controller| controller.downcast::<gtk::EventControllerKey>().ok())
            .expect("menu key controller");
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Menu,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert_eq!(*seen.borrow(), vec![1]);
    }

}
