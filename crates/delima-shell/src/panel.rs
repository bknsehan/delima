//! Bottom panel, compact peek island, and the top time island.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use gtk::glib::clone::Downgrade;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, DrawingArea, Image, Label, Orientation, Overlay, Picture,
    ScrolledWindow,
};

use crate::desktop_apps::DesktopApp;
use crate::ipc::ControlModeWire;
use crate::pin_state::PinState;
use crate::recorder::{format_rec_elapsed, format_rec_label};
use crate::shell_config::PanelSize;
use crate::shell_state::TrayPage;
use crate::shell_ui::{
    attach_step_scroll, glass_box, icon_button, install_menu_keyboard, label, surface_popover,
    wheel_step,
};
use crate::taskbar::{
    Taskbar, TaskbarAction, TaskbarClick, TaskbarEntry, WindowPreviewItem, multi_window_badge,
    uses_multi_window_preview,
};

/// Taskbar activation callback preserved across panel re-renders.
type TaskbarCallback = Rc<RefCell<Option<Rc<dyn Fn(&TaskbarAction)>>>>;

/// How long a drag must hover a running taskbar button before focusing it.
pub const DND_HOVER_MS: u64 = 350;
/// CSS class marking a taskbar button as the active drag-and-drop target.
pub(crate) const DND_HOVER_CLASS: &str = "tupai-dnd-hover";
/// CSS class marking the focused taskbar button.
const TASKBAR_FOCUSED_CLASS: &str = "tupai-taskbar-focused";
/// Hover delay before a multi-window taskbar preview opens.
pub const WINDOW_PREVIEW_HOVER_MS: u64 = 180;
/// Grace period before closing the preview after the pointer leaves both the
/// anchor button and the popup itself.
pub const WINDOW_PREVIEW_HIDE_MS: u64 = 220;
/// Compact width of the hover window-switcher sheet (logical pixels).
const PREVIEW_SHEET_WIDTH: i32 = 308;
/// Bounded height of the scrollable preview rows before scrolling starts.
const PREVIEW_MAX_CONTENT_HEIGHT: i32 = 280;
/// Fixed thumbnail slot size so a raw compositor texture never inflates a row.
const PREVIEW_THUMB_WIDTH: i32 = 88;
const PREVIEW_THUMB_HEIGHT: i32 = 50;

/// One-shot timer for drag-and-drop hover-to-focus on a taskbar button.
///
/// Clearing the stored `SourceId` before the callback runs keeps a later
/// `cancel()` from calling `SourceId::remove` on an already-destroyed source.
#[derive(Clone)]
pub(crate) struct DndHoverTimer {
    source: Rc<RefCell<Option<gtk::glib::SourceId>>>,
}

impl DndHoverTimer {
    pub(crate) fn new() -> Self {
        Self {
            source: Rc::new(RefCell::new(None)),
        }
    }

    /// Starts (or replaces) the hover timer.
    pub(crate) fn schedule(&self, on_fire: impl Fn() + 'static) {
        self.cancel();
        let slot = self.source.clone();
        let source = gtk::glib::timeout_add_local_once(
            std::time::Duration::from_millis(DND_HOVER_MS),
            move || {
                *slot.borrow_mut() = None;
                on_fire();
            },
        );
        *self.source.borrow_mut() = Some(source);
    }

    /// Cancels a pending hover timer; safe to call repeatedly or after firing.
    pub(crate) fn cancel(&self) {
        if let Some(source) = self.source.borrow_mut().take() {
            source.remove();
        }
    }
}

/// Visual hover state of one taskbar button while a drag crosses it.
///
/// `DropControllerMotion` drives this target: entering adds the immediate
/// accent ring, the timer firing transitions the slot to the same focused
/// class a click would produce, and leaving removes both immediately.
#[derive(Clone)]
pub(crate) struct DndHoverTarget {
    button: Button,
    timer: DndHoverTimer,
    added_focus: Rc<Cell<bool>>,
}

impl DndHoverTarget {
    pub(crate) fn new(button: Button) -> Self {
        Self {
            button,
            timer: DndHoverTimer::new(),
            added_focus: Rc::new(Cell::new(false)),
        }
    }

    pub(crate) fn enter(&self, on_fire: impl Fn() + 'static) {
        self.button.add_css_class(DND_HOVER_CLASS);
        let button = self.button.clone();
        let added = self.added_focus.clone();
        self.timer.schedule(move || {
            let had_focus = button.has_css_class(TASKBAR_FOCUSED_CLASS);
            if !had_focus {
                button.add_css_class(TASKBAR_FOCUSED_CLASS);
            }
            added.set(!had_focus);
            on_fire();
        });
    }

    pub(crate) fn leave(&self) {
        self.timer.cancel();
        self.button.remove_css_class(DND_HOVER_CLASS);
        if self.added_focus.replace(false) {
            self.button.remove_css_class(TASKBAR_FOCUSED_CLASS);
        }
    }
}

/// One-shot GTK timer with a generation counter.
///
/// Clearing the slot before invoking the callback keeps a later `cancel()`
/// from calling `SourceId::remove` on an already-destroyed source. Bumping
/// the generation on every cancel/replacement also makes a stale callback a
/// no-op, so rapid hover enter/leave/unmap can never fire old work.
#[derive(Clone)]
pub(crate) struct PreviewTimer {
    source: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    generation: Rc<Cell<u64>>,
}

impl PreviewTimer {
    pub(crate) fn new() -> Self {
        Self {
            source: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(0)),
        }
    }

    pub(crate) fn schedule(&self, delay_ms: u64, on_fire: impl FnOnce() + 'static) {
        self.cancel();
        let generation = self.generation.get();
        let slot = self.source.clone();
        let current = self.generation.clone();
        let source = gtk::glib::timeout_add_local_once(
            std::time::Duration::from_millis(delay_ms),
            move || {
                if current.get() != generation {
                    return;
                }
                *slot.borrow_mut() = None;
                on_fire();
            },
        );
        *self.source.borrow_mut() = Some(source);
    }

    pub(crate) fn cancel(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(source) = self.source.borrow_mut().take() {
            source.remove();
        }
    }

    #[cfg(test)]
    fn is_pending(&self) -> bool {
        self.source.borrow().is_some()
    }
}

/// Cached compositor thumbnail lookup for one window id.
pub(crate) type ThumbnailProvider = Rc<dyn Fn(u32) -> Option<gtk::gdk::Texture>>;

/// Shared slot holding the panel's optional thumbnail provider.
pub(crate) type PreviewThumbnails = Rc<RefCell<Option<ThumbnailProvider>>>;

pub(crate) struct ActiveWindowPreview {
    app_id: String,
    popover: gtk::Popover,
    heading: Label,
    rows: GtkBox,
    anchor: Button,
    preview_items: Vec<WindowPreviewItem>,
    shown_at: Instant,
}

#[derive(Default)]
struct PreviewInner {
    active: Option<ActiveWindowPreview>,
    pending_app: Option<String>,
    button_hovered: bool,
    popup_hovered: bool,
    /// True when the popover was opened by a slot click (or keyboard
    /// activation) rather than by hover. A pinned popover stays open until
    /// the slot is clicked again, the pointer leaves after hover, the user
    /// clicks outside, or its anchor/window snapshot invalidates it.
    pinned: bool,
    /// App whose popover was just dismissed by an outside press, whether it
    /// was click-pinned, and when.
    ///
    /// Shell-level outside-click handlers dismiss the preview in the Capture
    /// phase before the slot button's `clicked` signal runs. Remembering the
    /// app lets the same click toggle a pinned list off (or pin a hover-opened
    /// list) instead of reopening/closing it immediately.
    recently_dismissed: Option<(String, bool, Instant)>,
}

/// Hover state machine for the taskbar's multi-window preview popup.
///
/// One controller is shared by every taskbar slot so opening a second slot's
/// preview dismisses the first. Timers carry generation guards and every
/// teardown path (leave, rerender, unmap, destroy) cancels them before
/// touching GTK, so a stale `SourceId` or detached anchor can never panic.
#[derive(Clone)]
pub(crate) struct WindowPreview {
    inner: Rc<RefCell<PreviewInner>>,
    open_timer: PreviewTimer,
    close_timer: PreviewTimer,
}

impl WindowPreview {
    pub(crate) fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(PreviewInner::default())),
            open_timer: PreviewTimer::new(),
            close_timer: PreviewTimer::new(),
        }
    }

    #[cfg(test)]
    fn active_app(&self) -> Option<String> {
        self.inner
            .borrow()
            .active
            .as_ref()
            .map(|active| active.app_id.clone())
    }

    #[cfg(test)]
    fn has_pending_timers(&self) -> bool {
        self.open_timer.is_pending() || self.close_timer.is_pending()
    }

    /// Toggles the window list for a multi-window slot on click.
    ///
    /// Clicking the slot once opens and pins the same popover the hover
    /// switcher uses; clicking it again (or clicking while the hover preview
    /// is already up for that app) closes it. Returns `true` when the popover
    /// was opened and `false` when it was toggled closed, so callers can tell
    /// a pure UI toggle from a compositor action.
    pub(crate) fn toggle(
        &self,
        app_id: &str,
        button: &Button,
        entry: &TaskbarEntry,
        on_activate: &Rc<dyn Fn(&TaskbarAction)>,
        icon: &str,
        thumbnails: &PreviewThumbnails,
    ) -> bool {
        if !uses_multi_window_preview(entry) {
            return false;
        }
        let already_open = {
            let inner = self.inner.borrow();
            inner
                .active
                .as_ref()
                .is_some_and(|active| active.app_id == app_id)
        };
        if already_open {
            let was_pinned = self.inner.borrow().pinned;
            if was_pinned {
                // Same slot clicked again: toggle the pinned list off. This
                // is not a capture-phase dismissal, so forget any toggle-off
                // memory immediately or a quick reopen click would be eaten.
                self.dismiss();
                self.clear_toggle_memory();
                return false;
            }
            // Hover opened the list; the click pins it open instead of
            // closing it in the user's face. Clear the toggle-off memory:
            // this press is an open, not a toggle-off.
            let mut inner = self.inner.borrow_mut();
            inner.pinned = true;
            inner.button_hovered = false;
            inner.popup_hovered = false;
            inner.recently_dismissed = None;
            drop(inner);
            self.open_timer.cancel();
            self.close_timer.cancel();
            return true;
        }
        let same_press = {
            let mut inner = self.inner.borrow_mut();
            match inner.recently_dismissed.take() {
                Some((recent_app, was_pinned, at))
                    if recent_app == app_id
                        && at.elapsed() <= std::time::Duration::from_millis(350) =>
                {
                    Some(was_pinned)
                }
                _ => None,
            }
        };
        match same_press {
            // A pinned list was closed by the capture-phase press on this
            // very click: finish the toggle-off instead of reopening.
            Some(true) => return false,
            // A hover-opened list was dismissed by the press: the click pins
            // it open rather than closing it in the user's face.
            Some(false) => {
                self.open_preview_now(
                    app_id, button, entry, on_activate, icon, thumbnails, false, false, true,
                );
                return true;
            }
            None => {}
        }
        self.open_preview_now(
            app_id, button, entry, on_activate, icon, thumbnails, false, false, true,
        );
        true
    }

    /// True when the active popover is pinned open by a click.
    #[cfg(test)]
    fn is_pinned(&self) -> bool {
        self.inner.borrow().pinned
    }

    /// Pointer entered a multi-window slot button.
    pub(crate) fn hover_enter(
        &self,
        app_id: &str,
        button: &Button,
        entry: &TaskbarEntry,
        on_activate: &Rc<dyn Fn(&TaskbarAction)>,
        icon: &str,
        thumbnails: &PreviewThumbnails,
    ) {
        if !uses_multi_window_preview(entry) {
            return;
        }
        {
            let mut inner = self.inner.borrow_mut();
            // A click-pinned list is owned by the click, not by hover: moving
            // across other slots must not replace or close it.
            if inner.pinned {
                return;
            }
            // Entering a slot starts a new gesture; a previous press that
            // dismissed its pinned list must not turn this hover into a
            // toggle-off when the pointer is later clicked.
            inner.recently_dismissed = None;
            if inner.active.as_ref().is_some_and(|a| a.app_id == app_id) {
                inner.button_hovered = true;
                drop(inner);
                self.close_timer.cancel();
                self.open_timer.cancel();
                return;
            }
            if inner.pending_app.as_deref() == Some(app_id) && inner.active.is_none() {
                inner.button_hovered = true;
                return;
            }
        }
        if self.inner.borrow().active.is_some() {
            self.dismiss();
        }
        {
            let mut inner = self.inner.borrow_mut();
            inner.pending_app = Some(app_id.to_string());
            inner.button_hovered = true;
            inner.popup_hovered = false;
        }
        let weak_button = Downgrade::downgrade(button);
        let this = self.clone();
        let app = app_id.to_string();
        let entry = entry.clone();
        let callback = on_activate.clone();
        let icon = icon.to_string();
        let thumbs = thumbnails.clone();
        let inner = self.inner.clone();
        self.open_timer.schedule(WINDOW_PREVIEW_HOVER_MS, move || {
            {
                let mut state = inner.borrow_mut();
                if state.pending_app.as_deref() != Some(app.as_str()) {
                    return;
                }
                state.pending_app = None;
            }
            let Some(button) = weak_button.upgrade() else {
                return;
            };
            this.open_preview_now(
                &app, &button, &entry, &callback, &icon, &thumbs, true, false, false,
            );
        });
    }

    /// Pointer left a slot button.
    pub(crate) fn hover_leave(&self, app_id: &str) {
        // A click-pinned popover is not a hover surface: moving the pointer
        // away must not schedule its close, or it would vanish while the user
        // is still deciding which window to pick.
        if self.inner.borrow().pinned {
            return;
        }
        let active = {
            let inner = self.inner.borrow();
            inner
                .active
                .as_ref()
                .filter(|active| active.app_id == app_id)
                .map(|active| (active.anchor.clone(), active.popover.clone()))
        };
        if let Some((anchor, popover)) = active {
            // Mapping the popover can synthesize a leave/enter pair on the
            // taskbar slot; the pointer is often still on the slot or has
            // already crossed into the popup surface. Checking the actual
            // pointer position avoids tearing the popup down and remapping
            // it in a 150-180ms loop. A genuinely gone pointer still gets
            // the leave grace below, so a leave right after mapping is
            // deferred rather than dismissed synchronously.
            let on_anchor = pointer_over_button(&anchor);
            let on_popup = pointer_over_popover(&popover);
            if on_anchor || on_popup {
                {
                    let mut inner = self.inner.borrow_mut();
                    if inner.active.as_ref().is_some_and(|a| a.app_id == app_id) {
                        inner.button_hovered = on_anchor;
                        if on_popup {
                            inner.popup_hovered = true;
                        }
                    }
                }
                self.close_timer.cancel();
                return;
            }
            let popup_hovered = {
                let mut inner = self.inner.borrow_mut();
                if inner.active.as_ref().is_some_and(|a| a.app_id == app_id) {
                    inner.button_hovered = false;
                    inner.popup_hovered
                } else {
                    return;
                }
            };
            if popup_hovered {
                self.close_timer.cancel();
            } else {
                self.schedule_close();
            }
            return;
        }
        let cancel_open = {
            let mut inner = self.inner.borrow_mut();
            if inner.pending_app.as_deref() == Some(app_id) {
                inner.pending_app = None;
                inner.button_hovered = false;
                true
            } else {
                false
            }
        };
        if cancel_open {
            self.open_timer.cancel();
        }
    }

    /// Pointer entered the preview popup itself.
    pub(crate) fn popup_enter(&self, app_id: &str) {
        let matched = {
            let mut inner = self.inner.borrow_mut();
            if inner.active.as_ref().is_some_and(|a| a.app_id == app_id) {
                inner.popup_hovered = true;
                // Pointer on the popover proves the click that opened it has
                // landed; a later press is a fresh gesture.
                inner.recently_dismissed = None;
                true
            } else {
                false
            }
        };
        if matched {
            self.close_timer.cancel();
        }
    }

    /// Pointer left the preview popup itself.
    pub(crate) fn popup_leave(&self, app_id: &str) {
        let should_close = {
            let mut inner = self.inner.borrow_mut();
            if inner.active.as_ref().is_some_and(|a| a.app_id == app_id) {
                inner.popup_hovered = false;
                !inner.button_hovered && !inner.pinned
            } else {
                false
            }
        };
        if should_close {
            self.schedule_close();
        }
    }

    /// A slot button is going away; cancel anything anchored to it.
    pub(crate) fn button_destroyed(&self, app_id: &str, button: &Button) {
        self.inner.borrow_mut().recently_dismissed = None;
        let (cancel_open, dismiss) = {
            let mut inner = self.inner.borrow_mut();
            let cancel_open = inner.pending_app.as_deref() == Some(app_id);
            if cancel_open {
                inner.pending_app = None;
                inner.button_hovered = false;
            }
            let dismiss = inner
                .active
                .as_ref()
                .is_some_and(|active| active.app_id == app_id && active.anchor == *button);
            (cancel_open, dismiss)
        };
        if cancel_open {
            self.open_timer.cancel();
        }
        if dismiss {
            self.dismiss();
        }
    }

    /// Tears down the active popup and every pending timer.
    pub(crate) fn dismiss(&self) {
        self.open_timer.cancel();
        self.close_timer.cancel();
        let active = {
            let mut inner = self.inner.borrow_mut();
            inner.pending_app = None;
            inner.button_hovered = false;
            inner.popup_hovered = false;
            inner.pinned = false;
            inner.active.take()
        };
        if let Some(active) = active {
            active.popover.set_can_target(false);
            active.popover.popdown();
        }
    }

    /// Outside-press dismissal: closes the active popover (hover or pinned)
    /// and remembers which app it belonged to.
    ///
    /// Capture-phase handlers run before the slot button's `clicked` signal
    /// on the very same press. Remembering the app lets [`Self::toggle`] treat
    /// that press as a toggle-off instead of reopening the list immediately.
    pub(crate) fn dismiss_for_press(&self) {
        let (app, was_pinned) = {
            let inner = self.inner.borrow();
            (
                inner.active.as_ref().map(|active| active.app_id.clone()),
                inner.pinned,
            )
        };
        self.dismiss();
        if let Some(app) = app {
            self.inner.borrow_mut().recently_dismissed =
                Some((app, was_pinned, Instant::now()));
        }
    }

    /// Forgets a recorded toggle-off after a press that did not land on a
    /// taskbar slot.
    pub(crate) fn clear_toggle_memory(&self) {
        self.inner.borrow_mut().recently_dismissed = None;
    }

    /// Synchronizes the active preview with a fresh taskbar snapshot without
    /// tearing down or remapping the popover when the slot list is unchanged.
    pub(crate) fn on_render(
        &self,
        entries: &[TaskbarEntry],
        on_activate: &Rc<dyn Fn(&TaskbarAction)>,
        thumbnails: &PreviewThumbnails,
    ) {
        self.open_timer.cancel();
        // A fresh compositor snapshot is a new user-visible state; a stale
        // press memory must never swallow the next click on a slot.
        self.inner.borrow_mut().recently_dismissed = None;
        let active = {
            let mut inner = self.inner.borrow_mut();
            if inner.pending_app.is_some() {
                inner.pending_app = None;
                if inner.active.is_none() {
                    inner.button_hovered = false;
                    inner.popup_hovered = false;
                }
            }
            inner
                .active
                .as_ref()
                .map(|active| (active.app_id.clone(), active.preview_items.clone()))
        };
        let Some((app_id, preview_items)) = active else {
            return;
        };
        let Some(entry) = entries.iter().find(|entry| entry.app_id == app_id) else {
            self.dismiss();
            return;
        };
        if !uses_multi_window_preview(entry) {
            self.dismiss();
            return;
        }
        let items = entry.preview_items().unwrap_or_default();
        if items != preview_items {
            self.update_active_rows(&app_id, entry, items, on_activate, thumbnails);
        }
    }

    fn update_active_rows(
        &self,
        app_id: &str,
        entry: &TaskbarEntry,
        items: Vec<WindowPreviewItem>,
        on_activate: &Rc<dyn Fn(&TaskbarAction)>,
        thumbnails: &PreviewThumbnails,
    ) {
        let (heading, rows) = {
            let inner = self.inner.borrow();
            let Some(active) = inner.active.as_ref().filter(|a| a.app_id == app_id) else {
                return;
            };
            (active.heading.clone(), active.rows.clone())
        };
        heading.set_label(&format!("{} · {} windows", entry.name, entry.windows.len()));
        let provider = thumbnails.borrow().clone();
        while let Some(child) = rows.first_child() {
            rows.remove(&child);
        }
        for item in &items {
            rows.append(&window_preview_row(
                item,
                &entry.icon,
                &provider,
                on_activate,
                self,
            ));
        }
        let mut inner = self.inner.borrow_mut();
        if let Some(active) = inner.active.as_mut().filter(|a| a.app_id == app_id) {
            active.preview_items = items;
        }
    }

    /// Detaches the active preview before the taskbar slots are rebuilt while
    /// leaving its popover widget alive for re-anchoring on the fresh button.
    pub(crate) fn take_active_for_rebuild(&self) -> Option<ActiveWindowPreview> {
        self.open_timer.cancel();
        self.close_timer.cancel();
        let mut inner = self.inner.borrow_mut();
        inner.pending_app = None;
        let active = inner.active.take();
        if active.is_none() {
            inner.button_hovered = false;
            inner.popup_hovered = false;
            inner.pinned = false;
        }
        active
    }

    /// Re-anchors a carried preview to a recreated slot button and remaps it.
    pub(crate) fn adopt_active(
        &self,
        mut active: ActiveWindowPreview,
        anchor: &Button,
        entry: &TaskbarEntry,
        on_activate: &Rc<dyn Fn(&TaskbarAction)>,
        thumbnails: &PreviewThumbnails,
    ) {
        active.popover.set_can_target(false);
        active.popover.popdown();
        if active.popover.parent().is_some() {
            active.popover.unparent();
        }
        active.popover.set_parent(anchor);
        active.anchor = anchor.clone();
        active
            .heading
            .set_label(&format!("{} · {} windows", entry.name, entry.windows.len()));
        let items = entry.preview_items().unwrap_or_default();
        if items != active.preview_items {
            let provider = thumbnails.borrow().clone();
            while let Some(child) = active.rows.first_child() {
                active.rows.remove(&child);
            }
            for item in &items {
                active.rows.append(&window_preview_row(
                    item,
                    &entry.icon,
                    &provider,
                    on_activate,
                    self,
                ));
            }
            active.preview_items = items;
        }
        active.shown_at = Instant::now();
        let (button_hovered, popup_hovered, pinned) = {
            let mut inner = self.inner.borrow_mut();
            inner.active = Some(active);
            (inner.button_hovered, inner.popup_hovered, inner.pinned)
        };
        {
            let inner = self.inner.borrow();
            if let Some(active) = inner.active.as_ref() {
                active.popover.set_can_target(true);
                active.popover.popup();
            }
        }
        if !pinned && !button_hovered && !popup_hovered {
            self.schedule_close();
        }
    }

    /// Drops a carried preview when its app lost the multi-window slot.
    pub(crate) fn drop_carried(&self, active: ActiveWindowPreview) {
        active.popover.set_can_target(false);
        active.popover.popdown();
        let mut inner = self.inner.borrow_mut();
        inner.button_hovered = false;
        inner.popup_hovered = false;
        inner.pinned = false;
    }

    fn schedule_close(&self) {
        let this = self.clone();
        self.close_timer.schedule(WINDOW_PREVIEW_HIDE_MS, move || {
            let should_close = {
                let inner = this.inner.borrow();
                inner.active.is_some()
                    && !inner.pinned
                    && !inner.button_hovered
                    && !inner.popup_hovered
            };
            if should_close {
                this.dismiss();
            }
        });
    }

    fn on_popup_closed(&self, app_id: &str, popover: &gtk::Popover) {
        let matched = {
            let mut inner = self.inner.borrow_mut();
            if inner
                .active
                .as_ref()
                .is_some_and(|a| a.app_id == app_id && a.popover == *popover)
            {
                inner.active = None;
                inner.pending_app = None;
                inner.button_hovered = false;
                inner.popup_hovered = false;
                inner.pinned = false;
                true
            } else {
                false
            }
        };
        if matched {
            self.open_timer.cancel();
            self.close_timer.cancel();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_preview_now(
        &self,
        app_id: &str,
        anchor: &Button,
        entry: &TaskbarEntry,
        on_activate: &Rc<dyn Fn(&TaskbarAction)>,
        icon: &str,
        thumbnails: &PreviewThumbnails,
        button_hovered: bool,
        popup_hovered: bool,
        pinned: bool,
    ) {
        if !uses_multi_window_preview(entry) {
            return;
        }
        self.dismiss();
        let popup = build_window_preview_popup(anchor, entry, icon, on_activate, thumbnails, self);
        let preview_items = entry.preview_items().unwrap_or_default();
        {
            let mut inner = self.inner.borrow_mut();
            inner.active = Some(ActiveWindowPreview {
                app_id: app_id.to_string(),
                popover: popup.popover.clone(),
                heading: popup.heading,
                rows: popup.rows,
                anchor: anchor.clone(),
                preview_items,
                shown_at: Instant::now(),
            });
            inner.button_hovered = button_hovered;
            inner.popup_hovered = popup_hovered;
            inner.pinned = pinned;
            inner.recently_dismissed = None;
        }
        popup.popover.set_can_target(true);
        popup.popover.popup();
        if !pinned && !button_hovered && !popup_hovered {
            // Keep the restored preview from lingering if the pointer already
            // left while the snapshot update was in flight.
            self.schedule_close();
        }
    }
}

struct WindowPreviewPopup {
    popover: gtk::Popover,
    heading: Label,
    rows: GtkBox,
}

/// True when the pointer is inside `button`'s allocated rectangle on its
/// native surface. Used to filter synthetic leave events while mapping a
/// popover anchored above a panel slot.
fn pointer_over_button(button: &Button) -> bool {
    if !button.is_mapped() {
        return false;
    }
    let Some((surface, x, y)) = pointer_surface_position() else {
        return false;
    };
    let Some(native) = button.native() else {
        return false;
    };
    if NativeExt::surface(&native).as_ref() != Some(&surface) {
        return false;
    }
    let Some(root) = button.root() else {
        return false;
    };
    let Some(bounds) = button.compute_bounds(&root) else {
        return false;
    };
    let left = f64::from(bounds.x());
    let top = f64::from(bounds.y());
    let right = left + f64::from(bounds.width());
    let bottom = top + f64::from(bounds.height());
    x >= left && x < right && y >= top && y < bottom
}

fn pointer_over_popover(popover: &gtk::Popover) -> bool {
    if !popover.is_mapped() {
        return false;
    }
    let Some((surface, _, _)) = pointer_surface_position() else {
        return false;
    };
    NativeExt::surface(popover).as_ref() == Some(&surface)
}

fn pointer_surface_position() -> Option<(gtk::gdk::Surface, f64, f64)> {
    let display = gtk::gdk::Display::default()?;
    let seat = display.default_seat()?;
    let pointer = seat.pointer()?;
    let (surface, x, y) = pointer.surface_at_position();
    Some((surface?, x, y))
}

/// Builds the compact hover switcher anchored above a taskbar slot.
fn build_window_preview_popup(
    anchor: &Button,
    entry: &TaskbarEntry,
    icon: &str,
    on_activate: &Rc<dyn Fn(&TaskbarAction)>,
    thumbnails: &PreviewThumbnails,
    preview: &WindowPreview,
) -> WindowPreviewPopup {
    let popover = surface_popover("tupai-window-preview");
    popover.set_parent(anchor);
    popover.set_position(gtk::PositionType::Top);
    popover.set_halign(Align::Center);
    popover.set_autohide(false);
    popover.set_offset(0, 2);
    popover.set_can_focus(false);
    popover.set_focusable(false);
    popover.set_default_widget(gtk::Widget::NONE);

    let sheet = GtkBox::new(Orientation::Vertical, 4);
    sheet.set_size_request(PREVIEW_SHEET_WIDTH, -1);

    let heading = label(
        &format!("{} · {} windows", entry.name, entry.windows.len()),
        Some("tupai-window-preview-heading"),
    );
    heading.set_ellipsize(gtk::pango::EllipsizeMode::End);
    heading.set_max_width_chars(30);
    sheet.append(&heading);

    let rows = GtkBox::new(Orientation::Vertical, 4);
    let provider = thumbnails.borrow().clone();
    for item in entry.preview_items().unwrap_or_default() {
        rows.append(&window_preview_row(
            &item,
            icon,
            &provider,
            on_activate,
            preview,
        ));
    }
    let scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .propagate_natural_height(true)
        .max_content_height(PREVIEW_MAX_CONTENT_HEIGHT)
        .kinetic_scrolling(false)
        .child(&rows)
        .build();
    scroller.add_css_class("tupai-window-preview-scroller");
    sheet.append(&scroller);

    let motion = gtk::EventControllerMotion::new();
    {
        let preview = preview.clone();
        let app_id = entry.app_id.clone();
        motion.connect_enter(move |_, _, _| preview.popup_enter(&app_id));
    }
    {
        let preview = preview.clone();
        let app_id = entry.app_id.clone();
        motion.connect_leave(move |_| preview.popup_leave(&app_id));
    }
    sheet.add_controller(motion);

    popover.set_child(Some(&sheet));
    popover.connect_closed({
        let preview = preview.clone();
        let app_id = entry.app_id.clone();
        move |popover| preview.on_popup_closed(&app_id, popover)
    });
    WindowPreviewPopup {
        popover,
        heading,
        rows,
    }
}

/// One row of the hover switcher: focus target, state badges and close button.
fn window_preview_row(
    item: &WindowPreviewItem,
    icon: &str,
    provider: &Option<ThumbnailProvider>,
    on_activate: &Rc<dyn Fn(&TaskbarAction)>,
    preview: &WindowPreview,
) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 4);
    row.add_css_class("tupai-window-preview-row");
    if item.focused {
        row.add_css_class("tupai-window-preview-focused");
    }
    if item.minimized {
        row.add_css_class("tupai-window-preview-minimized");
    }

    let open = Button::new();
    open.add_css_class("tupai-window-preview-open");
    open.set_hexpand(true);
    open.set_can_focus(false);
    open.set_focus_on_click(false);
    let content = GtkBox::new(Orientation::Horizontal, 8);
    content.set_valign(Align::Center);
    if let Some(texture) = provider.as_ref().and_then(|lookup| lookup(item.id)) {
        // `Picture` reports the compositor texture's raw dimensions (often
        // 400x250) as its natural size. Hold a fixed-size slot open with a
        // spacer and paint the picture as a non-measuring clipped overlay so
        // the row stays compact and uniform.
        let thumb = Overlay::new();
        thumb.add_css_class("tupai-window-preview-thumb");
        thumb.set_size_request(PREVIEW_THUMB_WIDTH, PREVIEW_THUMB_HEIGHT);
        let spacer = GtkBox::new(Orientation::Vertical, 0);
        spacer.set_size_request(PREVIEW_THUMB_WIDTH, PREVIEW_THUMB_HEIGHT);
        thumb.set_child(Some(&spacer));
        let picture = Picture::for_paintable(&texture);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_overflow(gtk::Overflow::Hidden);
        thumb.add_overlay(&picture);
        thumb.set_measure_overlay(&picture, false);
        thumb.set_clip_overlay(&picture, true);
        content.append(&thumb);
    } else {
        let icon_box = GtkBox::new(Orientation::Vertical, 0);
        icon_box.add_css_class("tupai-window-preview-icon");
        icon_box.set_size_request(PREVIEW_THUMB_WIDTH, PREVIEW_THUMB_HEIGHT);
        icon_box.set_halign(Align::Center);
        icon_box.set_valign(Align::Center);
        let glyph = app_icon(icon, 24);
        glyph.set_halign(Align::Center);
        glyph.set_valign(Align::Center);
        glyph.set_vexpand(true);
        icon_box.append(&glyph);
        content.append(&icon_box);
    }

    let text = GtkBox::new(Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.set_valign(Align::Center);
    let title = label(&item.title, Some("tupai-window-preview-title"));
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_max_width_chars(24);
    title.set_hexpand(true);
    text.append(&title);
    let meta = GtkBox::new(Orientation::Horizontal, 5);
    meta.set_valign(Align::Center);
    meta.append(&label(
        &item.workspace_tag,
        Some("tupai-window-preview-tag"),
    ));
    if let Some(state) = item.state_label {
        let state_label = label(state, Some("tupai-window-preview-state"));
        if item.focused {
            state_label.add_css_class("tupai-window-preview-state-focused");
        }
        if item.minimized {
            state_label.add_css_class("tupai-window-preview-state-minimized");
        }
        meta.append(&state_label);
    }
    text.append(&meta);
    content.append(&text);
    open.set_child(Some(&content));
    {
        let item = item.clone();
        let callback = on_activate.clone();
        let preview = preview.clone();
        open.connect_clicked(move |_| {
            callback(&item.focus_action());
            preview.dismiss();
            preview.clear_toggle_memory();
        });
    }
    row.append(&open);

    // Per-row minimize/restore: toggles this exact window without touching
    // the rest of the group. A minimized row restores through focus, matching
    // the compositor's restore-on-focus contract.
    let toggle = Button::new();
    toggle.add_css_class("tupai-window-preview-minimize");
    toggle.set_valign(Align::Center);
    toggle.set_can_focus(false);
    toggle.set_focus_on_click(false);
    toggle.set_child(Some(&Image::from_icon_name(if item.minimized {
        "window-restore-symbolic"
    } else {
        "window-minimize-symbolic"
    })));
    let toggle_label = if item.minimized {
        format!("Restore {}", item.title)
    } else {
        format!("Minimize {}", item.title)
    };
    toggle.update_property(&[gtk::accessible::Property::Label(&toggle_label)]);
    toggle.set_tooltip_text(Some(if item.minimized {
        "Restore"
    } else {
        "Minimize"
    }));
    {
        let item = item.clone();
        let callback = on_activate.clone();
        toggle.connect_clicked(move |_| {
            // Keep the popup alive so the snapshot can rebuild the row's
            // state; the popover closes itself if the group shrinks to one.
            callback(&item.toggle_action());
        });
    }
    row.append(&toggle);

    let close = Button::with_label("×");
    close.add_css_class("tupai-window-preview-close");
    close.set_valign(Align::Center);
    close.set_can_focus(false);
    close.set_focus_on_click(false);
    close.update_property(&[gtk::accessible::Property::Label(&format!(
        "Close {}",
        item.title
    ))]);
    {
        let item = item.clone();
        let callback = on_activate.clone();
        close.connect_clicked(move |_| {
            // Keep the popup alive: the next window snapshot rebuilds it with
            // the remaining rows, or leaves it closed when <= 1 window remains.
            callback(&item.close_action());
        });
    }
    row.append(&close);
    row
}

