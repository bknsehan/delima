//! Size-stable switch with the Tupai ball-in-tube styling.

use gtk::prelude::*;
use gtk::{Align, Switch};

/// A [`gtk::Switch`] locked to its intrinsic 40×20 size.
///
/// The widget opts out of expansion and centers itself, so the track keeps the
/// same proportions in any container. Visuals come from the `.tupai-switch`
/// class.
#[derive(Clone)]
pub struct TupaiSwitch {
    switch: Switch,
}

impl TupaiSwitch {
    /// Builds a switch in the off state.
    pub fn new() -> Self {
        let switch = Switch::new();
        switch.add_css_class("tupai-switch");
        switch.set_hexpand(false);
        switch.set_vexpand(false);
        switch.set_halign(Align::Center);
        switch.set_valign(Align::Center);
        Self { switch }
    }

    /// Builds a switch in the given state.
    pub fn with_active(active: bool) -> Self {
        let this = Self::new();
        this.switch.set_active(active);
        this
    }

    /// The underlying GTK switch, as embedded in a container.
    pub fn widget(&self) -> &Switch {
        &self.switch
    }

    /// Sets the state without redundant property churn.
    pub fn set_active(&self, active: bool) {
        if self.switch.is_active() != active {
            self.switch.set_active(active);
        }
    }

    /// Current state.
    pub fn is_active(&self) -> bool {
        self.switch.is_active()
    }

    /// Calls `callback` when the switch state changes.
    pub fn connect_toggled<F>(&self, callback: F)
    where
        F: Fn(bool) + 'static,
    {
        self.switch.connect_active_notify(move |switch| {
            callback(switch.is_active());
        });
    }
}

impl Default for TupaiSwitch {
    fn default() -> Self {
        Self::new()
    }
}
