//! Semi-boxy content card.

use gtk::prelude::*;
use gtk::{Box as GtkBox, Orientation};

/// A bordered, padded container for grouped content.
///
/// The card is a vertical [`GtkBox`] with 10px spacing; styling (6px radius,
/// 1px border, surface background) comes from the `.tupai-card` class.
#[derive(Clone)]
pub struct TupaiCard {
    root: GtkBox,
}

impl TupaiCard {
    /// Builds an empty card.
    pub fn new() -> Self {
        let root = GtkBox::new(Orientation::Vertical, 10);
        root.add_css_class("tupai-card");
        Self { root }
    }

    /// The card container.
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Appends a widget to the card.
    pub fn add(&self, widget: &impl IsA<gtk::Widget>) {
        self.root.append(widget);
    }
}

impl Default for TupaiCard {
    fn default() -> Self {
        Self::new()
    }
}