/// Pixels the workspace strip travels for one wheel notch.
///
/// A notch is a deliberate flick: roughly a ninth of a 1080p output, which
/// reads as the same distance as a hard trackpad swipe without overshooting a
/// workspace per tick.
pub const PAN_NOTCH_PIXELS: f64 = 120.0;
/// Gain applied to smooth (touchpad) deltas, which arrive in logical pixels.
///
/// Slightly above 1:1 so a short two-finger flick still crosses the strip
/// instead of creeping a few pixels per event.
pub const PAN_SMOOTH_GAIN: f64 = 2.5;
/// Center-to-center spacing between workspace stations on the panel track (px).
pub const WORKSPACE_STATION_STEP: f64 = 12.0;
/// Width of the active gliding accent thumb on the panel indicator track (px).
pub const WORKSPACE_THUMB_WIDTH: f64 = 11.0;
/// Height of the active gliding accent thumb on the panel indicator track (px).
pub const WORKSPACE_THUMB_HEIGHT: f64 = 5.0;
/// Height of the panel workspace indicator drawing area (px).
pub const WORKSPACE_TRACK_HEIGHT: i32 = 14;
/// Permille travel per logical pixel of smooth scroll directly over the pill.
pub const WORKSPACE_PILL_SMOOTH_PERMILLE_PER_PX: f64 = 20.0;

/// One rendered segment of the gliding workspace thumb.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThumbSegment {
    /// Horizontal center inside the track in logical pixels.
    pub center_x: f64,
    /// Opacity factor in `0.0..=1.0`.
    pub alpha: f64,
}

/// Primary thumb plus an optional wrap-around split sibling at the ring seam.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThumbPlacement {
    pub primary: ThumbSegment,
    pub wrapped: Option<ThumbSegment>,
}

/// Wraps a signed permille value cleanly into `[0, count * 1000)`.
#[must_use]
pub fn wrap_permille(permille: i64, count: usize) -> u32 {
    if count == 0 {
        return 0;
    }
    let ring = (count as i64) * 1000;
    permille.rem_euclid(ring) as u32
}

/// Converts a wrapped `pos_permille` into continuous workspace units `[0.0, count)`.
#[must_use]
pub fn permille_to_fraction(pos_permille: u32, count: usize) -> f64 {
    if count <= 1 {
        return 0.0;
    }
    f64::from(wrap_permille(i64::from(pos_permille), count)) / 1000.0
}

/// Preferred drawing track width in logical pixels for `count` workspaces.
#[must_use]
pub fn workspace_track_width(count: usize) -> i32 {
    (count.max(1) as f64 * WORKSPACE_STATION_STEP).ceil() as i32
}

/// Horizontal center of station `index` (`0..count`) inside a track of `width` px.
#[must_use]
pub fn workspace_station_center_x(index: usize, count: usize, width: f64) -> f64 {
    if count <= 1 || width <= 0.0 {
        return width.max(0.0) * 0.5;
    }
    let cell = width / count as f64;
    (index.min(count - 1) as f64 + 0.5) * cell
}

/// Computes the gliding thumb position(s), splitting smoothly across the wrap
/// seam between the last workspace (`count - 1`) and the first (`0`).
#[must_use]
pub fn workspace_thumb_placement(pos_permille: u32, count: usize, width: f64) -> ThumbPlacement {
    if count <= 1 || width <= 0.0 || !width.is_finite() {
        return ThumbPlacement {
            primary: ThumbSegment {
                center_x: width.max(0.0) * 0.5,
                alpha: 1.0,
            },
            wrapped: None,
        };
    }
    let cell = width / count as f64;
    let frac = permille_to_fraction(pos_permille, count);
    let last_station = (count - 1) as f64;
    if frac <= last_station {
        return ThumbPlacement {
            primary: ThumbSegment {
                center_x: (0.5 + frac) * cell,
                alpha: 1.0,
            },
            wrapped: None,
        };
    }
    let seam_t = (frac - last_station).clamp(0.0, 1.0);
    let departing_alpha = (1.0 - seam_t * seam_t).clamp(0.0, 1.0);
    let arriving_alpha = (1.0 - (1.0 - seam_t) * (1.0 - seam_t)).clamp(0.0, 1.0);
    ThumbPlacement {
        primary: ThumbSegment {
            center_x: (0.5 + last_station + seam_t) * cell,
            alpha: departing_alpha,
        },
        wrapped: Some(ThumbSegment {
            center_x: (0.5 - (1.0 - seam_t)) * cell,
            alpha: arriving_alpha,
        }),
    }
}

/// Maps a pointer X coordinate inside the workspace track back into a wrapped
/// `pos_permille` in `[0, count * 1000)`.
#[must_use]
pub fn pointer_x_to_permille(x: f64, count: usize, width: f64) -> u32 {
    if count <= 1 || width <= 0.0 || !x.is_finite() {
        return 0;
    }
    let cell = width / count as f64;
    let frac = x / cell - 0.5;
    let raw_permille = (frac * 1000.0).round() as i64;
    wrap_permille(raw_permille, count)
}

/// Maps a pointer X coordinate inside the workspace track to a `0`-based
/// station index for plain clicks.
#[must_use]
pub fn pointer_x_to_workspace_index(x: f64, count: usize, width: f64) -> usize {
    if count <= 1 || width <= 0.0 || !x.is_finite() {
        return 0;
    }
    let cell = width / count as f64;
    ((x / cell).floor() as isize).clamp(0, count as isize - 1) as usize
}

/// Converts one panel scroll event into a `Command::PanWorkspace` pixel delta.
///
/// Positive scroll (content moving up / two fingers down) advances the strip to
/// the next workspace, matching the wheel feel of the workspace pill and the
/// compositor's own wallpaper scroll.
#[must_use]
pub fn pan_delta_px(is_wheel: bool, dy: f64) -> Option<i32> {
    if dy == 0.0 || !dy.is_finite() {
        return None;
    }
    let px = if is_wheel {
        dy.signum() * PAN_NOTCH_PIXELS
    } else {
        dy * PAN_SMOOTH_GAIN
    };
    let rounded = px.round() as i32;
    (rounded != 0).then_some(rounded)
}

/// Accumulates smooth panel scroll deltas and emits whole-pixel `PanWorkspace`
/// steps while preserving sub-pixel remainders across micro-scroll events.
#[must_use]
pub fn accumulate_pan_delta(acc: &mut f64, is_wheel: bool, dy: f64) -> Option<i32> {
    if dy == 0.0 || !dy.is_finite() {
        return None;
    }
    if is_wheel {
        *acc = 0.0;
        return pan_delta_px(true, dy);
    }
    *acc += dy;
    if let Some(px) = pan_delta_px(false, *acc) {
        *acc -= f64::from(px) / PAN_SMOOTH_GAIN;
        Some(px)
    } else {
        None
    }
}

/// Accumulates smooth scroll deltas over `tupai-workspace-pill` into wrapped
/// `SetCameraPos(permille)` updates.
#[must_use]
pub fn accumulate_pill_seek_permille(
    acc: &mut f64,
    current_permille: u32,
    count: usize,
    delta: f64,
) -> Option<u32> {
    if count <= 1 || delta == 0.0 || !delta.is_finite() {
        return None;
    }
    *acc += delta * WORKSPACE_PILL_SMOOTH_PERMILLE_PER_PX;
    let whole = acc.round() as i64;
    if whole == 0 {
        return None;
    }
    *acc -= whole as f64;
    Some(wrap_permille(i64::from(current_permille) + whole, count))
}

/// Formats the uppercase keyboard layout pill label (e.g. `US`, `ID`, `DE`).
#[must_use]
pub fn format_layout_code(code: &str) -> String {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        "??".to_string()
    } else {
        trimmed.to_ascii_uppercase()
    }
}

/// Formats the keyboard layout pill tooltip.
#[must_use]
pub fn format_layout_tooltip(name: &str, code: &str) -> String {
    let trimmed = name.trim();
    let display = if trimmed.is_empty() {
        format_layout_code(code)
    } else {
        trimmed.to_string()
    };
    format!("Keyboard layout: {display} (click or press Super+Space to switch)")
}

/// Minute-accurate clock that can feed several labels (panel, islands, HUD).
#[derive(Clone)]
pub struct Clock {
    labels: Rc<RefCell<Vec<Label>>>,
    use_24h: Rc<Cell<bool>>,
    timer: Rc<RefCell<Option<gtk::glib::SourceId>>>,
}

impl Clock {
    pub fn new() -> Self {
        let labels: Rc<RefCell<Vec<Label>>> = Rc::new(RefCell::new(Vec::new()));
        let use_24h = Rc::new(Cell::new(false));
        let timer: Rc<RefCell<Option<gtk::glib::SourceId>>> = Rc::new(RefCell::new(None));

        let update_labels = labels.clone();
        let update_24h = use_24h.clone();
        let mut last_minute = current_minute();
        let mut seconds = delima_ipc::prefs::enabled("seconds");
        let id = gtk::glib::timeout_add_seconds_local(1, move || {
            let minute = current_minute();
            let enabled = delima_ipc::prefs::enabled("seconds");
            if minute != last_minute || seconds || enabled {
                seconds = enabled;
                last_minute = minute;
                let text = now_text(update_24h.get());
                for label in update_labels.borrow().iter() {
                    label.set_label(&text);
                }
            }
            gtk::glib::ControlFlow::Continue
        });
        *timer.borrow_mut() = Some(id);

        Self {
            labels,
            use_24h,
            timer,
        }
    }

    /// Creates and registers a new clock label.
    pub fn label(&self) -> Label {
        let label = Label::new(Some(&now_text(self.use_24h.get())));
        label.add_css_class("tupai-clock");
        label.set_halign(Align::Start);
        self.labels.borrow_mut().push(label.clone());
        label
    }

    /// Switches between 12-hour (`false`) and 24-hour (`true`) formatting live.
    pub fn set_24h(&self, use_24h: bool) {
        if self.use_24h.replace(use_24h) == use_24h {
            return;
        }
        let text = now_text(use_24h);
        for label in self.labels.borrow().iter() {
            label.set_label(&text);
        }
    }

    /// Stops the timer (window teardown).
    pub fn stop(&self) {
        if let Some(source) = self.timer.borrow_mut().take() {
            source.remove();
        }
    }
}

fn current_minute() -> i64 {
    gtk::glib::DateTime::now_local()
        .ok()
        .map(|dt| dt.to_unix() / 60)
        .unwrap_or(0)
}

/// Formats one instant for the panel / island clock (`12h` or `24h`).
#[must_use]
pub fn format_clock_time(dt: &gtk::glib::DateTime, use_24h: bool) -> String {
    let fmt = if use_24h {
        "%b %e %H:%M"
    } else {
        "%b %e %l:%M %p"
    };
    dt.format(fmt)
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|_| "--:--".into())
}

fn now_text(use_24h: bool) -> String {
    let Ok(now) = gtk::glib::DateTime::now_local() else {
        return "--:--".into();
    };
    if delima_ipc::prefs::enabled("seconds") {
        return now
            .format(if use_24h {
                "%b %e %H:%M:%S"
            } else {
                "%b %e %l:%M:%S %p"
            })
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
    }
    format_clock_time(&now, use_24h)
}

/// Fixed slot for the Side Panel notification icon, sized to fit the panel's
/// indicator metrics while leaving room for the compact corner badge. The
/// badge is an overlay child, so its digits never change the bar's width.
const NOTIFICATION_ICON_SLOT_W: i32 = 28;
/// Slightly shorter than wide so the Compact panel preset stays at 34 px.
const NOTIFICATION_ICON_SLOT_H: i32 = 26;
/// Glyph extent inside the fixed slot.
const NOTIFICATION_ICON_SIZE: i32 = 16;
/// Visual badge ceiling; larger counts render as `99+`.
const NOTIFICATION_BADGE_CAP: usize = 99;

fn unread_notifications_text(count: usize) -> String {
    match count {
        0 => "No unread notifications".to_string(),
        1 => "1 unread notification".to_string(),
        n => format!("{n} unread notifications"),
    }
}

fn notification_trigger_label(count: usize) -> String {
    if count == 0 {
        "Side Panel".to_string()
    } else {
        format!("Side Panel, {}", unread_notifications_text(count))
    }
}

