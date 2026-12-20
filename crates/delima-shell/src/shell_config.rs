//! Shell configuration shared by the panel and Quick Settings.
//!
//! Kept GTK-free so the presets and change propagation are unit-testable.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use tupai::SurfaceMode;

/// Bottom panel height presets.
///
/// Re-exported from `tupai` so the shell and every Tupai app share one type
/// and one spelling in `appearance.conf`.
pub use tupai::PanelSize;

struct ConfigInner {
    panel: Cell<PanelSize>,
    panel_height: Cell<i32>,
    panel_icon_size: Cell<i32>,
    surface_mode: Cell<SurfaceMode>,
    notifying: Cell<bool>,
    pending_notify: Cell<bool>,
    listeners: RefCell<Vec<Rc<dyn Fn()>>>,
}

/// Shell-wide preferences.
#[derive(Clone)]
pub struct ShellConfig {
    inner: Rc<ConfigInner>,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellConfig {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(ConfigInner {
                panel: Cell::new(PanelSize::default()),
                panel_height: Cell::new(PanelSize::default().height()),
                panel_icon_size: Cell::new(PanelSize::default().icon_size()),
                surface_mode: Cell::new(SurfaceMode::Transparent),
                notifying: Cell::new(false),
                pending_notify: Cell::new(false),
                listeners: RefCell::new(Vec::new()),
            }),
        }
    }

    pub fn panel_size(&self) -> PanelSize {
        self.inner.panel.get()
    }

    /// Effective panel height in logical pixels.
    pub fn panel_height(&self) -> i32 {
        self.inner.panel_height.get()
    }

    /// Effective taskbar icon size in logical pixels.
    pub fn panel_icon_size(&self) -> i32 {
        self.inner.panel_icon_size.get()
    }

    /// Active chrome treatment.
    pub fn surface_mode(&self) -> SurfaceMode {
        self.inner.surface_mode.get()
    }

    pub fn set_panel_size(&self, size: PanelSize) {
        if self.inner.panel.replace(size) == size {
            return;
        }
        self.notify();
    }

    /// Sets the panel height independently from the preset.
    pub fn set_panel_height(&self, height: i32) {
        let height = height.max(1);
        if self.inner.panel_height.replace(height) == height {
            return;
        }
        self.notify();
    }

    /// Sets the taskbar icon size independently from the preset.
    pub fn set_panel_icon_size(&self, size: i32) {
        let size = size.max(1);
        if self.inner.panel_icon_size.replace(size) == size {
            return;
        }
        self.notify();
    }

    pub fn set_surface_mode(&self, mode: SurfaceMode) {
        if self.inner.surface_mode.replace(mode) == mode {
            return;
        }
        self.notify();
    }

    pub fn connect_changed(&self, listener: impl Fn() + 'static) {
        self.inner.listeners.borrow_mut().push(Rc::new(listener));
    }

    pub fn downgrade(&self) -> WeakShellConfig {
        WeakShellConfig(Rc::downgrade(&self.inner))
    }

    fn notify(&self) {
        if self.inner.notifying.get() {
            self.inner.pending_notify.set(true);
            return;
        }
        self.inner.notifying.set(true);
        loop {
            self.inner.pending_notify.set(false);
            let listeners = self.inner.listeners.borrow().clone();
            for listener in listeners {
                listener();
            }
            if !self.inner.pending_notify.get() {
                break;
            }
        }
        self.inner.notifying.set(false);
    }
}

/// Non-owning handle for change listeners.
#[derive(Clone)]
pub struct WeakShellConfig(Weak<ConfigInner>);

impl WeakShellConfig {
    pub fn upgrade(&self) -> Option<ShellConfig> {
        self.0.upgrade().map(|inner| ShellConfig { inner })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_have_expected_metrics() {
        assert_eq!(PanelSize::Compact.height(), 34);
        assert_eq!(PanelSize::Standard.height(), 38);
        assert_eq!(PanelSize::Large.height(), 46);
        assert_eq!(PanelSize::Compact.icon_size(), 20);
        assert_eq!(PanelSize::Standard.icon_size(), 22);
        assert_eq!(PanelSize::Large.icon_size(), 26);
        assert_eq!(PanelSize::default(), PanelSize::Standard);
    }

    #[test]
    fn preset_order_is_stable_and_labels_match() {
        let labels: Vec<&str> = PanelSize::ALL.iter().map(|size| size.label()).collect();
        assert_eq!(labels, ["Compact", "Standard", "Large"]);
        assert_eq!(PanelSize::parse("large"), Some(PanelSize::Large));
        assert_eq!(PanelSize::parse("enormous"), None);
    }

    #[test]
    fn notifies_on_real_changes_only() {
        let config = ShellConfig::new();
        let hits = Rc::new(Cell::new(0));
        let hits_clone = hits.clone();
        config.connect_changed(move || hits_clone.set(hits_clone.get() + 1));

        config.set_panel_size(PanelSize::Standard); // already standard
        assert_eq!(hits.get(), 0);

        config.set_panel_size(PanelSize::Large);
        assert_eq!(hits.get(), 1);
        assert_eq!(config.panel_size(), PanelSize::Large);

        config.set_panel_height(config.panel_height()); // unchanged
        assert_eq!(hits.get(), 1);
        config.set_panel_height(52);
        assert_eq!(hits.get(), 2);
        assert_eq!(config.panel_height(), 52);
        config.set_panel_icon_size(30);
        assert_eq!(hits.get(), 3);
        assert_eq!(config.panel_icon_size(), 30);

        config.set_surface_mode(SurfaceMode::Transparent); // already transparent
        assert_eq!(hits.get(), 3);

        config.set_surface_mode(SurfaceMode::Solid);
        assert_eq!(hits.get(), 4);
        assert_eq!(config.surface_mode(), SurfaceMode::Solid);

        config.set_surface_mode(SurfaceMode::Transparent);
        assert_eq!(hits.get(), 5);
        assert_eq!(config.surface_mode(), SurfaceMode::Transparent);
    }

    #[test]
    fn surface_mode_defaults_to_transparent() {
        assert_eq!(ShellConfig::new().surface_mode(), SurfaceMode::Transparent);
    }

    #[test]
    fn weak_handle_reads_live_state() {
        let config = ShellConfig::new();
        let weak = config.downgrade();
        config.set_panel_size(PanelSize::Compact);
        assert_eq!(weak.upgrade().unwrap().panel_size(), PanelSize::Compact);
        drop(config);
        assert!(weak.upgrade().is_none());
    }
}