/// Builds the Side Panel trigger's fixed icon slot with a non-targetable
/// badge layered over it. The overlay badge never contributes to the slot's
/// horizontal measurement, so showing or changing the count cannot move
/// neighboring panel/island icons.
pub(crate) fn notification_badge_slot() -> (Overlay, Label) {
    let slot = Overlay::new();
    slot.add_css_class("tupai-notification-slot");
    slot.set_size_request(NOTIFICATION_ICON_SLOT_W, NOTIFICATION_ICON_SLOT_H);
    slot.set_halign(Align::Center);
    slot.set_valign(Align::Center);

    // Anchor the bell lower-left inside the slot so the top-right badge tucks
    // into the corner instead of covering the glyph body.
    let icon = Image::from_icon_name("preferences-system-notifications-symbolic");
    icon.set_pixel_size(NOTIFICATION_ICON_SIZE);
    icon.set_halign(Align::Start);
    icon.set_valign(Align::End);
    icon.set_margin_start(2);
    icon.set_margin_bottom(2);
    slot.set_child(Some(&icon));

    let badge = Label::new(Some("0"));
    badge.add_css_class("tupai-badge");
    badge.add_css_class("tupai-badge-overlay");
    badge.set_halign(Align::End);
    badge.set_valign(Align::Start);
    badge.set_margin_top(1);
    badge.set_margin_end(1);
    badge.set_xalign(0.5);
    badge.set_yalign(0.5);
    badge.set_can_target(false);
    badge.set_visible(false);
    slot.add_overlay(&badge);
    (slot, badge)
}

/// Updates the visual badge text and the accessible description. The visible
/// text caps at `99+`; the trigger and badge keep the real unread count for
/// assistive technologies.
pub(crate) fn update_notification_badge(badge: &Label, trigger: &Button, count: usize) {
    let visible = if count > NOTIFICATION_BADGE_CAP {
        "99+".to_string()
    } else {
        count.to_string()
    };
    let accessible = unread_notifications_text(count);
    let trigger_label = notification_trigger_label(count);
    badge.set_label(&visible);
    badge.set_visible(count > 0);
    badge.set_can_target(false);
    badge.update_property(&[gtk::accessible::Property::Label(&accessible)]);
    trigger.set_tooltip_text(Some(&trigger_label));
    trigger.update_property(&[gtk::accessible::Property::Label(&trigger_label)]);
}

type ScrollSlot<T> = Rc<RefCell<Option<Rc<dyn Fn(T)>>>>;

/// Reserves a stable width for the OSK panel label across every localized
/// state/mode pair so toggling the keyboard never shifts neighboring items.
fn lock_osk_indicator_width(label: &Label) {
    let mut max_chars = 0_i32;
    let mut max_px = 0_i32;
    for visible in [false, true] {
        for mode in [
            ControlModeWire::Normal,
            ControlModeWire::Armed,
            ControlModeWire::Control,
        ] {
            let text = crate::osk::panel_indicator_text(visible, mode);
            max_chars = max_chars.max(text.chars().count() as i32);
            let layout = label.create_pango_layout(Some(&text));
            let (width, _) = layout.pixel_size();
            max_px = max_px.max(width);
        }
    }
    if max_px > 0 {
        label.set_size_request(max_px + 2, -1);
    } else if max_chars > 0 {
        label.set_width_chars(max_chars);
    }
}

/// Dispatches a non-primary button from the keyboard indicator so the panel's
/// always-primary click path cannot also toggle on the same press.
fn dispatch_osk_pointer(slot: &ScrollSlot<u32>, button: u32) {
    if button == gtk::gdk::BUTTON_PRIMARY {
        return;
    }
    if let Some(callback) = slot.borrow().as_ref() {
        callback(button);
    }
}

/// Bottom panel pinned to the desktop.
#[derive(Clone)]
pub struct BottomPanel {
    root: GtkBox,
    clock_button: Button,
    launcher: GtkBox,
    layout_button: Button,
    layout_label: Label,
    keyboard_button: Button,
    keyboard_label: Label,
    osk_visible: Rc<Cell<bool>>,
    gamepad_mode: Rc<Cell<ControlModeWire>>,
    tray: GtkBox,
    workspace: GtkBox,
    workspace_area: DrawingArea,
    /// `(pos_permille, active_index, count)` driving the proportional workspace indicator.
    workspace_camera: Rc<Cell<(u32, usize, usize)>>,
    sidepanel_button: Button,
    badge: Label,
    /// Requested preset, and the one currently applied to the widget.
    ///
    /// Tracked separately so the first call still applies its class and size
    /// request even when it equals the requested default.
    size: Cell<PanelSize>,
    /// Taskbar icon size in logical pixels, independent of the preset.
    icon_size: Cell<i32>,
    /// `(preset, height, icon size)` last written to the widget.
    applied: Cell<Option<(PanelSize, i32, i32)>>,
    /// Taskbar contents: pinned apps plus the compositor's running windows.
    taskbar: Rc<RefCell<Taskbar>>,
    /// Activation callback preserved across re-renders.
    on_activate: TaskbarCallback,
    /// Volume button & icon in the tray, updated when volume changes.
    volume_button: Rc<RefCell<Option<Button>>>,
    volume_icon: Rc<RefCell<Option<Image>>>,
    /// Bluetooth button & icon in the tray, hidden when no adapter exists.
    bluetooth_button: Rc<RefCell<Option<Button>>>,
    bluetooth_icon: Rc<RefCell<Option<Image>>>,
    on_volume_scroll: ScrollSlot<f64>,
    on_workspace_scroll: ScrollSlot<isize>,
    on_workspace_click: ScrollSlot<usize>,
    on_workspace_overview_click: ScrollSlot<()>,
    on_camera_seek: ScrollSlot<u32>,
    /// Scroll over the panel chrome pans the continuous workspace strip.
    on_pan_scroll: ScrollSlot<i32>,
    on_tray_click: ScrollSlot<TrayPage>,
    on_layout_click: ScrollSlot<()>,
    on_osk_click: ScrollSlot<()>,
    on_osk_pointer: ScrollSlot<u32>,
    on_sidepanel_click: ScrollSlot<()>,
    /// Full screenshot on click; the right-click menu drives every capture mode.
    on_screenshot_click: ScrollSlot<bool>,
    /// Record Screen menu hook (`true` = region).
    on_record_click: ScrollSlot<bool>,
    /// Opens the standalone DELIMA Capture app.
    on_open_capture_click: ScrollSlot<()>,
    /// Live recording pill shown only while a recording is active.
    rec_pill: Button,
    rec_label: Label,
    on_record_stop: ScrollSlot<()>,
    /// Pin model and installed apps, once a shell wires them.
    ///
    /// The context menus read them at click time, so a re-render is never
    /// needed to see a fresh pin list.
    pins: Rc<RefCell<Option<PinState>>>,
    apps: Rc<RefCell<Vec<DesktopApp>>>,
    /// Hover switcher controller shared across taskbar rerenders.
    preview: WindowPreview,
    /// Optional cached compositor thumbnail lookup for preview rows.
    thumbnails: PreviewThumbnails,
    /// Live taskbar slot widgets reused across unchanged snapshot renders.
    slots: Rc<RefCell<Vec<TaskbarSlot>>>,
}

impl BottomPanel {
    pub fn new(clock: &Clock) -> Self {
        let root = glass_box(Orientation::Horizontal, 0, "tupai-panel");
        let center = gtk::CenterBox::new();
        center.set_hexpand(true);

        let clock_box = GtkBox::new(Orientation::Horizontal, 8);
        clock_box.set_valign(Align::Center);
        let clock_icon = Image::from_icon_name("preferences-system-time-symbolic");
        clock_icon.add_css_class("tupai-dim");
        clock_box.append(&clock_icon);
        clock_box.append(&clock.label());

        let clock_button = Button::new();
        clock_button.add_css_class("tupai-indicator");
        clock_button.add_css_class("tupai-clock-button");
        clock_button.set_valign(Align::Center);
        clock_button.set_tooltip_text(Some("Calendar"));
        clock_button.update_property(&[gtk::accessible::Property::Label("Calendar")]);
        clock_button.set_child(Some(&clock_box));

        let on_tray_click: ScrollSlot<TrayPage> = Rc::new(RefCell::new(None));
        {
            let slot = on_tray_click.clone();
            clock_button.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(TrayPage::Calendar);
                }
            });
        }

        let launcher = GtkBox::new(Orientation::Horizontal, 6);
        launcher.add_css_class("tupai-launcher");
        launcher.set_halign(Align::Center);
        launcher.set_valign(Align::Center);

        let indicators = GtkBox::new(Orientation::Horizontal, 4);
        indicators.set_valign(Align::Center);
        indicators.set_halign(Align::End);

        let tray = GtkBox::new(Orientation::Horizontal, 4);
        tray.set_valign(Align::Center);
        tray.add_css_class("tupai-tray-cluster");

        let layout_label = Label::new(None);
        layout_label.add_css_class("tupai-layout-code");
        let layout_button = Button::new();
        layout_button.add_css_class("tupai-indicator");
        layout_button.add_css_class("tupai-layout-pill");
        layout_button.set_valign(Align::Center);
        layout_button.set_child(Some(&layout_label));
        layout_button.set_visible(false);

        let on_layout_click: ScrollSlot<()> = Rc::new(RefCell::new(None));
        {
            let slot = on_layout_click.clone();
            layout_button.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(());
                }
            });
        }

        let keyboard_label = Label::new(None);
        keyboard_label.add_css_class("tupai-osk-state");
        keyboard_label.set_xalign(0.5);
        keyboard_label.set_halign(Align::Center);
        let keyboard_button = Button::new();
        keyboard_button.add_css_class("tupai-indicator");
        keyboard_button.add_css_class("tupai-osk-indicator");
        keyboard_button.set_valign(Align::Center);
        keyboard_button.set_child(Some(&keyboard_label));
        let keyboard_tip = tupai::i18n::tr("osk.indicator.tooltip");
        keyboard_button.set_tooltip_text(Some(&keyboard_tip));
        keyboard_button.update_property(&[gtk::accessible::Property::Label(&keyboard_tip)]);
        keyboard_label.set_label(&crate::osk::panel_indicator_text(
            false,
            ControlModeWire::Normal,
        ));
        lock_osk_indicator_width(&keyboard_label);

        let on_osk_click: ScrollSlot<()> = Rc::new(RefCell::new(None));
        {
            let slot = on_osk_click.clone();
            keyboard_button.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(());
                }
            });
        }
        let on_osk_pointer: ScrollSlot<u32> = Rc::new(RefCell::new(None));
        {
            let slot = on_osk_pointer.clone();
            let click = gtk::GestureClick::new();
            click.set_button(0);
            click.connect_pressed(move |gesture, _, _, _| {
                dispatch_osk_pointer(&slot, gesture.current_button());
            });
            keyboard_button.add_controller(click);
        }

        let (sidepanel_icon, badge) = notification_badge_slot();

        let sidepanel_button = Button::new();
        sidepanel_button.add_css_class("tupai-indicator");
        sidepanel_button.add_css_class("tupai-sidepanel-trigger");
        sidepanel_button.set_valign(Align::Center);
        sidepanel_button.set_tooltip_text(Some("Side Panel"));
        sidepanel_button.update_property(&[gtk::accessible::Property::Label("Side Panel")]);
        sidepanel_button.set_child(Some(&sidepanel_icon));

        let on_sidepanel_click: ScrollSlot<()> = Rc::new(RefCell::new(None));
        {
            let slot = on_sidepanel_click.clone();
            sidepanel_button.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(());
                }
            });
        }

        // Workspace indicator lives beside the tray cluster; tracks continuous
        // `CameraPos` updates and supports direct click/scroll/drag seeking.
        let workspace = GtkBox::new(Orientation::Horizontal, 0);
        workspace.add_css_class("tupai-workspace-pill");
        workspace.set_valign(Align::Center);

        let workspace_camera = Rc::new(Cell::new((0_u32, 0_usize, 4_usize)));
        let workspace_area = DrawingArea::new();
        workspace_area.add_css_class("tupai-workspace-track");
        workspace_area.set_content_width(workspace_track_width(4));
        workspace_area.set_content_height(WORKSPACE_TRACK_HEIGHT);
        workspace_area.set_valign(Align::Center);
        workspace_area.set_cursor_from_name(Some("pointer"));
        {
            let camera = workspace_camera.clone();
            let pill = workspace.clone();
            workspace_area.set_draw_func(move |area, cr, width, height| {
                let (pos_permille, _active, count) = camera.get();
                draw_workspace_track(
                    area,
                    &pill,
                    cr,
                    f64::from(width),
                    f64::from(height),
                    pos_permille,
                    count,
                );
            });
        }
        workspace.append(&workspace_area);

        let (rec_pill, rec_label) = build_rec_pill();
        let on_record_stop: ScrollSlot<()> = Rc::new(RefCell::new(None));
        {
            let slot = on_record_stop.clone();
            rec_pill.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(());
                }
            });
        }

        indicators.append(&rec_pill);
        indicators.append(&layout_button);
        indicators.append(&tray);
        indicators.append(&workspace);
        indicators.append(&keyboard_button);
        indicators.append(&sidepanel_button);

        center.set_start_widget(Some(&clock_button));
        center.set_center_widget(Some(&launcher));
        center.set_end_widget(Some(&indicators));
        root.append(&center);

        let on_workspace_scroll: ScrollSlot<isize> = Rc::new(RefCell::new(None));
        let on_workspace_click: ScrollSlot<usize> = Rc::new(RefCell::new(None));
        let on_workspace_overview_click: ScrollSlot<()> = Rc::new(RefCell::new(None));
        let on_camera_seek: ScrollSlot<u32> = Rc::new(RefCell::new(None));

        {
            let scroll = gtk::EventControllerScroll::new(
                gtk::EventControllerScrollFlags::VERTICAL
                    | gtk::EventControllerScrollFlags::HORIZONTAL,
            );
            scroll.set_propagation_phase(gtk::PropagationPhase::Bubble);
            let step_slot = on_workspace_scroll.clone();
            let seek_slot = on_camera_seek.clone();
            let camera = workspace_camera.clone();
            let area = workspace_area.clone();
            let smooth_acc = Rc::new(Cell::new(0.0_f64));
            scroll.connect_scroll(move |controller, dx, dy| {
                let delta = if dx.abs() > dy.abs() { dx } else { dy };
                if delta == 0.0 || !delta.is_finite() {
                    return gtk::glib::Propagation::Proceed;
                }
                if controller.unit() == gtk::gdk::ScrollUnit::Wheel {
                    smooth_acc.set(0.0);
                    if let Some(step) = wheel_step(delta)
                        && let Some(cb) = step_slot.borrow().as_ref()
                    {
                        // Scroll up / left -> previous workspace (-1);
                        // scroll down / right -> next workspace (+1).
                        cb(-step);
                    }
                    return gtk::glib::Propagation::Stop;
                }
                let (pos_permille, active, count) = camera.get();
                let mut acc = smooth_acc.get();
                if let Some(next_permille) =
                    accumulate_pill_seek_permille(&mut acc, pos_permille, count, delta)
                {
                    smooth_acc.set(acc);
                    camera.set((next_permille, active, count));
                    area.queue_draw();
                    if let Some(cb) = seek_slot.borrow().as_ref() {
                        cb(next_permille);
                    }
                } else {
                    smooth_acc.set(acc);
                }
                gtk::glib::Propagation::Stop
            });
            workspace.add_controller(scroll);
        }

        {
            let drag = gtk::GestureDrag::new();
            drag.set_button(gtk::gdk::BUTTON_PRIMARY);
            let drag_state: Rc<Cell<Option<(f64, bool)>>> = Rc::new(Cell::new(None));
            {
                let drag_state = drag_state.clone();
                drag.connect_drag_begin(move |_, x, _| {
                    drag_state.set(Some((x, false)));
                });
            }
            {
                let drag_state = drag_state.clone();
                let camera = workspace_camera.clone();
                let area = workspace_area.clone();
                let seek_slot = on_camera_seek.clone();
                drag.connect_drag_update(move |_, dx, dy| {
                    let Some((start_x, mut did_drag)) = drag_state.get() else {
                        return;
                    };
                    if !did_drag && dx.hypot(dy) > 3.0 {
                        did_drag = true;
                        drag_state.set(Some((start_x, true)));
                    }
                    if !did_drag {
                        return;
                    }
                    let (_pos, active, count) = camera.get();
                    let width = f64::from(area.width().max(1));
                    let permille = pointer_x_to_permille(start_x + dx, count, width);
                    camera.set((permille, active, count));
                    area.queue_draw();
                    if let Some(cb) = seek_slot.borrow().as_ref() {
                        cb(permille);
                    }
                });
            }
            {
                let drag_state = drag_state.clone();
                let camera = workspace_camera.clone();
                let area = workspace_area.clone();
                let click_slot = on_workspace_click.clone();
                let overview_slot = on_workspace_overview_click.clone();
                drag.connect_drag_end(move |_, dx, dy| {
                    let Some((start_x, did_drag)) = drag_state.take() else {
                        return;
                    };
                    if did_drag || dx.hypot(dy) > 3.0 {
                        return;
                    }
                    if let Some(cb) = overview_slot.borrow().as_ref() {
                        cb(());
                        return;
                    }
                    let (_pos, _active, count) = camera.get();
                    let width = f64::from(area.width().max(1));
                    let index = pointer_x_to_workspace_index(start_x, count, width);
                    if let Some(cb) = click_slot.borrow().as_ref() {
                        cb(index);
                    }
                });
            }
            workspace_area.add_controller(drag);
        }

        // Panel-wide scroll pans the continuous workspace strip. The speaker
        // and the workspace pill attach their own controllers *below* this one
        // and stop propagation, so their events never reach it.
        let on_pan_scroll: ScrollSlot<i32> = Rc::new(RefCell::new(None));
        attach_pan_scroll(&root, {
            let slot = on_pan_scroll.clone();
            move |delta| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(delta);
                }
            }
        });

        let panel = Self {
            root,
            clock_button,
            launcher,
            layout_button,
            layout_label,
            keyboard_button,
            keyboard_label,
            osk_visible: Rc::new(Cell::new(false)),
            gamepad_mode: Rc::new(Cell::new(ControlModeWire::Normal)),
            tray,
            workspace,
            workspace_area,
            workspace_camera,
            sidepanel_button,
            badge,
            size: Cell::new(PanelSize::default()),
            icon_size: Cell::new(PanelSize::default().icon_size()),
            applied: Cell::new(None),
            taskbar: Rc::new(RefCell::new(Taskbar::new(Vec::new()))),
            on_activate: Rc::new(RefCell::new(None)),
            volume_button: Rc::new(RefCell::new(None)),
            volume_icon: Rc::new(RefCell::new(None)),
            bluetooth_button: Rc::new(RefCell::new(None)),
            bluetooth_icon: Rc::new(RefCell::new(None)),
            on_volume_scroll: Rc::new(RefCell::new(None)),
            on_workspace_scroll,
            on_workspace_click,
            on_workspace_overview_click,
            on_camera_seek,
            on_pan_scroll,
            on_tray_click,
            on_layout_click,
            on_osk_click,
            on_osk_pointer,
            on_sidepanel_click,
            on_screenshot_click: Rc::new(RefCell::new(None)),
            on_record_click: Rc::new(RefCell::new(None)),
            on_open_capture_click: Rc::new(RefCell::new(None)),
            rec_pill,
            rec_label,
            on_record_stop,
            pins: Rc::new(RefCell::new(None)),
            apps: Rc::new(RefCell::new(Vec::new())),
            preview: WindowPreview::new(),
            thumbnails: Rc::new(RefCell::new(None)),
            slots: Rc::new(RefCell::new(Vec::new())),
        };
        panel.attach_panel_menu();
        panel.apply_size(
            PanelSize::default(),
            PanelSize::default().height(),
            PanelSize::default().icon_size(),
        );
        {
            // Leaving the taskbar (unmap, mode switch, or root teardown) must
            // never leave a popup or a pending hover timer behind.
            let preview = panel.preview.clone();
            panel.root.connect_unmap(move |_| preview.dismiss());
        }
        {
            let preview = panel.preview.clone();
            panel.root.connect_destroy(move |_| preview.dismiss());
        }
        {
            // Autohide is off so mapping the popover cannot synthesize a
            // leave/enter loop on the hovered slot; dismiss outside clicks
            // from the panel surface without taking a grab or focus.
            //
            // A press on a taskbar slot is the slot's own toggle: keep the
            // toggle-off memory so the same press closes the list instead of
            // reopening it. Any other press forgets it.
            let preview = panel.preview.clone();
            let panel_for_pick = panel.clone();
            let click = gtk::GestureClick::new();
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            click.connect_pressed(move |gesture, _, x, y| {
                preview.dismiss_for_press();
                let on_slot = gesture
                    .widget()
                    .and_then(|root| root.pick(x, y, gtk::PickFlags::DEFAULT))
                    .is_some_and(|picked| panel_for_pick.is_panel_content_trigger(&picked));
                if !on_slot {
                    preview.clear_toggle_memory();
                }
            });
            panel.root.add_controller(click);
        }
        panel
    }

    /// Installs the cached-thumbnail lookup used by preview rows.
    pub fn set_thumbnail_provider(
        &self,
        provider: impl Fn(u32) -> Option<gtk::gdk::Texture> + 'static,
    ) {
        *self.thumbnails.borrow_mut() = Some(Rc::new(provider));
    }

    /// Closes the hover window preview and cancels its pending timers.
    pub fn dismiss_window_preview(&self) {
        // Shell-level capture handlers call this on the same press that
        // reaches a taskbar slot, so keep toggle-off memory for that press.
        self.preview.dismiss_for_press();
    }

    /// True when `picked` belongs to the clock button or right-hand tray cluster.
    pub fn is_tray_trigger(&self, picked: &gtk::Widget) -> bool {
        let on_tray =
            *picked == *self.tray.upcast_ref::<gtk::Widget>() || picked.is_ancestor(&self.tray);
        let on_clock = *picked == *self.clock_button.upcast_ref::<gtk::Widget>()
            || picked.is_ancestor(&self.clock_button);
        on_tray || on_clock
    }

    /// True when `picked` belongs to the far-right Side Panel toggle button.
    pub fn is_sidepanel_trigger(&self, picked: &gtk::Widget) -> bool {
        *picked == *self.sidepanel_button.upcast_ref::<gtk::Widget>()
            || picked.is_ancestor(&self.sidepanel_button)
    }

    /// True when `picked` is a taskbar slot button, which has its own menu.
    ///
    /// The bare `tupai-launcher` box between slots is *not* claimed: a
    /// right-click there belongs to the panel, not to an app.
    fn is_panel_content_trigger(&self, picked: &gtk::Widget) -> bool {
        if !picked.is_ancestor(&self.launcher)
            && *picked != *self.launcher.upcast_ref::<gtk::Widget>()
        {
            return false;
        }
        let launcher: gtk::Widget = self.launcher.clone().upcast();
        let mut widget = Some(picked.clone());
        while let Some(current) = widget {
            if current.has_css_class("tupai-launch-icon") {
                return true;
            }
            if current == launcher {
                break;
            }
            widget = current.parent();
        }
        false
    }

    /// True when `picked` belongs to the keyboard layout pill or workspace pill.
    fn is_indicator_control(&self, picked: &gtk::Widget) -> bool {
        let on_layout = *picked == *self.layout_button.upcast_ref::<gtk::Widget>()
            || picked.is_ancestor(&self.layout_button);
        let on_workspace = *picked == *self.workspace.upcast_ref::<gtk::Widget>()
            || picked.is_ancestor(&self.workspace);
        let on_keyboard = *picked == *self.keyboard_button.upcast_ref::<gtk::Widget>()
            || picked.is_ancestor(&self.keyboard_button);
        on_layout || on_workspace || on_keyboard
    }

    /// True when `picked` is bare panel chrome, not a control living on it.
    fn is_empty_panel_area(&self, picked: &gtk::Widget) -> bool {
        !self.is_tray_trigger(picked)
            && !self.is_sidepanel_trigger(picked)
            && !self.is_indicator_control(picked)
            && !self.is_panel_content_trigger(picked)
    }

    /// Applies a preset's published height and icon scale.
    pub fn set_size(&self, size: PanelSize) {
        self.apply_size(size, size.height(), size.icon_size());
    }

    /// Applies an independent panel height and taskbar icon size.
    ///
    /// The preset still owns the CSS chrome metrics; the two logical sizes are
    /// free to differ from it without changing the selected preset.
    pub fn set_metrics(&self, size: PanelSize, height: i32, icon_size: i32) {
        let height = height.max(1);
        let max_icon = i32::from(tupai::Appearance::max_panel_icon_for_height(
            height.min(i32::from(u8::MAX)) as u8,
        ));
        self.apply_size(size, height, icon_size.clamp(1, max_icon));
    }

    fn apply_size(&self, size: PanelSize, height: i32, icon_size: i32) {
        self.size.set(size);
        self.icon_size.set(icon_size);
        let applied = (size, height, icon_size);
        if self.applied.replace(Some(applied)) == Some(applied) {
            return;
        }
        for class in PanelSize::ALL {
            self.root.remove_css_class(class.css_class());
        }
        self.root.add_css_class(size.css_class());
        self.root.set_size_request(-1, height);

        // Rebuild taskbar icons at the requested icon size, preserving clicks.
        if let Some(callback) = self.on_activate.borrow().clone() {
            self.render_taskbar(icon_size, callback);
        }
    }

    /// Installs the pin model and the installed apps the panel menus act on.
    ///
    /// The panel re-renders its taskbar the moment a pin is added or removed,
    /// whether it came from its own menu, the launcher's context menu, or the
    /// Start canvas' edit pane.
    pub fn set_pins(&self, pins: PinState, apps: Vec<DesktopApp>) {
        *self.pins.borrow_mut() = Some(pins.clone());
        *self.apps.borrow_mut() = apps.clone();
        self.taskbar.borrow_mut().set_apps(apps);
        let launcher = self.launcher.clone();
        let taskbar = self.taskbar.clone();
        let on_activate = self.on_activate.clone();
        let icon_size = self.icon_size.clone();
        // Weak handles: the pin model owns this listener, and the panel owns the
        // model, so capturing the slots strongly would be a reference cycle.
        let preview = self.preview.clone();
        let thumbnails = self.thumbnails.clone();
        let slots = self.slots.clone();
        let pin_model = Rc::downgrade(&self.pins);
        let app_list = Rc::downgrade(&self.apps);
        pins.connect_pins_changed(move || {
            let (Some(pin_model), Some(app_list)) = (pin_model.upgrade(), app_list.upgrade())
            else {
                return;
            };
            if let Some(callback) = on_activate.borrow().clone() {
                render_taskbar_into(
                    &launcher,
                    &taskbar,
                    icon_size.get(),
                    &callback,
                    &pin_model,
                    &app_list,
                    &preview,
                    &thumbnails,
                    &slots,
                );
            }
        });
    }

    /// Snaps the proportional workspace indicator to `active` (`0`-based) of `count`.
    pub fn set_workspace(&self, active: usize, count: usize) {
        let count = count.max(1);
        let active = active.min(count - 1);
        let pos_permille = (active as u32) * 1000;
        self.set_camera_pos(pos_permille, active, count);
    }

    /// Test-only view of the last `(pos_permille, active_index, count)`.
    #[cfg(test)]
    pub(crate) fn workspace_camera(&self) -> (u32, usize, usize) {
        self.workspace_camera.get()
    }

    /// Test-only view of the workspace pill tooltip.
    #[cfg(test)]
    pub(crate) fn workspace_tooltip(&self) -> Option<String> {
        self.workspace.tooltip_text().map(|text| text.to_string())
    }

    /// Updates the continuous proportional workspace indicator from `CameraPos`.
    pub fn set_camera_pos(&self, pos_permille: u32, active: usize, count: usize) {
        let count = count.max(1);
        let active = active.min(count - 1);
        let wrapped = wrap_permille(i64::from(pos_permille), count);
        let prev = self.workspace_camera.replace((wrapped, active, count));
        if prev.2 != count {
            self.workspace_area
                .set_content_width(workspace_track_width(count));
        }
        if prev != (wrapped, active, count) {
            self.workspace_area.queue_draw();
        }
        let tip = format!(
            "Workspace {} of {} (scroll or drag to switch)",
            active + 1,
            count
        );
        self.workspace.set_tooltip_text(Some(&tip));
    }

    /// Updates the conditional keyboard layout indicator pill.
    ///
    /// Hidden whenever `count <= 1` so single-layout desktops stay uncluttered.
    pub fn set_keyboard_layout(&self, _active: usize, count: usize, code: &str, name: &str) {
        let visible = count > 1;
        self.layout_button.set_visible(visible);
        if !visible {
            return;
        }
        let short = format_layout_code(code);
        self.layout_label.set_label(&short);
        let tip = format_layout_tooltip(name, &short);
        self.layout_button.set_tooltip_text(Some(&tip));
        self.layout_button
            .update_property(&[gtk::accessible::Property::Label(&tip)]);
    }

    /// Registers the click handler for the keyboard layout pill.
    pub fn set_layout_click(&self, on_click: impl Fn() + 'static) {
        *self.on_layout_click.borrow_mut() = Some(Rc::new(move |()| on_click()));
    }

    /// Updates the on-screen keyboard indicator (open/closed and gamepad mode).
    pub fn set_osk_visible(&self, visible: bool) {
        self.osk_visible.set(visible);
        if visible {
            self.keyboard_button.add_css_class("tupai-osk-on");
        } else {
            self.keyboard_button.remove_css_class("tupai-osk-on");
        }
        self.keyboard_label
            .set_label(&crate::osk::panel_indicator_text(
                visible,
                self.gamepad_mode.get(),
            ));
        lock_osk_indicator_width(&self.keyboard_label);
    }

    /// Returns the last gamepad control mode displayed on the panel indicator.
    #[must_use]
    pub fn gamepad_mode(&self) -> ControlModeWire {
        self.gamepad_mode.get()
    }

    /// Updates the gamepad control mode shown by the keyboard indicator.
    pub fn set_gamepad_mode(&self, mode: ControlModeWire) {
        self.gamepad_mode.set(mode);
        self.keyboard_label
            .set_label(&crate::osk::panel_indicator_text(
                self.osk_visible.get(),
                mode,
            ));
        lock_osk_indicator_width(&self.keyboard_label);
    }

    /// Registers the always-available primary click on the keyboard indicator.
    pub fn set_osk_click(&self, on_click: impl Fn() + 'static) {
        *self.on_osk_click.borrow_mut() = Some(Rc::new(move |()| on_click()));
    }

    /// Registers the configured non-primary mouse trigger on the indicator.
    pub fn set_osk_pointer_click(&self, on_click: impl Fn(u32) + 'static) {
        *self.on_osk_pointer.borrow_mut() = Some(Rc::new(on_click));
    }

    fn dispatch_osk_pointer_button(&self, button: u32) {
        dispatch_osk_pointer(&self.on_osk_pointer, button);
    }

    #[cfg(test)]
    pub(crate) fn osk_indicator_text(&self) -> String {
        self.keyboard_label.label().to_string()
    }

    #[cfg(test)]
    pub(crate) fn osk_indicator_width_request(&self) -> (i32, i32) {
        (
            self.keyboard_label.width_request(),
            self.keyboard_label.width_chars(),
        )
    }

    #[cfg(test)]
    pub(crate) fn activate_osk_indicator_for_test(&self) {
        self.keyboard_button.emit_by_name::<()>("clicked", &[]);
    }

    #[cfg(test)]
    pub(crate) fn pointer_osk_indicator_for_test(&self, button: u32) {
        self.dispatch_osk_pointer_button(button);
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Taskbar slots: pinned launchers plus the windows that are running.
    ///
    /// Every slot shows its running state as a dot, highlights when one of its
    /// windows is focused, and carries the window title as its tooltip.
    pub fn set_taskbar(
        &self,
        pinned: &[DesktopApp],
        on_activate: impl Fn(&TaskbarAction) + 'static,
    ) {
        {
            let apps = self.apps.borrow().clone();
            let mut taskbar = self.taskbar.borrow_mut();
            taskbar.set_pinned(pinned.to_vec());
            taskbar.set_apps(apps);
        }
        let callback: Rc<dyn Fn(&TaskbarAction)> = Rc::new(on_activate);
        *self.on_activate.borrow_mut() = Some(callback.clone());
        self.render_taskbar(self.icon_size.get(), callback);
    }

    /// Replaces the running-window snapshot and redraws the taskbar.
    pub fn set_windows(&self, windows: Vec<crate::taskbar::RunningWindow>) {
        {
            let mut taskbar = self.taskbar.borrow_mut();
            taskbar.set_windows(windows);
        }
        if let Some(callback) = self.on_activate.borrow().clone() {
            self.render_taskbar(self.icon_size.get(), callback);
        }
    }

    /// Records the compositor's active workspace (used for click routing).
    pub fn set_active_workspace(&self, workspace: usize) {
        self.taskbar.borrow_mut().set_active_workspace(workspace);
    }

    fn render_taskbar(&self, icon_size: i32, on_activate: Rc<dyn Fn(&TaskbarAction)>) {
        render_taskbar_into(
            &self.launcher,
            &self.taskbar,
            icon_size,
            &on_activate,
            &self.pins,
            &self.apps,
            &self.preview,
            &self.thumbnails,
            &self.slots,
        );
    }

    /// Registers the handler invoked when scrolling the panel chrome.
    pub fn set_pan_scroll(&self, on_delta: impl Fn(i32) + 'static) {
        *self.on_pan_scroll.borrow_mut() = Some(Rc::new(on_delta));
    }

    /// Quick status cluster and clock; clicking an item opens its popover page.
    pub fn set_indicators(&self, on_tray: impl Fn(TrayPage) + 'static) {
        while let Some(child) = self.tray.first_child() {
            self.tray.remove(&child);
        }
        let on_tray: Rc<dyn Fn(TrayPage)> = Rc::new(on_tray);
        *self.on_tray_click.borrow_mut() = Some(on_tray.clone());

        let bluetooth = Button::new();
        let bluetooth_img = Image::from_icon_name("bluetooth-disabled-symbolic");
        bluetooth.set_child(Some(&bluetooth_img));
        bluetooth.set_tooltip_text(Some("Bluetooth"));
        bluetooth.update_property(&[gtk::accessible::Property::Label("Bluetooth")]);
        bluetooth.add_css_class("tupai-indicator");
        // Hidden until BlueZ reports an adapter, so desktops without Bluetooth
        // hardware stay uncluttered.
        bluetooth.set_visible(false);
        {
            let callback = on_tray.clone();
            bluetooth.connect_clicked(move |_| callback(TrayPage::Bluetooth));
        }
        *self.bluetooth_button.borrow_mut() = Some(bluetooth.clone());
        *self.bluetooth_icon.borrow_mut() = Some(bluetooth_img);

        let network = icon_button("network-wireless-symbolic", "Wi-Fi");
        network.add_css_class("tupai-indicator");
        {
            let callback = on_tray.clone();
            network.connect_clicked(move |_| callback(TrayPage::Wifi));
        }

        let volume = Button::new();
        let volume_img = Image::from_icon_name("audio-volume-high-symbolic");
        volume.set_child(Some(&volume_img));
        volume.set_tooltip_text(Some("Audio"));
        volume.update_property(&[gtk::accessible::Property::Label("Audio")]);
        volume.add_css_class("tupai-indicator");
        {
            let callback = on_tray.clone();
            volume.connect_clicked(move |_| callback(TrayPage::Audio));
        }
        // Targeted hover-scroll attached directly to the speaker/volume widget.
        {
            let slot = self.on_volume_scroll.clone();
            attach_step_scroll(&volume, move |step| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(step as f64 * 5.0);
                }
            });
        }
        *self.volume_button.borrow_mut() = Some(volume.clone());
        *self.volume_icon.borrow_mut() = Some(volume_img);

        let clipboard = icon_button("edit-paste-symbolic", "Clipboard (Super+V / Alt+V)");
        clipboard.add_css_class("tupai-indicator");
        {
            let callback = on_tray.clone();
            clipboard.connect_clicked(move |_| callback(TrayPage::Clipboard));
        }

        // Capture without a Print key: left-click takes a full screenshot,
        // right-click opens the full Screenshot/Record/DELIMA Capture menu.
        let screenshot = icon_button(
            "camera-photo-symbolic",
            "Capture (click for screenshot · right-click for recording)",
        );
        screenshot.add_css_class("tupai-indicator");
        {
            let slot = self.on_screenshot_click.clone();
            screenshot.connect_clicked(move |_| {
                if let Some(cb) = slot.borrow().as_ref() {
                    cb(false);
                }
            });
        }
        {
            let screenshot_slot = self.on_screenshot_click.clone();
            let record_slot = self.on_record_click.clone();
            let open_slot = self.on_open_capture_click.clone();
            let right = gtk::GestureClick::new();
            right.set_button(gtk::gdk::BUTTON_SECONDARY);
            right.connect_pressed(move |gesture, _, _, _| {
                if let Some(anchor) = gesture.widget() {
                    show_capture_menu(&anchor, &screenshot_slot, &record_slot, &open_slot);
                }
            });
            screenshot.add_controller(right);
        }

        let power = icon_button(power_tray_icon(), "Power");
        power.add_css_class("tupai-indicator");
        {
            power.connect_clicked(move |_| on_tray(TrayPage::Power));
        }

        self.tray.append(&bluetooth);
        self.tray.append(&network);
        self.tray.append(&volume);
        self.tray.append(&clipboard);
        self.tray.append(&screenshot);
        self.tray.append(&power);
    }

    /// Registers the click handler for the far-right Side Panel toggle button.
    pub fn set_sidepanel_click(&self, on_click: impl Fn() + 'static) {
        *self.on_sidepanel_click.borrow_mut() = Some(Rc::new(move |()| on_click()));
    }

    /// Registers the Screenshot quick-action handler (`true` = region picker).
    pub fn set_screenshot_click(&self, on_click: impl Fn(bool) + 'static) {
        *self.on_screenshot_click.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Registers the Record Screen menu action (`true` = region).
    pub fn set_record_click(&self, on_click: impl Fn(bool) + 'static) {
        *self.on_record_click.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Registers the "Open DELIMA Capture" menu action.
    pub fn set_open_capture_click(&self, on_click: impl Fn() + 'static) {
        *self.on_open_capture_click.borrow_mut() = Some(Rc::new(move |()| on_click()));
    }

    /// Registers the click handler of the live REC pill (stops recording).
    pub fn set_recording_stop_click(&self, on_click: impl Fn() + 'static) {
        *self.on_record_stop.borrow_mut() = Some(Rc::new(move |()| on_click()));
    }

    /// Updates the live REC indicator: `Some(secs)` shows it, `None` hides it.
    pub fn set_recording(&self, elapsed_secs: Option<u64>) {
        match elapsed_secs {
            Some(secs) => {
                self.rec_label.set_label(&format_rec_label(secs));
                self.rec_pill.set_visible(true);
            }
            None => self.rec_pill.set_visible(false),
        }
    }

    /// Whether the live REC indicator is currently visible.
    #[must_use]
    #[allow(dead_code)]
    pub fn recording_visible(&self) -> bool {
        self.rec_pill.is_visible()
    }

    /// Current REC pill label text (e.g. `REC 00:05`).
    #[must_use]
    #[allow(dead_code)]
    pub fn recording_label(&self) -> String {
        self.rec_label.label().to_string()
    }

    /// Right-click anywhere on the bare panel opens the pin picker.
    ///
    /// Taskbar slots carry their own menu and claim the event first; the tray,
    /// clock and side-panel button keep their click behaviour untouched.
    fn attach_panel_menu(&self) {
        let click = gtk::GestureClick::new();
        click.set_button(gtk::gdk::BUTTON_SECONDARY);
        let pins = self.pins.clone();
        let apps = self.apps.clone();
        let root = self.root.clone();
        let panel = self.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            let Some(anchor) = gesture.widget() else {
                return;
            };
            let Some(picked) = root.pick(x, y, gtk::PickFlags::DEFAULT) else {
                return;
            };
            if !panel.is_empty_panel_area(&picked) {
                return;
            }
            let Some(model) = pins.borrow().clone() else {
                return;
            };
            show_pin_picker(
                &anchor,
                Some((x, y)),
                &model,
                &apps.borrow(),
                "Add Pinned App…",
            );
        });
        self.root.add_controller(click);
    }

    /// Registers the handler invoked when scrolling over the speaker icon.
    pub fn set_volume_scroll(&self, on_delta: impl Fn(f64) + 'static) {
        *self.on_volume_scroll.borrow_mut() = Some(Rc::new(on_delta));
    }

    /// Registers the handler invoked when scrolling over `tupai-workspace-pill`.
    pub fn set_workspace_scroll(&self, on_step: impl Fn(isize) + 'static) {
        *self.on_workspace_scroll.borrow_mut() = Some(Rc::new(on_step));
    }

    /// Registers the handler invoked when clicking a station on `tupai-workspace-pill`.
    pub fn set_workspace_click(&self, on_click: impl Fn(usize) + 'static) {
        *self.on_workspace_click.borrow_mut() = Some(Rc::new(on_click));
    }

    /// Registers a click on the workspace indicator to toggle Workspace Overview.
    pub fn set_workspace_snap(&self, cb: impl Fn() + 'static) {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gtk::gdk::BUTTON_MIDDLE);
        gesture.connect_released(move |_, _, _, _| cb());
        self.workspace.add_controller(gesture);
    }

    pub fn set_workspace_overview_click(&self, on_click: impl Fn() + 'static) {
        *self.on_workspace_overview_click.borrow_mut() = Some(Rc::new(move |_| on_click()));
    }

    /// Registers the handler invoked when dragging or smooth-scrolling `tupai-workspace-pill`.
    pub fn set_camera_seek(&self, on_seek: impl Fn(u32) + 'static) {
        *self.on_camera_seek.borrow_mut() = Some(Rc::new(on_seek));
    }

    /// Updates the Bluetooth tray button's visibility, icon and tooltip.
    ///
    /// A host without an adapter keeps the button hidden; a powered-off adapter
    /// stays visible with the disabled icon dimmed so it reads as "present but
    /// off" next to Wi-Fi.
    pub fn set_bluetooth_display(&self, available: bool, powered: bool) {
        if let Some(icon) = self.bluetooth_icon.borrow().as_ref() {
            icon.set_icon_name(Some(if powered {
                "bluetooth-active-symbolic"
            } else {
                "bluetooth-disabled-symbolic"
            }));
        }
        if let Some(button) = self.bluetooth_button.borrow().as_ref() {
            button.set_visible(available);
            let tip = if !available {
                "Bluetooth unavailable"
            } else if powered {
                "Bluetooth: On"
            } else {
                "Bluetooth: Off"
            };
            button.set_tooltip_text(Some(tip));
            button.update_property(&[gtk::accessible::Property::Label(tip)]);
            if available && !powered {
                button.add_css_class("tupai-bt-off");
            } else {
                button.remove_css_class("tupai-bt-off");
            }
        }
    }

    /// Updates the panel speaker icon and tooltip to match volume and mute.
    pub fn set_volume_display(&self, icon_name: &str, percent: u8, muted: bool) {
        if let Some(icon) = self.volume_icon.borrow().as_ref() {
            icon.set_icon_name(Some(icon_name));
        }
        if let Some(button) = self.volume_button.borrow().as_ref() {
            let tip = if muted {
                format!("Muted · {percent}% — click for Audio, scroll to change volume")
            } else {
                format!("Volume: {percent}% — click for Audio, scroll to change volume")
            };
            button.set_tooltip_text(Some(&tip));
            button.update_property(&[gtk::accessible::Property::Label(&tip)]);
            if muted {
                button.add_css_class("tupai-audio-mute-active");
            } else {
                button.remove_css_class("tupai-audio-mute-active");
            }
        }
    }

    pub fn set_badge(&self, count: usize) {
        update_notification_badge(&self.badge, &self.sidepanel_button, count);
    }
}

/// Attaches the panel-wide scroll controller that pans the workspace strip.
///
/// It sits in the `Bubble` phase so a descendant with its own scroll handling
/// (the speaker's volume steps, the workspace pill's discrete stepping) sees
/// the event first and stops it; anything else reaches the panel and pans.
pub(crate) fn attach_pan_scroll(widget: &impl IsA<gtk::Widget>, on_delta: impl Fn(i32) + 'static) {
    let scroll = gtk::EventControllerScroll::new(
        gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::HORIZONTAL,
    );
    scroll.set_propagation_phase(gtk::PropagationPhase::Bubble);
    let on_delta = Rc::new(on_delta);
    let smooth_acc = Rc::new(Cell::new(0.0_f64));
    scroll.connect_scroll(move |controller, dx, dy| {
        // A horizontal-dominant gesture belongs to a sideways scroller, not to
        // the workspace strip.
        let delta = if dy.abs() >= dx.abs() { dy } else { 0.0 };
        if delta == 0.0 {
            return gtk::glib::Propagation::Proceed;
        }
        let is_wheel = controller.unit() == gtk::gdk::ScrollUnit::Wheel;
        let mut acc = smooth_acc.get();
        let px = accumulate_pan_delta(&mut acc, is_wheel, delta);
        smooth_acc.set(acc);
        if let Some(px) = px {
            on_delta(px);
        }
        gtk::glib::Propagation::Stop
    });
    widget.add_controller(scroll);
}

/// Renders the workspace station dots underneath the continuous gliding accent thumb.
pub(crate) fn draw_workspace_track(
    area: &DrawingArea,
    pill: &GtkBox,
    cr: &gtk::cairo::Context,
    width: f64,
    height: f64,
    pos_permille: u32,
    count: usize,
) {
    if width <= 0.0 || height <= 0.0 || count == 0 {
        return;
    }
    let count = count.max(1);
    let cy = height * 0.5;
    let dot_color = pill.color();
    let accent = area.color();

    // Clip cleanly so the wrap-around split thumb vanishes at the track edges.
    cr.save().ok();
    cr.rectangle(0.0, 0.0, width, height);
    cr.clip();

    // Subtle station dots along the track.
    let dot_radius = 2.2;
    for index in 0..count {
        let cx = workspace_station_center_x(index, count, width);
        cr.set_source_rgba(
            f64::from(dot_color.red()),
            f64::from(dot_color.green()),
            f64::from(dot_color.blue()),
            f64::from(dot_color.alpha()) * 0.78,
        );
        cr.arc(cx, cy, dot_radius, 0.0, std::f64::consts::TAU);
        let _ = cr.fill();
    }

    // Gliding accent pill/thumb tracking `pos_permille / 1000.0`.
    let placement = workspace_thumb_placement(pos_permille, count, width);
    let thumb_w = WORKSPACE_THUMB_WIDTH.min((width / count as f64) * 0.95);
    let thumb_h = WORKSPACE_THUMB_HEIGHT.min(height - 2.0).max(3.0);
    for segment in [Some(placement.primary), placement.wrapped]
        .into_iter()
        .flatten()
    {
        if segment.alpha <= 0.01 {
            continue;
        }
        cr.set_source_rgba(
            f64::from(accent.red()),
            f64::from(accent.green()),
            f64::from(accent.blue()),
            f64::from(accent.alpha()) * segment.alpha,
        );
        draw_capsule(
            cr,
            segment.center_x - thumb_w * 0.5,
            cy - thumb_h * 0.5,
            thumb_w,
            thumb_h,
        );
        let _ = cr.fill();
    }

    cr.restore().ok();
}

/// Appends a rounded pill path to `cr`.
pub(crate) fn draw_capsule(cr: &gtk::cairo::Context, x: f64, y: f64, width: f64, height: f64) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let r = (height * 0.5).min(width * 0.5);
    let right = x + width;
    let bottom = y + height;
    cr.new_sub_path();
    cr.arc(right - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cr.arc(right - r, bottom - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    cr.arc(
        x + r,
        bottom - r,
        r,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cr.arc(
        x + r,
        y + r,
        r,
        std::f64::consts::PI,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cr.close_path();
}

/// One live taskbar slot widget plus the snapshot it was rendered from.
struct TaskbarSlot {
    app_id: String,
    slot: GtkBox,
    button: Button,
    dot: GtkBox,
    entry: TaskbarEntry,
    icon_size: i32,
    icon: String,
    badge: Option<String>,
}

fn apply_taskbar_button_icon(
    button: &Button,
    entry: &TaskbarEntry,
    icon_size: i32,
    badge: Option<&str>,
) {
    if let Some(badge_text) = badge {
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&app_icon(&entry.icon, icon_size)));
        let badge = Label::new(Some(badge_text));
        badge.add_css_class("tupai-multi-window-badge");
        badge.set_halign(Align::End);
        badge.set_valign(Align::Start);
        badge.set_can_target(false);
        overlay.add_overlay(&badge);
        button.set_child(Some(&overlay));
    } else {
        button.set_child(Some(&app_icon(&entry.icon, icon_size)));
    }
}

fn apply_taskbar_button_state(button: &Button, dot: &GtkBox, entry: &TaskbarEntry) {
    for class in [
        "tupai-taskbar-focused",
        "tupai-taskbar-minimized",
        "tupai-taskbar-hidden",
    ] {
        button.remove_css_class(class);
    }
    if entry.focused() {
        button.add_css_class("tupai-taskbar-focused");
    }
    if entry.minimized() {
        button.add_css_class("tupai-taskbar-minimized");
    } else if entry.hidden() {
        // Running, but on another workspace: dim rather than hide.
        button.add_css_class("tupai-taskbar-hidden");
    }
    // A multi-window slot uses the hover switcher; a plain text tooltip
    // would race it and flash a second popup.
    if uses_multi_window_preview(entry) {
        button.set_tooltip_text(None);
    } else {
        button.set_tooltip_text(Some(&entry.tooltip()));
    }
    button.update_property(&[gtk::accessible::Property::Label(&entry.accessible_label())]);
    for class in [
        "tupai-running-active",
        "tupai-running-focused",
        "tupai-running-idle",
    ] {
        dot.remove_css_class(class);
    }
    if entry.running() {
        dot.add_css_class("tupai-running-active");
        if entry.focused() {
            dot.add_css_class("tupai-running-focused");
        }
    } else {
        dot.add_css_class("tupai-running-idle");
    }
}

fn update_taskbar_slot(slot: &mut TaskbarSlot, entry: &TaskbarEntry, icon_size: i32) {
    let badge = multi_window_badge(entry.windows.len());
    if slot.icon_size != icon_size || slot.icon != entry.icon || slot.badge != badge {
        apply_taskbar_button_icon(&slot.button, entry, icon_size, badge.as_deref());
        slot.icon = entry.icon.clone();
        slot.icon_size = icon_size;
        slot.badge = badge;
    }
    apply_taskbar_button_state(&slot.button, &slot.dot, entry);
    slot.entry = entry.clone();
}

/// Immediate subtle feedback on a pinned taskbar icon that just launched.
fn flash_taskbar_launch_feedback(button: &Button) {
    button.add_css_class("tupai-launching");
    let weak = gtk::glib::clone::Downgrade::downgrade(button);
    gtk::glib::timeout_add_local_once(
        std::time::Duration::from_millis(280),
        move || {
            if let Some(button) = weak.upgrade() {
                button.remove_css_class("tupai-launching");
            }
        },
    );
}

fn taskbar_entry(taskbar: &Rc<RefCell<Taskbar>>, app_id: &str) -> Option<TaskbarEntry> {
    let taskbar = taskbar.borrow();
    taskbar
        .entries()
        .into_iter()
        .find(|entry| entry.app_id == app_id)
}

fn build_taskbar_slot(
    entry: &TaskbarEntry,
    icon_size: i32,
    taskbar: &Rc<RefCell<Taskbar>>,
    on_activate: &Rc<dyn Fn(&TaskbarAction)>,
    preview: &WindowPreview,
    thumbnails: &PreviewThumbnails,
    pins: &Rc<RefCell<Option<PinState>>>,
    apps: &Rc<RefCell<Vec<DesktopApp>>>,
) -> TaskbarSlot {
    let slot = GtkBox::new(Orientation::Vertical, 2);
    slot.set_valign(Align::Center);
    let button = Button::new();
    button.add_css_class("tupai-launch-icon");
    let app_id = entry.app_id.clone();
    let badge = multi_window_badge(entry.windows.len());
    apply_taskbar_button_icon(&button, entry, icon_size, badge.as_deref());
    let dot = GtkBox::new(Orientation::Vertical, 0);
    dot.add_css_class("tupai-running-dot");
    dot.set_size_request(4, 4);
    dot.set_halign(Align::Center);
    apply_taskbar_button_state(&button, &dot, entry);

    {
        let click_taskbar = taskbar.clone();
        let callback = on_activate.clone();
        let click_preview = preview.clone();
        let click_thumbs = thumbnails.clone();
        let app_id = app_id.clone();
        let feedback = button.clone();
        // Capture Ctrl+Click so users can pull an app from another workspace
        // directly to the current workspace without switching away (e.g. while
        // focused in a fullscreen Waydroid workspace).
        let ctrl_click = gtk::GestureClick::builder().button(1).build();
        ctrl_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let click_taskbar = taskbar.clone();
            let callback = on_activate.clone();
            let click_preview = preview.clone();
            let app_id = app_id.clone();
            ctrl_click.connect_pressed(move |gesture, _, _, _| {
                if !gesture
                    .current_event_state()
                    .contains(gtk::gdk::ModifierType::CONTROL_MASK)
                {
                    return;
                }
                let target = {
                    let tb = click_taskbar.borrow();
                    let current_ws = tb.active_workspace();
                    tb.entries()
                        .into_iter()
                        .find(|entry| entry.app_id == app_id)
                        .and_then(|entry| {
                            crate::taskbar::bring_here_target(&entry, current_ws)
                                .map(|id| (id, current_ws))
                        })
                };
                if let Some((id, workspace)) = target {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    click_preview.dismiss();
                    callback(&TaskbarAction::MoveWindow { id, workspace });
                    callback(&TaskbarAction::Focus(id));
                }
            });
        }
        button.add_controller(ctrl_click);
        button.connect_clicked(move |_| {
            let click = click_taskbar.borrow().click(&app_id);
            match click {
                Some(TaskbarClick::ToggleWindowList) => {
                    // Multi-window groups open (or toggle off) the same
                    // window-list popover the hover switcher uses. Never
                    // minimize the focused member or guess a target here.
                    let Some(entry) = taskbar_entry(&click_taskbar, &app_id) else {
                        click_preview.dismiss();
                        return;
                    };
                    click_preview.toggle(
                        &entry.app_id,
                        &feedback,
                        &entry,
                        &callback,
                        &entry.icon,
                        &click_thumbs,
                    );
                }
                Some(TaskbarClick::Activate(action)) => {
                    click_preview.dismiss();
                    if matches!(action, TaskbarAction::Launch(_)) {
                        flash_taskbar_launch_feedback(&feedback);
                    }
                    callback(&action);
                }
                None => click_preview.dismiss(),
            }
        });
    }

    // Hovering a running app during a drag raises its window so files can
    // be dropped into it without Alt+Tab.
    {
        let target = DndHoverTarget::new(button.clone());
        let motion = gtk::DropControllerMotion::new();
        {
            let target = target.clone();
            let taskbar = taskbar.clone();
            let callback = on_activate.clone();
            let app_id = app_id.clone();
            motion.connect_enter(move |_, _, _| {
                let window_id = taskbar_entry(&taskbar, &app_id)
                    .and_then(|entry| entry.primary_window().map(|window| window.id));
                let Some(window_id) = window_id else {
                    return;
                };
                let callback = callback.clone();
                target.enter(move || callback(&TaskbarAction::Focus(window_id)));
            });
        }
        {
            let target = target.clone();
            motion.connect_leave(move |_| target.leave());
        }
        button.add_controller(motion);
        button.connect_destroy(move |_| target.leave());
    }

    {
        let motion = gtk::EventControllerMotion::new();
        {
            let preview = preview.clone();
            let taskbar = taskbar.clone();
            let callback = on_activate.clone();
            let thumbs = thumbnails.clone();
            let app_id = app_id.clone();
            motion.connect_enter(move |controller, _, _| {
                let Some(anchor) = controller
                    .widget()
                    .and_then(|widget| widget.downcast::<Button>().ok())
                else {
                    return;
                };
                let Some(entry) = taskbar_entry(&taskbar, &app_id) else {
                    return;
                };
                if !uses_multi_window_preview(&entry) {
                    return;
                }
                preview.hover_enter(
                    &entry.app_id,
                    &anchor,
                    &entry,
                    &callback,
                    &entry.icon,
                    &thumbs,
                );
            });
        }
        {
            let preview = preview.clone();
            let app_id = app_id.clone();
            motion.connect_leave(move |_| preview.hover_leave(&app_id));
        }
        button.add_controller(motion);
        {
            let preview = preview.clone();
            let app_id = app_id.clone();
            button.connect_destroy(move |destroyed| {
                preview.button_destroyed(&app_id, destroyed);
            });
        }
    }

    attach_slot_menu(&button, &app_id, taskbar, on_activate, pins, apps);

    slot.append(&button);
    slot.append(&dot);
    TaskbarSlot {
        app_id,
        slot,
        button,
        dot,
        entry: entry.clone(),
        icon_size,
        icon: entry.icon.clone(),
        badge,
    }
}

/// Rebuilds the taskbar slots into `launcher`.
///
/// Shared by the panel's own re-render and its pin-change listener so both
/// produce identical slots, including the right-click menus. Unchanged slot
/// lists are updated in place so an open hover preview keeps its anchor and
/// mapped popover across compositor snapshots.
fn render_taskbar_into(
    launcher: &GtkBox,
    taskbar: &Rc<RefCell<Taskbar>>,
    icon_size: i32,
    on_activate: &Rc<dyn Fn(&TaskbarAction)>,
    pins: &Rc<RefCell<Option<PinState>>>,
    apps: &Rc<RefCell<Vec<DesktopApp>>>,
    preview: &WindowPreview,
    thumbnails: &PreviewThumbnails,
    slots: &Rc<RefCell<Vec<TaskbarSlot>>>,
) {
    // The pin model is authoritative: a pin added from any menu must show up
    // in the next render even though nobody re-sent the pinned list.
    let entries: Vec<TaskbarEntry> = {
        let mut taskbar = taskbar.borrow_mut();
        if let Some(model) = pins.borrow().as_ref() {
            taskbar.set_pinned(model.pinned());
        }
        taskbar.entries().into_iter().take(7).collect()
    };
    let same_slots = {
        let existing = slots.borrow();
        existing.len() == entries.len()
            && existing
                .iter()
                .zip(entries.iter())
                .all(|(slot, entry)| slot.app_id == entry.app_id)
    };
    if same_slots {
        {
            let mut existing = slots.borrow_mut();
            for (slot, entry) in existing.iter_mut().zip(entries.iter()) {
                if slot.entry != *entry || slot.icon_size != icon_size {
                    update_taskbar_slot(slot, entry, icon_size);
                }
            }
        }
        preview.on_render(&entries, on_activate, thumbnails);
        return;
    }

    let carried = preview.take_active_for_rebuild();
    let carried_app = carried.as_ref().map(|active| active.app_id.clone());
    let new_slots: Vec<TaskbarSlot> = entries
        .iter()
        .map(|entry| {
            build_taskbar_slot(
                entry,
                icon_size,
                taskbar,
                on_activate,
                preview,
                thumbnails,
                pins,
                apps,
            )
        })
        .collect();
    while let Some(child) = launcher.first_child() {
        launcher.remove(&child);
    }
    for slot in &new_slots {
        launcher.append(&slot.slot);
    }
    if let Some(active) = carried {
        let target = carried_app
            .as_deref()
            .and_then(|app_id| new_slots.iter().find(|slot| slot.app_id == app_id))
            .filter(|slot| uses_multi_window_preview(&slot.entry));
        if let Some(slot) = target {
            preview.adopt_active(active, &slot.button, &slot.entry, on_activate, thumbnails);
        } else {
            preview.drop_carried(active);
        }
    }
    *slots.borrow_mut() = new_slots;
}

/// Right-click menu on one taskbar slot: activate, pin/unpin, add a pin.
fn attach_slot_menu(
    button: &Button,
    app_id: &str,
    taskbar: &Rc<RefCell<Taskbar>>,
    on_activate: &Rc<dyn Fn(&TaskbarAction)>,
    pins: &Rc<RefCell<Option<PinState>>>,
    apps: &Rc<RefCell<Vec<DesktopApp>>>,
) {
    let click = gtk::GestureClick::new();
    click.set_button(gtk::gdk::BUTTON_SECONDARY);
    let app_id = app_id.to_string();
    let taskbar = taskbar.clone();
    let on_activate = on_activate.clone();
    let pins = pins.clone();
    let apps = apps.clone();
    click.connect_pressed(move |gesture, _, x, y| {
        let Some(anchor) = gesture.widget() else {
            return;
        };
        let Some(entry) = taskbar_entry(&taskbar, &app_id) else {
            return;
        };
        let Some(model) = pins.borrow().clone() else {
            return;
        };
        let app = {
            let apps = apps.borrow();
            apps.iter().find(|app| app.id == entry.app_id).cloned()
        };
        if app.is_none() && !entry.running() {
            // A window-only slot (`window:<id>`) has no desktop entry to pin,
            // so it offers the picker instead of an app menu.
            show_pin_picker(
                &anchor,
                Some((x, y)),
                &model,
                &apps.borrow(),
                "Add Pinned App…",
            );
            return;
        }
        show_slot_menu(
            &anchor,
            x,
            y,
            &entry,
            &taskbar,
            &on_activate,
            &model,
            &apps.borrow(),
            app.as_ref(),
        );
    });
    button.add_controller(click);
}

pub(crate) fn menu_button(text: &str, icon: &str) -> Button {
    let button = Button::new();
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.append(&Image::from_icon_name(icon));
    let text = label(text, None);
    text.set_hexpand(true);
    text.set_halign(Align::Start);
    row.append(&text);
    button.set_child(Some(&row));
    button.add_css_class("tupai-context-item");
    button.set_focusable(false);
    button.set_can_focus(false);
    button.set_focus_on_click(false);
    button
}

/// Builds the shared live REC indicator used by the panel and fullscreen island.
pub(crate) fn build_rec_pill() -> (Button, Label) {
    let pill = Button::new();
    pill.add_css_class("tupai-rec-pill");
    pill.set_valign(Align::Center);
    pill.set_visible(false);
    pill.set_tooltip_text(Some("Stop Recording (Super+Shift+R)"));
    pill.update_property(&[gtk::accessible::Property::Label("Stop Recording")]);

    let content = GtkBox::new(Orientation::Horizontal, 5);
    content.set_valign(Align::Center);
    let dot = GtkBox::new(Orientation::Vertical, 0);
    dot.add_css_class("tupai-rec-dot");
    dot.set_valign(Align::Center);
    dot.set_size_request(8, 8);
    let label = Label::new(Some(&format_rec_label(0)));
    label.add_css_class("tupai-rec-label");
    label.set_valign(Align::Center);
    content.append(&dot);
    content.append(&label);
    pill.set_child(Some(&content));
    (pill, label)
}

/// Right-click menu on the panel capture button.
fn show_capture_menu(
    anchor: &gtk::Widget,
    screenshot: &ScrollSlot<bool>,
    record: &ScrollSlot<bool>,
    open: &ScrollSlot<()>,
) {
    let popover = surface_popover("tupai-context-menu");
    popover.set_parent(anchor);
    popover.set_position(gtk::PositionType::Top);

    let content = GtkBox::new(Orientation::Vertical, 2);
    install_menu_keyboard(&popover, &content);
    let title = label("Capture", Some("tupai-popover-key"));
    title.set_margin_bottom(4);
    content.append(&title);

    let add_item = |label_text: &str, icon: &str, action: CaptureMenuAction| {
        let button = menu_button(label_text, icon);
        let popover = popover.clone();
        let screenshot = screenshot.clone();
        let record = record.clone();
        let open = open.clone();
        button.connect_clicked(move |_| {
            popover.popdown();
            match action {
                CaptureMenuAction::Screenshot(false) => {
                    if let Some(cb) = screenshot.borrow().as_ref() {
                        cb(false);
                    }
                }
                CaptureMenuAction::Screenshot(true) => {
                    if let Some(cb) = screenshot.borrow().as_ref() {
                        cb(true);
                    }
                }
                CaptureMenuAction::Record(false) => {
                    if let Some(cb) = record.borrow().as_ref() {
                        cb(false);
                    }
                }
                CaptureMenuAction::Record(true) => {
                    if let Some(cb) = record.borrow().as_ref() {
                        cb(true);
                    }
                }
                CaptureMenuAction::OpenCapture => {
                    if let Some(cb) = open.borrow().as_ref() {
                        cb(());
                    }
                }
            }
        });
        content.append(&button);
    };

    add_item(
        "Screenshot (Full)",
        "camera-photo-symbolic",
        CaptureMenuAction::Screenshot(false),
    );
    add_item(
        "Screenshot Region",
        "select-rectangular-symbolic",
        CaptureMenuAction::Screenshot(true),
    );
    add_item(
        "Record Screen (Full)",
        "media-record-symbolic",
        CaptureMenuAction::Record(false),
    );
    add_item(
        "Record Region",
        "media-record-symbolic",
        CaptureMenuAction::Record(true),
    );
    add_item(
        "Open DELIMA Capture",
        "camera-video-symbolic",
        CaptureMenuAction::OpenCapture,
    );

    popover.set_child(Some(&content));
    popover.connect_closed(|popover| popover.unparent());
    tupai::context_menu::present(&popover, &content);
}

#[derive(Clone, Copy)]
enum CaptureMenuAction {
    Screenshot(bool),
    Record(bool),
    OpenCapture,
}

/// Formats `REC MM:SS` for callers that keep the timer in panel widgets.
#[must_use]
#[allow(dead_code)]
pub fn format_recording_time(elapsed_secs: u64) -> String {
    format_rec_label(elapsed_secs)
}

/// Formats only the `MM:SS` portion.
#[must_use]
#[allow(dead_code)]
pub fn format_recording_clock(elapsed_secs: u64) -> String {
    format_rec_elapsed(elapsed_secs)
}

/// Pops a single-surface menu up at `(x, y)` with focus on its body.
fn present_menu(popover: &gtk::Popover, content: GtkBox, x: f64, y: f64) {
    install_menu_keyboard(popover, &content);
    popover.set_child(Some(&content));
    let rect = gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1);
    popover.set_pointing_to(Some(&rect));
    tupai::context_menu::present(popover, &content);
}

/// Shows the taskbar slot's context menu.
pub(crate) fn workspace_move_targets(current: usize, count: usize) -> Vec<usize> {
    (1..=count)
        .filter(|workspace| *workspace != current)
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn show_slot_menu(
    anchor: &gtk::Widget,
    x: f64,
    y: f64,
    entry: &TaskbarEntry,
    taskbar: &Rc<RefCell<Taskbar>>,
    on_activate: &Rc<dyn Fn(&TaskbarAction)>,
    pins: &PinState,
    apps: &[DesktopApp],
    app: Option<&DesktopApp>,
) {
    let (popover, content) = build_slot_menu(anchor, entry, taskbar, on_activate, pins, apps, app);
    present_menu(&popover, content, x, y);
}

#[allow(clippy::too_many_arguments)]
fn build_slot_menu(
    anchor: &gtk::Widget,
    entry: &TaskbarEntry,
    taskbar: &Rc<RefCell<Taskbar>>,
    on_activate: &Rc<dyn Fn(&TaskbarAction)>,
    pins: &PinState,
    apps: &[DesktopApp],
    app: Option<&DesktopApp>,
) -> (gtk::Popover, GtkBox) {
    let popover = surface_popover("tupai-context-menu");
    popover.set_parent(anchor);

    let content = GtkBox::new(Orientation::Vertical, 2);
    install_menu_keyboard(&popover, &content);
    let title = label(&entry.name, Some("tupai-popover-key"));
    title.set_margin_bottom(4);
    content.append(&title);

    if uses_multi_window_preview(entry) {
        // One menu row per window so a right-click on a multi-window slot can
        // target a specific window instead of only the guessed primary one.
        let heading = label(
            &format!("{} windows", entry.windows.len()),
            Some("tupai-caption"),
        );
        heading.set_margin_top(4);
        content.append(&heading);
        for item in entry.preview_items().unwrap_or_default() {
            let row = menu_button(
                &format!("{} · {}", item.title, item.workspace_tag),
                if item.focused {
                    "window-restore-symbolic"
                } else {
                    "focus-windows-symbolic"
                },
            );
            row.add_css_class("tupai-window-list-item");
            if item.focused {
                row.add_css_class("tupai-window-list-focused");
            }
            {
                let on_activate = on_activate.clone();
                let popover = popover.clone();
                row.connect_clicked(move |_| {
                    on_activate(&item.focus_action());
                    popover.popdown();
                });
            }
            content.append(&row);
        }
    } else {
        let activate_label = if entry.focused() {
            "Minimize"
        } else if entry.running() {
            "Focus"
        } else {
            "Launch"
        };
        let activate_icon = if entry.focused() {
            "window-minimize-symbolic"
        } else {
            "focus-windows-symbolic"
        };
        let activate = menu_button(activate_label, activate_icon);
        {
            let taskbar = taskbar.clone();
            let on_activate = on_activate.clone();
            let app_id = entry.app_id.clone();
            let popover = popover.clone();
            activate.connect_clicked(move |_| {
                let action = taskbar.borrow().activate(&app_id);
                if let Some(action) = action {
                    on_activate(&action);
                }
                popover.popdown();
            });
        }
        content.append(&activate);
    }

    if let Some(window) = entry.primary_window() {
        let current_ws = taskbar.borrow().active_workspace();
        if window.workspace.max(1) != current_ws {
            let bring = menu_button("Bring to this workspace", "go-jump-symbolic");
            bring.set_tooltip_text(Some("Pull this window here (Ctrl+Click)"));
            {
                let on_activate = on_activate.clone();
                let popover = popover.clone();
                let id = window.id;
                bring.connect_clicked(move |_| {
                    on_activate(&TaskbarAction::MoveWindow {
                        id,
                        workspace: current_ws,
                    });
                    on_activate(&TaskbarAction::Focus(id));
                    popover.popdown();
                });
            }
            content.append(&bring);
        }
        let targets = workspace_move_targets(window.workspace, pins.workspace_count());
        if !targets.is_empty() {
            let move_label = label("Move to Workspace", Some("tupai-caption"));
            move_label.set_margin_top(4);
            content.append(&move_label);
            let row = GtkBox::new(Orientation::Horizontal, 3);
            row.add_css_class("tupai-workspace-targets");
            for workspace in targets {
                let target = Button::with_label(&workspace.to_string());
                target.add_css_class("tupai-context-item");
                target.add_css_class("tupai-workspace-target");
                target.set_focusable(false);
                target.set_can_focus(false);
                target.set_focus_on_click(false);
                target.set_tooltip_text(Some(&format!("Move to Workspace {workspace}")));
                target.update_property(&[gtk::accessible::Property::Label(&format!(
                    "Move to Workspace {workspace}"
                ))]);
                let on_activate = on_activate.clone();
                let popover = popover.clone();
                let id = window.id;
                target.connect_clicked(move |_| {
                    on_activate(&TaskbarAction::MoveWindow { id, workspace });
                    popover.popdown();
                });
                row.append(&target);
            }
            content.append(&row);
        }

        let id = window.id;
        let close = menu_button("Close", "window-close-symbolic");
        {
            let on_activate = on_activate.clone();
            let popover = popover.clone();
            close.connect_clicked(move |_| {
                on_activate(&TaskbarAction::CloseWindow(id));
                popover.popdown();
            });
        }
        content.append(&close);

        let force_quit = menu_button("Force Quit", "process-stop-symbolic");
        force_quit.add_css_class("tupai-context-destructive");
        {
            let on_activate = on_activate.clone();
            let popover = popover.clone();
            force_quit.connect_clicked(move |_| {
                on_activate(&TaskbarAction::ForceQuit(id));
                popover.popdown();
            });
        }
        content.append(&force_quit);
    }

    if let Some(app) = app {
        let pinned = pins.is_pinned(&app.id);
        let pin_label = if pinned {
            "Unpin from Panel"
        } else {
            "Pin to Panel"
        };
        let pin_button = menu_button(pin_label, "view-pin-symbolic");
        {
            let pins = pins.clone();
            let app = app.clone();
            let popover = popover.clone();
            let notice = label("", Some("tupai-caption"));
            notice.set_visible(false);
            let notice_hit = notice.clone();
            pin_button.connect_clicked(move |_| {
                if !pins.is_pinned(&app.id) && pins.pinned().len() >= PinState::MAX_PINNED {
                    notice_hit.set_label(&format!(
                        "Panel is full ({}) — unpin an app first.",
                        PinState::MAX_PINNED
                    ));
                    notice_hit.set_visible(true);
                    return;
                }
                // Pop down before the pin lands: the toggle rebuilds the taskbar,
                // which would otherwise finalize this popover's anchor while the
                // popover is still shown.
                popover.popdown();
                pins.toggle_pin(&app);
            });
            content.append(&notice);
        }
        content.append(&pin_button);

        let add_pin = menu_button("Add Pin…", "list-add-symbolic");
        {
            let pins = pins.clone();
            let apps = apps.to_vec();
            let slot = anchor.clone();
            let popover = popover.clone();
            add_pin.connect_clicked(move |_| {
                popover.popdown();
                // Anchored to the taskbar slot, not to the row that is going away
                // with this popover.
                show_pin_picker(&slot, None, &pins, &apps, "Add Pinned App…");
            });
        }
        content.append(&add_pin);
    }

    (popover, content)
}

/// Compact searchable picker over the unpinned installed apps.
///
/// Clicking a row pins it and closes the picker; when the panel is already at
/// [`PinState::MAX_PINNED`] the rows stay visible but a notice explains why
/// nothing happens.
fn show_pin_picker(
    anchor: &gtk::Widget,
    at: Option<(f64, f64)>,
    pins: &PinState,
    apps: &[DesktopApp],
    title_text: &str,
) {
    let popover = surface_popover("tupai-context-menu");
    popover.set_parent(anchor);

    let content = GtkBox::new(Orientation::Vertical, 4);
    install_menu_keyboard(&popover, &content);
    let title = label(title_text, Some("tupai-popover-key"));
    content.append(&title);

    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search applications"));
    search.add_css_class("tupai-launcher-search");
    content.append(&search);

    let list = GtkBox::new(Orientation::Vertical, 2);
    let candidates: Vec<DesktopApp> = apps
        .iter()
        .filter(|app| !pins.is_pinned(&app.id))
        .cloned()
        .collect();
    let full = pins.pinned().len() >= PinState::MAX_PINNED;
    let notice = label(
        &format!(
            "Panel is full ({}) — unpin an app first.",
            PinState::MAX_PINNED
        ),
        Some("tupai-caption"),
    );
    notice.set_visible(full);
    content.append(&notice);

    let mut rows: Vec<(String, Button)> = Vec::with_capacity(candidates.len());
    if candidates.is_empty() {
        list.append(&label(
            "Every installed app is already pinned.",
            Some("tupai-dim"),
        ));
    }
    for app in &candidates {
        let row = menu_button(&app.name, "view-pin-symbolic");
        row.set_sensitive(!full);
        let pins = pins.clone();
        let target = app.clone();
        let popover = popover.clone();
        row.connect_clicked(move |_| {
            // Same ordering as the slot menu: the toggle rebuilds the panel.
            popover.popdown();
            pins.toggle_pin(&target);
        });
        list.append(&row);
        rows.push((app.name.to_lowercase(), row));
    }

    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .kinetic_scrolling(false)
        .max_content_height(260)
        .propagate_natural_height(true)
        .child(&list)
        .build();
    content.append(&scroller);

    // Type-to-filter over the same rows, so a long application list stays
    // usable without a second widget tree.
    search.connect_search_changed(move |entry| {
        let needle = entry.text().to_lowercase();
        for (name, button) in &rows {
            button.set_visible(needle.is_empty() || name.contains(&needle));
        }
    });

    popover.set_child(Some(&content));
    if let Some((x, y)) = at {
        let rect = gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1);
        popover.set_pointing_to(Some(&rect));
    }
    tupai::context_menu::present(&popover, &content);
    search.grab_focus();
}

/// Themed icon with a fallback and a fixed pixel size.
pub(crate) fn app_icon(icon: &str, size: i32) -> Image {
    let image = Image::new();
    image.set_paintable(Some(&app_paintable_at(icon, size)));
    image.set_pixel_size(size);
    image
}

/// Resolved icon paintable for a desktop entry, looked up for one pixel size.
///
/// Icon lookups hit the theme index and may load a file from disk, so they are
/// cached per `(icon, size)`. The size is part of the key deliberately: GTK
/// 4.20's SVG renderer asserts (`generate_layouts: node->characters.chunks ==
/// NULL`) when the *same* icon paintable is rasterised at a second size, which
/// aborted the whole shell the first time the Edit page painted its 20px rows
/// after the 44px All Apps tiles. One paintable per size keeps every icon on
/// the single-size render path.
pub(crate) fn app_paintable_at(icon: &str, size: i32) -> gtk::gdk::Paintable {
    type Key = (String, i32);
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<Key, gtk::gdk::Paintable>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let key = if icon.is_empty() {
        "application-x-executable-symbolic"
    } else {
        icon
    };
    let size = size.clamp(1, 512);
    let cache_key: Key = (key.to_string(), size);
    CACHE.with(|cache| {
        if let Some(paintable) = cache.borrow().get(&cache_key) {
            return paintable.clone();
        }
        let paintable: gtk::gdk::Paintable = if key.contains('/') {
            gtk::gdk::Texture::from_filename(key)
                .map(|texture| texture.upcast())
                .unwrap_or_else(|_| themed_paintable("application-x-executable", size))
        } else {
            themed_paintable(key, size)
        };
        cache.borrow_mut().insert(cache_key, paintable.clone());
        paintable
    })
}

/// Themed icon paintable, resolved once per `(name, size)` by
/// [`app_paintable_at`].
fn themed_paintable(name: &str, size: i32) -> gtk::gdk::Paintable {
    let Some(display) = gtk::gdk::Display::default() else {
        return gtk::gdk::Paintable::new_empty(size, size);
    };
    let theme = gtk::IconTheme::for_display(&display);
    theme
        .lookup_icon(
            name,
            &[],
            size,
            1,
            gtk::TextDirection::None,
            gtk::IconLookupFlags::empty(),
        )
        .upcast()
}

/// Tray power icon that never lies about the hardware.
///
/// A battery icon on an AC-only desktop implies a charge level that does not
/// exist. With a battery the glyph is the power profile; without one it is the
/// AC adapter plug, which reads as sharp and intentional at 16px next to the
/// Wi-Fi, Audio and Clipboard icons (`preferences-system-power-symbolic` is a
/// meter-style glyph that renders as a blurry smudge at panel size and is not
/// even present in the default Adwaita theme).
pub fn power_tray_icon_for(has_battery: bool) -> &'static str {
    if has_battery {
        "power-profile-balanced-symbolic"
    } else {
        "ac-adapter-symbolic"
    }
}

/// Tray power icon for this machine.
fn power_tray_icon() -> &'static str {
    power_tray_icon_for(crate::quick_state::has_hardware_battery())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pin_state::PinState;
    use crate::shell_ui::wheel_step;

    fn scroll_controllers(widget: &gtk::Widget) -> Vec<gtk::EventControllerScroll> {
        let controllers = widget.observe_controllers();
        let mut out = Vec::new();
        for index in 0..controllers.n_items() {
            if let Some(object) = controllers.item(index)
                && let Ok(scroll) = object.downcast::<gtk::EventControllerScroll>()
            {
                out.push(scroll);
            }
        }
        out
    }

    fn click_controllers(widget: &gtk::Widget) -> Vec<gtk::GestureClick> {
        let controllers = widget.observe_controllers();
        let mut out = Vec::new();
        for index in 0..controllers.n_items() {
            if let Some(object) = controllers.item(index)
                && let Ok(click) = object.downcast::<gtk::GestureClick>()
            {
                out.push(click);
            }
        }
        out
    }

    #[gtk::test]
    fn independent_metrics_override_the_preset_without_changing_it() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        panel.set_pins(PinState::new(vec![app("foot")]), vec![app("foot")]);
        panel.set_taskbar(&[app("foot")], |_| {});

        panel.set_size(PanelSize::Large);
        assert_eq!(panel.root.height_request(), 46);
        assert_eq!(panel.icon_size.get(), 26);
        assert_eq!(panel.size.get(), PanelSize::Large);

        // A shorter custom bar with larger icons is a legal combination: the
        // preset keeps its CSS chrome, the two logical sizes stand alone.
        panel.set_metrics(PanelSize::Large, 52, 32);
        assert_eq!(panel.root.height_request(), 52);
        assert_eq!(panel.icon_size.get(), 32);
        assert_eq!(panel.size.get(), PanelSize::Large);
        assert!(panel.root.has_css_class(PanelSize::Large.css_class()));
        assert!(!panel.root.has_css_class(PanelSize::Standard.css_class()));
    }

    #[gtk::test]
    fn middle_click_on_workspace_indicator_snaps_dominant() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let hits = Rc::new(Cell::new(0_u32));
        let snap_hits = hits.clone();
        panel.set_workspace_snap(move || snap_hits.set(snap_hits.get() + 1));

        let workspace: gtk::Widget = panel.workspace.clone().upcast();
        let middle = click_controllers(&workspace)
            .into_iter()
            .find(|click| click.button() == gtk::gdk::BUTTON_MIDDLE)
            .expect("workspace indicator middle-click");
        middle.emit_by_name::<()>("released", &[&1i32, &0.0f64, &0.0f64]);
        assert_eq!(hits.get(), 1, "middle-click dispatches SnapDominant");
        clock.stop();
    }

    #[gtk::test]
    fn keyboard_indicator_reports_state_mode_and_mouse_trigger() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);

        let clicks = Rc::new(Cell::new(0));
        let click_counter = clicks.clone();
        panel.set_osk_click(move || click_counter.set(click_counter.get() + 1));
        panel.activate_osk_indicator_for_test();
        assert_eq!(clicks.get(), 1, "primary click always toggles");

        let pointers = Rc::new(RefCell::new(Vec::new()));
        let pointer_log = pointers.clone();
        panel.set_osk_pointer_click(move |button| pointer_log.borrow_mut().push(button));
        panel.pointer_osk_indicator_for_test(gtk::gdk::BUTTON_MIDDLE);
        panel.pointer_osk_indicator_for_test(gtk::gdk::BUTTON_PRIMARY);
        assert_eq!(
            *pointers.borrow(),
            vec![gtk::gdk::BUTTON_MIDDLE],
            "only non-primary buttons reach the configurable mouse trigger"
        );

        panel.set_osk_visible(true);
        assert!(
            panel
                .osk_indicator_text()
                .contains(&tupai::i18n::tr("osk.state.on"))
        );
        panel.set_gamepad_mode(ControlModeWire::Armed);
        assert!(
            panel
                .osk_indicator_text()
                .contains(&tupai::i18n::tr("osk.gamepad.mode.armed"))
        );
        panel.set_osk_visible(false);
        let text = panel.osk_indicator_text();
        assert!(text.contains(&tupai::i18n::tr("osk.state.off")));
        assert!(text.contains(&tupai::i18n::tr("osk.gamepad.mode.armed")));
        let locked_off = panel.osk_indicator_width_request();
        panel.set_osk_visible(true);
        panel.set_gamepad_mode(ControlModeWire::Control);
        assert_eq!(
            panel.osk_indicator_width_request(),
            locked_off,
            "OSK indicator width must stay fixed across state/mode changes"
        );
        assert!(
            locked_off.0 > 0 || locked_off.1 > 0,
            "OSK indicator must reserve a width so neighboring panel items do not shift"
        );
        clock.stop();
    }

    #[gtk::test]
    fn osk_on_css_overrides_panel_indicator_color_with_accent() {
        let _gtk = crate::gtk_test_lock::lock();
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let provider = gtk::CssProvider::new();
        let base = "
@define-color cr_accent #2563eb;
@define-color cr_on_accent #ffffff;
@define-color cr_accent_soft alpha(#2563eb, 0.18);
@define-color cr_accent_hover #3b82f6;
@define-color cr_destructive #ef4444;
@define-color cr_glass_float rgba(20,20,24,0.85);
@define-color cr_glass_card rgba(24,24,28,0.92);
@define-color cr_bg #111111;
@define-color cr_content #222222;
@define-color cr_surface #2a2a2e;
@define-color cr_chrome #18181b;
@define-color cr_border rgba(255,255,255,0.12);
@define-color cr_border_strong rgba(255,255,255,0.22);
@define-color cr_hover rgba(255,255,255,0.08);
@define-color cr_active rgba(255,255,255,0.14);
@define-color cr_text #f4f4f5;
@define-color cr_text_muted #a1a1aa;
";
        provider.load_from_string(&format!("{base}{}", include_str!("shell.css")));
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 20,
        );
        let panel = GtkBox::new(Orientation::Horizontal, 0);
        panel.add_css_class("tupai-panel");
        let button = Button::new();
        button.add_css_class("tupai-indicator");
        button.add_css_class("tupai-osk-indicator");
        button.add_css_class("tupai-osk-on");
        let text = Label::new(Some("On · Normal"));
        text.add_css_class("tupai-osk-state");
        button.set_child(Some(&text));
        panel.append(&button);
        let color = text.color();
        assert!(
            (color.blue() - color.red()) > 0.5,
            "expected accent color on active OSK label, got {color}"
        );
        button.set_state_flags(gtk::StateFlags::PRELIGHT, false);
        let hover = text.color();
        assert!(
            (hover.blue() - hover.red()) > 0.5,
            "expected accent color on hovered active OSK label, got {hover}"
        );
        button.remove_css_class("tupai-osk-on");
        let idle_hover = text.color();
        assert!(
            idle_hover.red() > 0.9 && idle_hover.green() > 0.9 && idle_hover.blue() > 0.9,
            "expected light hover ink on dark glass, got {idle_hover}"
        );
        gtk::style_context_remove_provider_for_display(&display, &provider);
    }

    #[test]
    fn panel_scroll_maps_wheel_notches_to_strip_pixels() {
        // One notch is a fixed distance in either direction, never a fraction:
        // GTK normalizes a wheel event to `delta == ±1.0`.
        assert_eq!(pan_delta_px(true, 1.0), Some(PAN_NOTCH_PIXELS as i32));
        assert_eq!(pan_delta_px(true, -1.0), Some(-(PAN_NOTCH_PIXELS as i32)));
        assert_eq!(pan_delta_px(true, 3.0), pan_delta_px(true, 1.0));

        // A zero delta is not a pan: the compositor would animate nothing.
        assert_eq!(pan_delta_px(true, 0.0), None);
        assert_eq!(pan_delta_px(false, 0.0), None);
        assert_eq!(pan_delta_px(false, f64::NAN), None);
    }

    #[test]
    fn panel_scroll_scales_smooth_touchpad_deltas() {
        // Smooth deltas are logical pixels and need a gain, or a flick creeps.
        assert_eq!(pan_delta_px(false, 4.0), Some(10));
        assert_eq!(pan_delta_px(false, -4.0), Some(-10));
        // Sub-pixel noise rounds to no pan instead of jittering the strip.
        assert_eq!(pan_delta_px(false, 0.1), None);
    }

    #[test]
    fn panel_scroll_direction_matches_the_workspace_pill() {
        // Scroll up (negative dy) must move toward the previous workspace, i.e.
        // the strip travels backwards, exactly like the pill's step mapping.
        assert_eq!(pan_delta_px(true, -1.0).map(i32::signum), Some(-1));
        assert_eq!(wheel_step(-1.0).map(|s| -s), Some(-1));
        assert_eq!(pan_delta_px(true, 1.0).map(i32::signum), Some(1));
        assert_eq!(wheel_step(1.0).map(|s| -s), Some(1));
    }

    /// The panel pans the workspace strip, but the speaker and the workspace
    /// pill keep their own scroll handling.
    ///
    /// Both live in the `Bubble` phase, so the innermost controller runs first
    /// and its `Propagation::Stop` is what keeps a volume change from also
    /// panning the desktop; this test pins that layering down.
    #[gtk::test]
    fn panel_scroll_is_pan_wide_and_targeted_controls_claim_their_own() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let pins = PinState::new(vec![app("firefox")]);
        panel.set_pins(pins.clone(), vec![app("firefox")]);
        panel.set_indicators(|_| {});
        panel.set_taskbar(&pins.pinned(), |_| {});

        let root: gtk::Widget = panel.widget().clone().upcast();
        let root_scroll = scroll_controllers(&root);
        assert_eq!(
            root_scroll.len(),
            1,
            "exactly one panel-wide scroll handler"
        );
        assert_eq!(
            root_scroll[0].propagation_phase(),
            gtk::PropagationPhase::Bubble,
            "a capture-phase handler would steal the targeted controls' events"
        );
        assert!(
            root_scroll[0]
                .flags()
                .contains(gtk::EventControllerScrollFlags::BOTH_AXES),
            "the panel listens on both axes and ignores horizontal-dominant gestures itself"
        );

        // Tray children after `set_indicators`: bluetooth, network, volume,
        // clipboard, screenshot, power.
        let volume = panel
            .tray
            .first_child()
            .and_then(|child| child.next_sibling())
            .and_then(|child| child.next_sibling())
            .expect("volume indicator");
        let volume_scroll = scroll_controllers(&volume);
        assert_eq!(
            volume_scroll.len(),
            1,
            "the speaker keeps its own scroll handler"
        );
        assert_eq!(
            volume_scroll[0].propagation_phase(),
            gtk::PropagationPhase::Bubble
        );

        let workspace: gtk::Widget = panel.workspace.clone().upcast();
        assert_eq!(
            scroll_controllers(&workspace).len(),
            1,
            "the workspace pill keeps its discrete stepping"
        );

        // The targeted widgets are strictly inside the panel, which is what
        // makes the inner controller run first.
        assert!(volume.is_ancestor(&root));
        assert!(workspace.is_ancestor(&root));

        // The pin model drove the taskbar: one slot for the pinned app.
        assert_eq!(panel.launcher.observe_children().n_items(), 1);
        clock.stop();
    }

    #[gtk::test]
    fn panel_speaker_reports_mute_and_unmute_on_the_same_button() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let clicked = Rc::new(Cell::new(None));
        let record = clicked.clone();
        panel.set_indicators(move |page| record.set(Some(page)));
        let volume = panel
            .tray
            .first_child()
            .and_then(|child| child.next_sibling())
            .and_then(|child| child.next_sibling())
            .and_then(|child| child.downcast::<Button>().ok())
            .expect("volume indicator");
        volume.emit_clicked();
        assert_eq!(clicked.get(), Some(TrayPage::Audio));

        panel.set_volume_display("audio-volume-muted-symbolic", 55, true);
        let tip = volume.tooltip_text().expect("muted tooltip").to_string();
        assert!(tip.contains("Muted"), "muted tooltip: {tip}");
        assert!(tip.contains("55%"), "the level stays visible: {tip}");
        assert!(volume.has_css_class("tupai-audio-mute-active"));
        let icon = volume
            .first_child()
            .and_then(|child| child.downcast::<Image>().ok())
            .expect("speaker icon");
        assert_eq!(
            icon.icon_name().as_deref(),
            Some("audio-volume-muted-symbolic")
        );

        panel.set_volume_display("audio-volume-high-symbolic", 55, false);
        let tip = volume.tooltip_text().expect("unmuted tooltip").to_string();
        assert!(tip.contains("Volume"), "unmuted tooltip: {tip}");
        assert!(!volume.has_css_class("tupai-audio-mute-active"));
        clock.stop();
    }

    #[gtk::test]
    fn panel_rec_pill_tracks_live_recording_state() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        assert!(!panel.recording_visible(), "hidden while idle");
        panel.set_recording(Some(65));
        assert!(panel.recording_visible(), "visible while recording");
        assert_eq!(panel.recording_label(), "REC 01:05");
        panel.set_recording(Some(0));
        assert_eq!(panel.recording_label(), "REC 00:00");
        panel.set_recording(None);
        assert!(!panel.recording_visible(), "hidden again after stop");
        clock.stop();
    }

    fn app(id: &str) -> crate::desktop_apps::DesktopApp {
        crate::desktop_apps::DesktopApp {
            id: id.into(),
            name: id.into(),
            icon: "application-x-executable-symbolic".into(),
            exec: id.into(),
            wm_class: None,
        }
    }

    /// GTK 4.20's SVG renderer aborts the process when the same icon paintable
    /// is rasterised at a second size (the Edit page's 20px rows after the All
    /// Apps tiles at 44px). Paintables are therefore cached per size; a revert
    /// to a name-only cache would bring the freeze back.
    #[gtk::test]
    fn app_icons_are_cached_per_pixel_size() {
        let _gtk = crate::gtk_test_lock::lock();
        let icon = "application-x-executable-symbolic";
        let small = app_paintable_at(icon, 20);
        let large = app_paintable_at(icon, 44);
        assert!(small != large, "each pixel size needs its own paintable");
        assert!(
            app_paintable_at(icon, 20) == small,
            "repeated lookups at one size reuse the cached paintable"
        );
    }

    fn descendant_buttons(widget: &gtk::Widget) -> Vec<Button> {
        let mut out = Vec::new();
        collect_descendant_buttons(widget, &mut out);
        out
    }

    fn collect_descendant_buttons(widget: &gtk::Widget, out: &mut Vec<Button>) {
        if let Ok(button) = widget.clone().downcast::<Button>() {
            out.push(button);
        }
        let children = widget.observe_children();
        for index in 0..children.n_items() {
            if let Some(child) = children.item(index)
                && let Ok(child) = child.downcast::<gtk::Widget>()
            {
                collect_descendant_buttons(&child, out);
            }
        }
    }

    #[gtk::test]
    fn menu_buttons_and_slot_menu_rows_are_not_focusable() {
        let _gtk = crate::gtk_test_lock::lock();
        let standalone = menu_button("Force Quit", "process-stop-symbolic");
        assert!(!standalone.is_focusable());
        assert!(!standalone.can_focus());
        assert!(!standalone.property::<bool>("focus-on-click"));

        let app = app("foot");
        let mut taskbar = crate::taskbar::Taskbar::new(vec![app.clone()]);
        taskbar.set_windows(vec![run_window(1, "First", 1)]);
        let taskbar = Rc::new(RefCell::new(taskbar));
        let pins = PinState::new(vec![app.clone()]);
        let apps = vec![app.clone()];
        let on_activate: Rc<dyn Fn(&crate::taskbar::TaskbarAction)> = Rc::new(|_| {});
        let anchor: gtk::Widget = Button::new().upcast();
        let entry = taskbar.borrow().entries()[0].clone();
        let (popover, content) = build_slot_menu(
            &anchor,
            &entry,
            &taskbar,
            &on_activate,
            &pins,
            &apps,
            Some(&app),
        );
        assert!(popover.default_widget().is_none());
        assert!(!popover.has_arrow());
        assert!(popover.has_css_class("tupai-context-menu"));
        assert!(content.can_focus());
        assert!(!content.has_css_class("tupai-context-sheet"));
        assert!(!content.has_css_class("tupai-glass"));

        let content_widget: gtk::Widget = content.clone().upcast();
        let buttons = descendant_buttons(&content_widget);
        assert!(buttons.len() >= 3);
        assert!(
            buttons
                .iter()
                .any(|button| button.has_css_class("tupai-context-destructive")),
            "the slot menu must include the destructive row"
        );
        for button in buttons {
            assert!(!button.is_focusable(), "menu rows must not be focusable");
            assert!(!button.can_focus(), "menu rows must not take focus");
            assert!(
                !button.property::<bool>("focus-on-click"),
                "clicking a menu row must not focus it"
            );
        }
        popover.unparent();
    }

    #[gtk::test]
    fn present_menu_clears_default_focus_and_focuses_the_body() {
        let _gtk = crate::gtk_test_lock::lock();
        let window = gtk::Window::new();
        let root = GtkBox::new(Orientation::Vertical, 2);
        let previous = Button::new();
        let anchor = Button::new();
        root.append(&previous);
        root.append(&anchor);
        window.set_child(Some(&root));
        window.present();
        assert!(pump_until(|| window.is_active()));
        previous.grab_focus();
        assert!(
            pump_until(|| previous.has_focus()),
            "the previous focus owner must be active before the menu opens"
        );
        let popover = surface_popover("tupai-context-menu");
        popover.set_parent(&anchor);
        let content = GtkBox::new(Orientation::Vertical, 2);
        let row = menu_button("Force Quit", "process-stop-symbolic");
        content.append(&row);
        present_menu(&popover, content.clone(), 0.0, 0.0);
        assert!(popover.default_widget().is_none());
        assert!(content.is_focusable());
        assert!(content.can_focus());
        assert!(
            pump_until(|| content.has_focus()),
            "menu body must receive keyboard focus instead of a row"
        );
        assert!(!row.has_focus());
        assert!(popover.has_css_class(tupai::context_menu::MENU_CLASS));
        assert!(
            content.has_css_class(tupai::context_menu::IDLE_CLASS),
            "a pointer-opened panel menu starts neutral"
        );
        assert!(
            !row.has_css_class(tupai::context_menu::ACTIVE_CLASS),
            "no panel menu row starts highlighted"
        );

        let controller = {
            let controllers = content.observe_controllers();
            (0..controllers.n_items())
                .filter_map(|index| controllers.item(index))
                .find_map(|controller| controller.downcast::<gtk::EventControllerKey>().ok())
                .expect("shared context-menu key controller installed")
        };
        let _: bool = controller.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Down,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert!(
            row.has_css_class(tupai::context_menu::ACTIVE_CLASS),
            "Down highlights the first panel menu row"
        );
        let _: bool = controller.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Escape,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert!(
            pump_until(|| !popover.is_mapped()),
            "Escape closes the panel menu"
        );
        assert!(
            pump_until(|| {
                gtk::prelude::GtkWindowExt::focus(&window)
                    .is_some_and(|focus| focus == previous)
            }),
            "closing the panel menu restores the previous focus owner"
        );
        if popover.parent().is_some() {
            popover.unparent();
        }
        window.destroy();
    }

    fn strip_css_comments(css: &str) -> String {
        let mut out = String::with_capacity(css.len());
        let mut chars = css.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '/' && chars.peek() == Some(&'*') {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn css_blocks(css: &str) -> Vec<(Vec<String>, String)> {
        let stripped = strip_css_comments(css);
        let mut blocks = Vec::new();
        let mut rest = stripped.as_str();
        while let Some(open) = rest.find('{') {
            let before = &rest[..open];
            let selector_text = before.rsplit_once(';').map_or(before, |(_, tail)| tail);
            let selectors = selector_text
                .split(',')
                .map(|selector| selector.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|selector| !selector.is_empty())
                .collect();
            let after = &rest[open + 1..];
            let close = after.find('}').unwrap_or(after.len());
            let body = after[..close].trim().to_string();
            blocks.push((selectors, body));
            rest = if close < after.len() {
                &after[close + 1..]
            } else {
                ""
            };
        }
        blocks
    }

    fn selector_body(blocks: &[(Vec<String>, String)], selector: &str) -> Option<String> {
        blocks
            .iter()
            .find(|(selectors, _)| selectors.iter().any(|candidate| candidate == selector))
            .map(|(_, body)| body.clone())
    }

    #[test]
    fn shell_css_paints_single_layer_popovers_and_quiet_focus_rows() {
        let blocks = css_blocks(include_str!("shell.css"));
        for bare in [
            ".tupai-confirm",
            ".tupai-context-sheet",
            ".tupai-window-preview",
        ] {
            assert!(
                !blocks
                    .iter()
                    .any(|(selectors, _)| selectors.iter().any(|selector| selector == bare)),
                "{bare} must not paint a nested card"
            );
        }
        let contents_selectors = [
            "popover.tupai-confirm > contents",
            "popover.tupai-context-menu > contents",
            "popover.tupai-window-preview > contents",
        ];
        for selector in contents_selectors {
            let body = selector_body(&blocks, selector)
                .unwrap_or_else(|| panic!("missing single-layer rule for {selector}"));
            assert!(
                body.contains("background-color: @cr_glass_card;"),
                "{selector}: {body}"
            );
            assert!(body.contains("border: 1px solid"), "{selector}: {body}");
            assert!(body.contains("box-shadow:"), "{selector}: {body}");
            for prefix in [
                ".tupai-light-glass ",
                ".tupai-matte-glass ",
                ".tupai-solid-surface ",
            ] {
                let mode_selector = format!("{prefix}{selector}");
                assert!(
                    selector_body(&blocks, &mode_selector).is_some(),
                    "missing surface mode rule for {mode_selector}"
                );
            }
        }
        for shell_selector in [
            "popover.tupai-confirm",
            "popover.tupai-context-menu",
            "popover.tupai-window-preview",
        ] {
            let body = selector_body(&blocks, shell_selector)
                .unwrap_or_else(|| panic!("missing transparent shell rule for {shell_selector}"));
            assert!(
                body.contains("background-color: transparent;"),
                "{shell_selector}: {body}"
            );
            assert!(
                body.contains("box-shadow: none;"),
                "{shell_selector}: {body}"
            );
            assert!(body.contains("border: none;"), "{shell_selector}: {body}");
        }
        for focus_selector in [
            ".tupai-context-item:focus",
            ".tupai-context-item:focus-visible",
        ] {
            let body = selector_body(&blocks, focus_selector)
                .unwrap_or_else(|| panic!("missing focus suppression for {focus_selector}"));
            assert!(
                body.contains("background-color: transparent;"),
                "{focus_selector}: {body}"
            );
            assert!(body.contains("outline: none;"), "{focus_selector}: {body}");
            assert!(
                body.contains("box-shadow: none;"),
                "{focus_selector}: {body}"
            );
        }
        assert!(selector_body(&blocks, ".tupai-context-item.tupai-menu-active").is_some());
        let idle = selector_body(
            &blocks,
            ".tupai-menu-idle .tupai-context-item:hover:not(.tupai-menu-active)",
        )
        .expect("shell CSS must mirror Tupai pointer-idle suppression");
        assert!(idle.contains("background-color: transparent;"));
        assert!(idle.contains("outline: none;"));
        assert!(idle.contains("box-shadow: none;"));
    }

    #[test]
    fn power_icon_never_pretends_a_battery_exists() {
        // AC-only desktops get the plug: a battery glyph would imply a charge
        // level that does not exist, and the old meter glyph rendered as a
        // blurry smudge at 16px.
        assert_eq!(power_tray_icon_for(false), "ac-adapter-symbolic");
        assert_ne!(power_tray_icon_for(false), power_tray_icon_for(true));
        assert_eq!(power_tray_icon_for(true), "power-profile-balanced-symbolic");
    }

    #[test]
    fn workspace_move_targets_exclude_the_current_workspace() {
        assert_eq!(workspace_move_targets(1, 4), vec![2, 3, 4]);
        assert_eq!(workspace_move_targets(3, 4), vec![1, 2, 4]);
        assert!(workspace_move_targets(1, 1).is_empty());
    }

    #[test]
    fn workspace_scroll_maps_up_to_prev_and_down_to_next() {
        // `BottomPanel` negates `wheel_step` so scroll-up (-dy) steps -1 (prev)
        // and scroll-down (+dy) steps +1 (next).
        assert_eq!(wheel_step(-1.0).map(|s| -s), Some(-1));
        assert_eq!(wheel_step(1.0).map(|s| -s), Some(1));
        assert_eq!(wheel_step(0.0), None);
    }

    #[test]
    fn permille_mapping_and_wrap_seam_split_are_continuous() {
        assert_eq!(wrap_permille(0, 4), 0);
        assert_eq!(wrap_permille(4000, 4), 0);
        assert_eq!(wrap_permille(-250, 4), 3750);
        assert_eq!(wrap_permille(9500, 4), 1500);

        assert!((permille_to_fraction(1500, 4) - 1.5).abs() < 1e-9);
        assert!((permille_to_fraction(4000, 4) - 0.0).abs() < 1e-9);

        let width = 48.0; // 4 stations * 12px
        // Station centers sit at 6, 18, 30, 42.
        let p0 = workspace_thumb_placement(0, 4, width);
        assert!((p0.primary.center_x - 6.0).abs() < 1e-9);
        assert_eq!(p0.primary.alpha, 1.0);
        assert_eq!(p0.wrapped, None);

        let p_mid = workspace_thumb_placement(1500, 4, width);
        assert!((p_mid.primary.center_x - 24.0).abs() < 1e-9);
        assert_eq!(p_mid.wrapped, None);

        // Halfway across the wrap seam (3500 -> WS 4 .. WS 1):
        // departing thumb is at right edge (48.0), arriving thumb is at left edge (0.0).
        let seam = workspace_thumb_placement(3500, 4, width);
        assert!((seam.primary.center_x - 48.0).abs() < 1e-9);
        let wrapped = seam.wrapped.expect("wrap seam produces split sibling");
        assert!((wrapped.center_x - 0.0).abs() < 1e-9);
        assert!((seam.primary.alpha - wrapped.alpha).abs() < 1e-9);

        // Pointer X round-trips cleanly back to permille, including at the seam edges.
        assert_eq!(pointer_x_to_permille(6.0, 4, width), 0);
        assert_eq!(pointer_x_to_permille(18.0, 4, width), 1000);
        assert_eq!(pointer_x_to_permille(30.0, 4, width), 2000);
        assert_eq!(pointer_x_to_permille(42.0, 4, width), 3000);
        assert_eq!(pointer_x_to_permille(48.0, 4, width), 3500);
        assert_eq!(pointer_x_to_permille(0.0, 4, width), 3500);
        assert_eq!(pointer_x_to_permille(54.0, 4, width), 0);
        assert_eq!(pointer_x_to_permille(-6.0, 4, width), 3000);

        assert_eq!(pointer_x_to_workspace_index(2.0, 4, width), 0);
        assert_eq!(pointer_x_to_workspace_index(20.0, 4, width), 1);
        assert_eq!(pointer_x_to_workspace_index(45.0, 4, width), 3);
        assert_eq!(pointer_x_to_workspace_index(200.0, 4, width), 3);
    }

    #[test]
    fn smooth_panel_scroll_accumulates_micro_deltas_and_preserves_remainder() {
        let mut acc = 0.0_f64;
        // Micro-deltas below 0.2 (< 0.5px after 2.5x gain) accumulate without dropping.
        assert_eq!(accumulate_pan_delta(&mut acc, false, 0.12), None);
        assert_eq!(accumulate_pan_delta(&mut acc, false, 0.12), Some(1));
        // Remainder (0.24 - 0.40 = -0.16) stays coherent.
        assert!((acc - (-0.16)).abs() < 1e-9);

        // Discrete wheel notch clears accumulator and emits full notch distance.
        assert_eq!(
            accumulate_pan_delta(&mut acc, true, 1.0),
            Some(PAN_NOTCH_PIXELS as i32)
        );
        assert_eq!(acc, 0.0);

        // Direct workspace pill smooth scroll wraps cleanly across 0..4000.
        let mut pill_acc = 0.0;
        let next = accumulate_pill_seek_permille(&mut pill_acc, 3990, 4, 1.0);
        assert_eq!(next, Some(10));
        let back = accumulate_pill_seek_permille(&mut pill_acc, 10, 4, -1.0);
        assert_eq!(back, Some(3990));
    }

    #[test]
    fn clock_formats_12h_and_24h_consistently() {
        let afternoon = gtk::glib::DateTime::from_utc(2026, 12, 13, 18, 5, 0.0).expect("valid dt");
        assert_eq!(format_clock_time(&afternoon, false), "Dec 13 6:05 PM");
        assert_eq!(format_clock_time(&afternoon, true), "Dec 13 18:05");

        let morning = gtk::glib::DateTime::from_utc(2026, 12, 3, 6, 9, 0.0).expect("valid dt");
        assert_eq!(format_clock_time(&morning, false), "Dec 3 6:09 AM");
        assert_eq!(format_clock_time(&morning, true), "Dec 3 06:09");
    }

    /// Pumps the default GLib context until `done` is true or two seconds pass.
    fn pump_until(done: impl Fn() -> bool) -> bool {
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !done() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        done()
    }

    #[gtk::test]
    fn dnd_hover_timer_fires_and_clears_its_source() {
        let _gtk = crate::gtk_test_lock::lock();
        let hover = DndHoverTimer::new();
        let fired = Rc::new(Cell::new(false));
        let flag = fired.clone();
        hover.schedule(move || flag.set(true));
        assert!(
            pump_until(|| fired.get()),
            "the hover timer must fire after its delay"
        );
        assert!(
            hover.source.borrow().is_none(),
            "the fired timer must clear its stored SourceId"
        );
        // Cancelling after firing must be a harmless no-op.
        hover.cancel();
        hover.cancel();
    }

    #[gtk::test]
    fn dnd_hover_target_adds_and_clears_hover_class_immediately() {
        let _gtk = crate::gtk_test_lock::lock();
        let button = Button::new();
        button.add_css_class("tupai-launch-icon");
        let target = DndHoverTarget::new(button.clone());

        target.enter(|| {});
        assert!(button.has_css_class(DND_HOVER_CLASS));
        target.leave();
        assert!(!button.has_css_class(DND_HOVER_CLASS));
        assert!(!button.has_css_class("tupai-taskbar-focused"));
    }

    #[gtk::test]
    fn dnd_hover_fire_adds_focus_class_then_leave_restores_clean_state() {
        let _gtk = crate::gtk_test_lock::lock();
        let button = Button::new();
        button.add_css_class("tupai-launch-icon");
        let target = DndHoverTarget::new(button.clone());
        let fired = Rc::new(Cell::new(false));
        let flag = fired.clone();
        target.enter(move || flag.set(true));
        assert!(button.has_css_class(DND_HOVER_CLASS));
        assert!(pump_until(|| fired.get()));
        assert!(button.has_css_class("tupai-taskbar-focused"));
        target.leave();
        assert!(!button.has_css_class(DND_HOVER_CLASS));
        assert!(!button.has_css_class("tupai-taskbar-focused"));

        // A button that was already focused keeps its focus class on leave.
        let focused = Button::new();
        focused.add_css_class("tupai-launch-icon");
        focused.add_css_class("tupai-taskbar-focused");
        let target = DndHoverTarget::new(focused.clone());
        let fired = Rc::new(Cell::new(false));
        let flag = fired.clone();
        target.enter(move || flag.set(true));
        assert!(pump_until(|| fired.get()));
        target.leave();
        assert!(!focused.has_css_class(DND_HOVER_CLASS));
        assert!(focused.has_css_class("tupai-taskbar-focused"));
    }

    #[gtk::test]
    fn dnd_hover_timer_cancel_prevents_firing() {
        let _gtk = crate::gtk_test_lock::lock();
        let hover = DndHoverTimer::new();
        let fired = Rc::new(Cell::new(false));
        let flag = fired.clone();
        hover.schedule(move || flag.set(true));
        hover.cancel();
        assert!(hover.source.borrow().is_none());
        let context = gtk::glib::MainContext::default();
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(DND_HOVER_MS + 150);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            !fired.get(),
            "a cancelled hover timer must never invoke its callback"
        );
    }

    #[gtk::test]
    fn keyboard_layout_pill_is_hidden_for_single_layout_and_shown_for_multiple() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);

        assert!(!panel.layout_button.is_visible());

        panel.set_keyboard_layout(0, 1, "us", "English (US)");
        assert!(!panel.layout_button.is_visible());

        panel.set_keyboard_layout(1, 2, "de", "German");
        assert!(panel.layout_button.is_visible());
        assert_eq!(panel.layout_label.label().as_str(), "DE");
        assert_eq!(
            panel.layout_button.tooltip_text().as_deref(),
            Some("Keyboard layout: German (click or press Super+Space to switch)")
        );

        panel.set_keyboard_layout(0, 1, "us", "English (US)");
        assert!(!panel.layout_button.is_visible());
        clock.stop();
    }

    fn run_window(id: u32, title: &str, workspace: usize) -> crate::taskbar::RunningWindow {
        crate::taskbar::RunningWindow {
            id,
            app_id: "foot".into(),
            title: title.into(),
            workspace,
            focused: false,
            minimized: false,
            visible: true,
            geometry: delima_ipc::WindowGeometry {
                x: 0,
                y: 0,
                width: 500,
                height: 500,
            },
            parent_id: None,
            skip_taskbar: false,
        }
    }

    fn taskbar_slot_button(panel: &BottomPanel, index: i32) -> Button {
        let slot = panel
            .launcher
            .first_child()
            .and_then(|mut child| {
                if index == 0 {
                    Some(child)
                } else {
                    for _ in 0..index {
                        child = child.next_sibling()?;
                    }
                    Some(child)
                }
            })
            .expect("taskbar slot");
        slot.first_child()
            .and_then(|child| child.downcast::<Button>().ok())
            .expect("taskbar slot button")
    }

    fn find_label_with_class(widget: &gtk::Widget, class: &str) -> Option<Label> {
        if let Ok(label) = widget.clone().downcast::<Label>()
            && label.has_css_class(class)
        {
            return Some(label);
        }
        let children = widget.observe_children();
        for index in 0..children.n_items() {
            if let Some(child) = children.item(index)
                && let Ok(child) = child.downcast::<gtk::Widget>()
                && let Some(found) = find_label_with_class(&child, class)
            {
                return Some(found);
            }
        }
        None
    }

    #[gtk::test]
    fn preview_timer_rapid_schedule_cancel_and_fire_stays_safe() {
        let _gtk = crate::gtk_test_lock::lock();
        let timer = PreviewTimer::new();
        let fired = Rc::new(Cell::new(0_u32));
        for _ in 0..8 {
            let count = fired.clone();
            timer.schedule(40, move || count.set(count.get() + 1));
            timer.cancel();
            timer.cancel();
        }
        assert!(!timer.is_pending());
        // A replacement timer must supersede an older one without stale fires.
        let count = fired.clone();
        timer.schedule(20, move || count.set(count.get() + 1));
        let count = fired.clone();
        timer.schedule(20, move || count.set(count.get() + 1));
        assert!(pump_until(|| fired.get() == 1));
        assert!(!timer.is_pending());
        timer.cancel();
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(80);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(fired.get(), 1, "stale timers must never invoke callbacks");
    }

    fn test_texture(width: u32, height: u32) -> gtk::gdk::Texture {
        let stride = width as usize * 4;
        let bytes = gtk::glib::Bytes::from_owned(vec![0x80; stride * height as usize]);
        gtk::gdk::MemoryTexture::new(
            width as i32,
            height as i32,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            stride,
        )
        .upcast()
    }

    fn preview_item(id: u32) -> WindowPreviewItem {
        WindowPreviewItem {
            id,
            title: format!("Window {id}"),
            workspace: 1,
            workspace_tag: "WS 1".into(),
            focused: false,
            minimized: false,
            visible: true,
            state_label: None,
        }
    }

    fn find_widget_with_class(widget: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
        if widget.has_css_class(class) {
            return Some(widget.clone());
        }
        let children = widget.observe_children();
        for index in 0..children.n_items() {
            if let Some(child) = children.item(index)
                && let Ok(child) = child.downcast::<gtk::Widget>()
                && let Some(found) = find_widget_with_class(&child, class)
            {
                return Some(found);
            }
        }
        None
    }

    #[gtk::test]
    fn preview_thumbnail_is_compact_and_bounded_for_large_textures() {
        let _gtk = crate::gtk_test_lock::lock();
        let texture = test_texture(420, 260);
        let provider: Option<ThumbnailProvider> = Some(Rc::new(move |_| Some(texture.clone())));
        let on_activate: Rc<dyn Fn(&TaskbarAction)> = Rc::new(|_| {});
        let preview = WindowPreview::new();
        let row = window_preview_row(&preview_item(1), "foot", &provider, &on_activate, &preview);
        let thumb = find_widget_with_class(row.upcast_ref(), "tupai-window-preview-thumb")
            .expect("thumbnail overlay");
        assert_eq!(thumb.size_request().0, PREVIEW_THUMB_WIDTH);
        assert_eq!(thumb.size_request().1, PREVIEW_THUMB_HEIGHT);
        let (_, _, min_h, nat_h) = row.measure(Orientation::Vertical, -1);
        assert!(
            nat_h <= PREVIEW_THUMB_HEIGHT + 14,
            "raw 420x260 texture inflated preview row to {nat_h}px (min {min_h}px)"
        );
    }

    #[gtk::test]
    fn preview_rows_scroll_when_many_windows_are_present() {
        let _gtk = crate::gtk_test_lock::lock();
        let windows: Vec<_> = (1..=10)
            .map(|id| run_window(id, &format!("Window {id}"), 1))
            .collect();
        let entry = TaskbarEntry {
            app_id: "foot".into(),
            name: "Foot".into(),
            icon: "foot".into(),
            pinned: false,
            windows,
        };
        let anchor = Button::new();
        let on_activate: Rc<dyn Fn(&TaskbarAction)> = Rc::new(|_| {});
        let thumbnails: PreviewThumbnails = Rc::new(RefCell::new(Some(Rc::new(|_| None))));
        let popup = build_window_preview_popup(
            &anchor,
            &entry,
            "foot",
            &on_activate,
            &thumbnails,
            &WindowPreview::new(),
        );
        let popover = popup.popover;
        let sheet = popover
            .child()
            .and_then(|child| child.downcast::<GtkBox>().ok())
            .expect("preview sheet");
        let scroller = find_widget_with_class(sheet.upcast_ref(), "tupai-window-preview-scroller")
            .and_then(|widget| widget.downcast::<ScrolledWindow>().ok())
            .expect("preview scroller");
        assert_eq!(
            scroller.hscrollbar_policy(),
            gtk::PolicyType::Never,
            "preview rows never scroll horizontally"
        );
        assert_eq!(scroller.vscrollbar_policy(), gtk::PolicyType::Automatic);
        assert!(scroller.propagates_natural_height());
        assert_eq!(scroller.max_content_height(), PREVIEW_MAX_CONTENT_HEIGHT);
        assert!(!scroller.is_kinetic_scrolling());
        assert_eq!(sheet.size_request().0, PREVIEW_SHEET_WIDTH);

        let (_, nat_w, _, nat_h) = sheet.measure(Orientation::Vertical, PREVIEW_SHEET_WIDTH);
        assert!(
            nat_h <= PREVIEW_MAX_CONTENT_HEIGHT + 48,
            "10 preview rows measured {nat_h}px tall instead of capping at {}px",
            PREVIEW_MAX_CONTENT_HEIGHT
        );
        let (_, sheet_w, _, _) = sheet.measure(Orientation::Horizontal, -1);
        assert!(
            (PREVIEW_SHEET_WIDTH..=PREVIEW_SHEET_WIDTH + 32).contains(&sheet_w),
            "preview sheet natural width {nat_w}/{sheet_w} escaped compact range"
        );
    }

    #[gtk::test]
    fn window_list_rows_expose_focus_minimize_and_close_controls() {
        let _gtk = crate::gtk_test_lock::lock();
        let mut focused = run_window(1, "First", 1);
        focused.focused = true;
        let mut minimized = run_window(2, "Second", 2);
        minimized.minimized = true;
        minimized.visible = false;
        let entry = TaskbarEntry {
            app_id: "foot".into(),
            name: "Foot".into(),
            icon: "foot".into(),
            pinned: false,
            windows: vec![focused, minimized],
        };
        let actions: Rc<RefCell<Vec<TaskbarAction>>> = Rc::new(RefCell::new(Vec::new()));
        let log = actions.clone();
        let on_activate: Rc<dyn Fn(&TaskbarAction)> =
            Rc::new(move |action| log.borrow_mut().push(action.clone()));
        let anchor = Button::new();
        let thumbnails: PreviewThumbnails = Rc::new(RefCell::new(None));
        let preview = WindowPreview::new();
        let popup = build_window_preview_popup(
            &anchor,
            &entry,
            "foot",
            &on_activate,
            &thumbnails,
            &preview,
        );
        let rows = descendant_buttons(&popup.rows.clone().upcast());
        // Each row contributes an open button, a minimize/restore button and a
        // close button.
        assert_eq!(rows.len(), 6);
        let opens: Vec<&Button> = rows
            .iter()
            .filter(|b| b.has_css_class("tupai-window-preview-open"))
            .collect();
        let toggles: Vec<&Button> = rows
            .iter()
            .filter(|b| b.has_css_class("tupai-window-preview-minimize"))
            .collect();
        let closes: Vec<&Button> = rows
            .iter()
            .filter(|b| b.has_css_class("tupai-window-preview-close"))
            .collect();
        assert_eq!((opens.len(), toggles.len(), closes.len()), (2, 2, 2));

        // Focus the second window from its row.
        opens[1].emit_by_name::<()>("clicked", &[]);
        // Minimize the focused first window from its row.
        toggles[0].emit_by_name::<()>("clicked", &[]);
        // Restore the minimized second window from its row.
        toggles[1].emit_by_name::<()>("clicked", &[]);
        // Close the first window from its row.
        closes[0].emit_by_name::<()>("clicked", &[]);
        assert_eq!(
            actions.borrow().as_slice(),
            &[
                TaskbarAction::Focus(2),
                TaskbarAction::Minimize(1),
                TaskbarAction::Focus(2),
                TaskbarAction::CloseWindow(1),
            ]
        );
        assert_eq!(
            toggles[1].tooltip_text().as_deref(),
            Some("Restore"),
            "a minimized row offers restore"
        );
        assert_eq!(toggles[0].tooltip_text().as_deref(), Some("Minimize"));
        popup.popover.unparent();
    }

    #[gtk::test]
    fn slot_menu_lists_each_window_for_multi_window_groups() {
        let _gtk = crate::gtk_test_lock::lock();
        let mut focused = run_window(1, "First", 1);
        focused.focused = true;
        let entry = TaskbarEntry {
            app_id: "foot".into(),
            name: "Foot".into(),
            icon: "foot".into(),
            pinned: false,
            windows: vec![focused, run_window(2, "Second", 2)],
        };
        let app = app("foot");
        let taskbar = Rc::new(RefCell::new(crate::taskbar::Taskbar::new(vec![app.clone()])));
        let pins = PinState::new(vec![app.clone()]);
        let apps = vec![app.clone()];
        let actions: Rc<RefCell<Vec<TaskbarAction>>> = Rc::new(RefCell::new(Vec::new()));
        let log = actions.clone();
        let on_activate: Rc<dyn Fn(&TaskbarAction)> =
            Rc::new(move |action| log.borrow_mut().push(action.clone()));
        let anchor: gtk::Widget = Button::new().upcast();
        let (popover, content) = build_slot_menu(
            &anchor,
            &entry,
            &taskbar,
            &on_activate,
            &pins,
            &apps,
            Some(&app),
        );
        let buttons = descendant_buttons(&content.clone().upcast());
        let window_rows: Vec<&Button> = buttons
            .iter()
            .filter(|b| b.has_css_class("tupai-window-list-item"))
            .collect();
        assert_eq!(window_rows.len(), 2, "one menu row per window");
        assert!(window_rows[0].has_css_class("tupai-window-list-focused"));
        assert!(!window_rows[1].has_css_class("tupai-window-list-focused"));

        window_rows[1].emit_by_name::<()>("clicked", &[]);
        assert_eq!(actions.borrow().as_slice(), &[TaskbarAction::Focus(2)]);
        // The single-window menu keeps its classic activate row.
        let single = TaskbarEntry {
            app_id: "foot".into(),
            name: "Foot".into(),
            icon: "foot".into(),
            pinned: false,
            windows: vec![run_window(3, "Only", 1)],
        };
        let (popover_single, content_single) = build_slot_menu(
            &anchor,
            &single,
            &taskbar,
            &on_activate,
            &pins,
            &apps,
            Some(&app),
        );
        let single_buttons = descendant_buttons(&content_single.clone().upcast());
        assert!(
            single_buttons
                .iter()
                .all(|b| !b.has_css_class("tupai-window-list-item")),
            "single-window menus keep the direct activate row"
        );
        popover.unparent();
        popover_single.unparent();
    }

    #[gtk::test]
    fn multi_window_click_toggles_the_window_list_and_pins_it() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let window = gtk::Window::new();
        window.set_child(Some(panel.widget()));
        window.present();
        let pins = PinState::new(vec![app("foot")]);
        panel.set_pins(pins.clone(), vec![app("foot")]);
        panel.set_taskbar(&pins.pinned(), |_| {});
        panel.set_windows(vec![
            run_window(1, "First", 1),
            run_window(2, "Second", 2),
        ]);
        assert!(pump_until(|| panel.widget().is_mapped()));
        let button = taskbar_slot_button(&panel, 0);
        button.emit_by_name::<()>("clicked", &[]);
        let preview = panel.preview.clone();
        assert_eq!(
            preview.active_app().as_deref(),
            Some("foot"),
            "first click opens the window list"
        );
        assert!(preview.is_pinned(), "click-opened list stays pinned");
        assert!(!preview.has_pending_timers());

        // Hover leave must not schedule a close for a click-pinned list.
        preview.hover_leave("foot");
        assert!(!preview.has_pending_timers());

        // Clicking the same slot again toggles it off.
        button.emit_by_name::<()>("clicked", &[]);
        assert_eq!(preview.active_app(), None);
        assert!(!preview.is_pinned());

        // A third click opens it again immediately (toggle memory cleared).
        button.emit_by_name::<()>("clicked", &[]);
        assert_eq!(preview.active_app().as_deref(), Some("foot"));
        panel.dismiss_window_preview();
        assert_eq!(preview.active_app(), None);
        window.destroy();
        clock.stop();
    }

    #[gtk::test]
    fn multi_window_slot_click_never_minimizes_or_focuses_a_guess() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let window = gtk::Window::new();
        window.set_child(Some(panel.widget()));
        window.present();
        let actions: Rc<RefCell<Vec<TaskbarAction>>> = Rc::new(RefCell::new(Vec::new()));
        let log = actions.clone();
        let pins = PinState::new(vec![app("foot")]);
        panel.set_pins(pins.clone(), vec![app("foot")]);
        panel.set_taskbar(&pins.pinned(), move |action| log.borrow_mut().push(action.clone()));
        let mut focused = run_window(1, "First", 1);
        focused.focused = true;
        panel.set_windows(vec![focused, run_window(2, "Second", 2)]);
        assert!(pump_until(|| panel.widget().is_mapped()));
        let button = taskbar_slot_button(&panel, 0);
        button.emit_by_name::<()>("clicked", &[]);
        assert!(
            actions.borrow().is_empty(),
            "a multi-window slot click opens the list instead of minimizing"
        );
        assert_eq!(panel.preview.active_app().as_deref(), Some("foot"));
        panel.dismiss_window_preview();
        window.destroy();
        clock.stop();
    }

    #[gtk::test]
    fn single_window_slot_click_still_minimizes_and_closes_preview() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let window = gtk::Window::new();
        window.set_child(Some(panel.widget()));
        window.present();
        let actions: Rc<RefCell<Vec<TaskbarAction>>> = Rc::new(RefCell::new(Vec::new()));
        let log = actions.clone();
        let pins = PinState::new(vec![app("foot")]);
        panel.set_pins(pins.clone(), vec![app("foot")]);
        panel.set_taskbar(&pins.pinned(), move |action| log.borrow_mut().push(action.clone()));
        let mut focused = run_window(1, "Only", 1);
        focused.focused = true;
        panel.set_windows(vec![focused]);
        assert!(pump_until(|| panel.widget().is_mapped()));
        let button = taskbar_slot_button(&panel, 0);
        button.emit_by_name::<()>("clicked", &[]);
        assert_eq!(actions.borrow().as_slice(), &[TaskbarAction::Minimize(1)]);
        assert_eq!(panel.preview.active_app(), None);
        window.destroy();
        clock.stop();
    }

    #[gtk::test]
    fn multi_window_list_closes_when_the_group_shrinks_or_changes() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let window = gtk::Window::new();
        window.set_child(Some(panel.widget()));
        window.present();
        let pins = PinState::new(vec![app("foot")]);
        panel.set_pins(pins.clone(), vec![app("foot")]);
        panel.set_taskbar(&pins.pinned(), |_| {});
        panel.set_windows(vec![
            run_window(1, "First", 1),
            run_window(2, "Second", 2),
        ]);
        assert!(pump_until(|| panel.widget().is_mapped()));
        let button = taskbar_slot_button(&panel, 0);
        button.emit_by_name::<()>("clicked", &[]);
        assert_eq!(panel.preview.active_app().as_deref(), Some("foot"));

        // A focus change inside the group updates rows in place; the list
        // stays open and the new state is reflected.
        let mut focused = run_window(1, "First", 1);
        focused.focused = true;
        panel.set_windows(vec![focused, run_window(2, "Second", 2)]);
        assert_eq!(panel.preview.active_app().as_deref(), Some("foot"));
        let items = panel.preview.inner.borrow().active.as_ref().unwrap().preview_items.clone();
        assert_eq!(items.len(), 2);
        assert!(items[0].focused);
        assert!(!items[1].focused);

        // Closing one window leaves a single-window slot: the list must close.
        panel.set_windows(vec![run_window(1, "First", 1)]);
        assert_eq!(panel.preview.active_app(), None);
        window.destroy();
        clock.stop();
    }

    #[gtk::test]
    fn multi_window_list_pins_hover_opened_list_and_switches_slots_cleanly() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let window = gtk::Window::new();
        window.set_child(Some(panel.widget()));
        window.present();
        let pins = PinState::new(vec![app("foot"), app("other")]);
        panel.set_pins(pins.clone(), pins.pinned());
        panel.set_taskbar(&pins.pinned(), |_| {});
        let mut other = run_window(3, "Other 1", 1);
        other.app_id = "other".into();
        let mut other2 = run_window(4, "Other 2", 1);
        other2.app_id = "other".into();
        panel.set_windows(vec![
            run_window(1, "First", 1),
            run_window(2, "Second", 2),
            other,
            other2,
        ]);
        assert!(pump_until(|| panel.widget().is_mapped()));
        let preview = panel.preview.clone();
        let foot_button = taskbar_slot_button(&panel, 0);
        let other_button = taskbar_slot_button(&panel, 1);
        let foot_entry = panel.taskbar.borrow().entries()[0].clone();
        let _other_entry = panel.taskbar.borrow().entries()[1].clone();
        let on_activate = panel.on_activate.borrow().clone().expect("callback");
        let thumbs = panel.thumbnails.clone();

        // Hover-open then click: the list becomes pinned instead of closing.
        preview.hover_enter(
            &foot_entry.app_id,
            &foot_button,
            &foot_entry,
            &on_activate,
            &foot_entry.icon,
            &thumbs,
        );
        assert!(pump_until(|| preview.active_app().is_some()));
        assert!(!preview.is_pinned());
        foot_button.emit_by_name::<()>("clicked", &[]);
        assert_eq!(preview.active_app().as_deref(), Some("foot"));
        assert!(preview.is_pinned(), "clicking a hover-opened list pins it");

        // Clicking the other slot switches the list without lingering state.
        other_button.emit_by_name::<()>("clicked", &[]);
        assert_eq!(preview.active_app().as_deref(), Some("other"));
        assert!(preview.is_pinned());

        // Hover must not replace a click-pinned list.
        preview.hover_enter(
            &foot_entry.app_id,
            &foot_button,
            &foot_entry,
            &on_activate,
            &foot_entry.icon,
            &thumbs,
        );
        assert_eq!(
            preview.active_app().as_deref(),
            Some("other"),
            "hover must not replace a click-pinned list"
        );
        panel.dismiss_window_preview();
        window.destroy();
        clock.stop();
    }

    #[gtk::test]
    fn preview_hover_rapid_enter_leave_unmap_never_panics_or_leaks_timers() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let pins = PinState::new(vec![app("foot")]);
        panel.set_pins(pins.clone(), vec![app("foot")]);
        panel.set_taskbar(&pins.pinned(), |_| {});
        panel.set_windows(vec![run_window(1, "First", 1), run_window(2, "Second", 2)]);
        let entry = panel.taskbar.borrow().entries()[0].clone();
        let button = taskbar_slot_button(&panel, 0);
        let on_activate = panel.on_activate.borrow().clone().expect("callback");
        let preview = panel.preview.clone();
        let thumbs = panel.thumbnails.clone();

        for _ in 0..4 {
            preview.hover_enter(
                &entry.app_id,
                &button,
                &entry,
                &on_activate,
                &entry.icon,
                &thumbs,
            );
            assert!(preview.has_pending_timers());
            preview.hover_leave(&entry.app_id);
        }
        assert!(
            !preview.has_pending_timers(),
            "leaving must cancel the pending open timer"
        );

        // A rerender while a hover timer is pending cancels it and never
        // touches a destroyed anchor later.
        preview.hover_enter(
            &entry.app_id,
            &button,
            &entry,
            &on_activate,
            &entry.icon,
            &thumbs,
        );
        panel.set_windows(vec![run_window(1, "Only", 1)]);
        assert!(!preview.has_pending_timers());
        assert_eq!(preview.active_app(), None);

        // Restore multiple windows, schedule again, then tear down via the
        // same cleanup path an unmap/destroy uses.
        panel.set_windows(vec![run_window(1, "First", 1), run_window(2, "Second", 2)]);
        let entry = panel.taskbar.borrow().entries()[0].clone();
        let button = taskbar_slot_button(&panel, 0);
        preview.hover_enter(
            &entry.app_id,
            &button,
            &entry,
            &on_activate,
            &entry.icon,
            &thumbs,
        );
        panel.dismiss_window_preview();
        preview.button_destroyed(&entry.app_id, &button);
        preview.hover_leave(&entry.app_id);
        preview.popup_leave(&entry.app_id);
        assert!(!preview.has_pending_timers());
        assert_eq!(preview.active_app(), None);

        // Let the clock advance past both delays: no stale callback may fire.
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(WINDOW_PREVIEW_HOVER_MS + WINDOW_PREVIEW_HIDE_MS);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(preview.active_app(), None);
        assert!(!preview.has_pending_timers());
        clock.stop();
    }

    #[gtk::test]
    fn preview_popover_keeps_autohide_off_and_stays_stable_across_snapshots() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let window = gtk::Window::new();
        window.set_child(Some(panel.widget()));
        window.present();
        let pins = PinState::new(vec![app("foot")]);
        panel.set_pins(pins.clone(), vec![app("foot")]);
        panel.set_taskbar(&pins.pinned(), |_| {});
        let windows = vec![run_window(1, "First", 1), run_window(2, "Second", 2)];
        panel.set_windows(windows.clone());
        assert!(pump_until(|| panel.widget().is_mapped()));
        let entry = panel.taskbar.borrow().entries()[0].clone();
        let button = taskbar_slot_button(&panel, 0);
        let on_activate = panel.on_activate.borrow().clone().expect("callback");
        let preview = panel.preview.clone();
        let thumbs = panel.thumbnails.clone();
        preview.hover_enter(
            &entry.app_id,
            &button,
            &entry,
            &on_activate,
            &entry.icon,
            &thumbs,
        );
        assert!(
            pump_until(|| preview.active_app().is_some()),
            "hover preview must open"
        );
        let popover = preview
            .inner
            .borrow()
            .active
            .as_ref()
            .expect("active preview")
            .popover
            .clone();
        assert!(!popover.is_autohide(), "preview controls dismissal itself");

        // A synthetic leave followed by entering the popup must keep the
        // preview alive instead of dismissing it.
        preview.hover_leave(&entry.app_id);
        preview.popup_enter(&entry.app_id);
        assert_eq!(preview.active_app().as_deref(), Some("foot"));
        assert!(!preview.has_pending_timers());

        // Unchanged snapshots keep the mapped popover; changed rows update in
        // place without touching the popover or rows container.
        panel.set_windows(windows);
        {
            let inner = preview.inner.borrow();
            let active = inner.active.as_ref().expect("active preview");
            assert!(
                popover == active.popover,
                "unchanged snapshot remapped popup"
            );
            assert!(active.rows.observe_children().n_items() == 2);
        }
        let rows_before = preview
            .inner
            .borrow()
            .active
            .as_ref()
            .expect("active preview")
            .rows
            .clone();
        let mut renamed = vec![run_window(1, "Renamed", 1), run_window(2, "Second", 2)];
        renamed[0].focused = true;
        panel.set_windows(renamed);
        {
            let inner = preview.inner.borrow();
            let active = inner.active.as_ref().expect("active preview");
            assert!(popover == active.popover, "row update remapped the popup");
            assert!(active.rows == rows_before, "rows container was recreated");
        }
        assert_eq!(preview.active_app().as_deref(), Some("foot"));
        panel.dismiss_window_preview();
        window.destroy();
        clock.stop();
    }

    #[gtk::test]
    fn multi_window_slot_shows_badge_and_suppresses_plain_tooltip() {
        let _gtk = crate::gtk_test_lock::lock();
        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let pins = PinState::new(vec![app("foot")]);
        panel.set_pins(pins.clone(), vec![app("foot")]);
        panel.set_taskbar(&pins.pinned(), |_| {});
        panel.set_windows(vec![run_window(1, "First", 1), run_window(2, "Second", 2)]);

        let button = taskbar_slot_button(&panel, 0);
        assert_eq!(button.tooltip_text(), None);
        let child: gtk::Widget = button.child().expect("button child");
        assert!(child.is::<gtk::Overlay>(), "multi-window cue is an overlay");
        let badge =
            find_label_with_class(&child, "tupai-multi-window-badge").expect("multi-window badge");
        assert_eq!(badge.label().as_str(), "2");

        panel.set_windows(vec![run_window(1, "Only", 1)]);
        let button = taskbar_slot_button(&panel, 0);
        assert!(button.tooltip_text().is_some());
        let child: gtk::Widget = button.child().expect("button child");
        assert!(find_label_with_class(&child, "tupai-multi-window-badge").is_none());
        clock.stop();
    }

    #[gtk::test]
    fn notification_badge_never_shifts_panel_neighbors_at_any_size() {
        let _gtk = crate::gtk_test_lock::lock();
        assert_eq!(
            notification_trigger_label(100),
            "Side Panel, 100 unread notifications"
        );
        assert_eq!(unread_notifications_text(100), "100 unread notifications");

        let clock = Clock::new();
        let panel = BottomPanel::new(&clock);
        let pins = PinState::new(vec![app("foot")]);
        panel.set_pins(pins.clone(), vec![app("foot")]);
        panel.set_taskbar(&pins.pinned(), |_| {});
        let window = gtk::Window::new();
        window.set_default_size(900, 80);
        window.set_child(Some(panel.widget()));
        window.present();
        let context = gtk::glib::MainContext::default();
        let pump = || {
            for _ in 0..4 {
                while context.pending() {
                    let _ = context.iteration(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        pump();

        let root: gtk::Widget = panel.widget().clone().upcast();
        for size in PanelSize::ALL {
            panel.set_size(size);
            pump();
            let mut baseline: Option<(
                (i32, i32, i32, i32),
                (f32, f32, f32, f32),
                (f32, f32, f32, f32),
            )> = None;
            for count in [0usize, 1, 9, 10, 99, 100, 0] {
                panel.set_badge(count);
                pump();
                assert_eq!(panel.badge.is_visible(), count > 0, "count={count}");
                let expected = if count > 99 {
                    "99+".to_string()
                } else {
                    count.to_string()
                };
                assert_eq!(
                    panel.badge.label().as_str(),
                    expected.as_str(),
                    "count={count} size={size:?}"
                );
                assert!(!panel.badge.can_target(), "count={count}");
                if count == 100 {
                    assert!(
                        panel
                            .sidepanel_button
                            .tooltip_text()
                            .is_some_and(|tip| tip.contains("100")),
                        "accessible trigger label must keep the real count"
                    );
                }
                let measure = root.measure(gtk::Orientation::Horizontal, -1);
                let workspace = panel
                    .workspace
                    .compute_bounds(&root)
                    .expect("workspace bounds");
                let sidepanel = panel
                    .sidepanel_button
                    .compute_bounds(&root)
                    .expect("sidepanel bounds");
                let snapshot = (
                    measure,
                    (
                        workspace.x(),
                        workspace.y(),
                        workspace.width(),
                        workspace.height(),
                    ),
                    (
                        sidepanel.x(),
                        sidepanel.y(),
                        sidepanel.width(),
                        sidepanel.height(),
                    ),
                );
                if let Some(base) = baseline {
                    assert_eq!(
                        snapshot, base,
                        "neighbor geometry moved at size={size:?} count={count}"
                    );
                } else {
                    baseline = Some(snapshot);
                }
            }
        }
        window.destroy();
        clock.stop();
    }
}
