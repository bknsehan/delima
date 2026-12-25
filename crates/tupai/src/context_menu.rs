//! Shared interaction for Tupai context menus.
//!
//! Right-click menus are plain [`gtk::Popover`]s with a non-focusable row
//! column. [`install`] owns the common behaviour so every application gets the
//! same result:
//!
//! * the menu container receives keyboard focus, never a row;
//! * rows start neutral even when the pointer happens to land on one while the
//!   popover maps (or after GTK flips an above-pointer placement);
//! * actual pointer motion reveals normal `:hover` feedback;
//! * Up/Down/Home/End move `.tupai-menu-active`, Enter/Space activates it and
//!   Escape closes the popover.
//!
//! The CSS side lives in `style.css`: [`IDLE_CLASS`] suppresses hover/focus
//! washes on rows until the pointer really moves, while [`ACTIVE_CLASS`] always
//! paints keyboard selection. Menus that load their own CSS above Tupai's
//! priority must mirror the idle rule in their stylesheet.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::glib;
use gtk::glib::WeakRef;
use gtk::prelude::*;
use gtk::{Button, Popover, Widget};

/// CSS class marking the keyboard-active row of a context menu.
pub const ACTIVE_CLASS: &str = "tupai-menu-active";
/// CSS class marking the focusable column that holds context-menu rows.
pub const BODY_CLASS: &str = "tupai-context-menu-body";
/// CSS class shared by every context-menu row.
pub const ITEM_CLASS: &str = "tupai-context-item";
/// CSS class on the popover shell.
pub const MENU_CLASS: &str = "tupai-context-menu";
/// CSS class that suppresses pointer/focus washes until real pointer motion.
pub const IDLE_CLASS: &str = "tupai-menu-idle";

/// Controller name used to keep [`install`] idempotent.
const KEYBOARD_CONTROLLER_NAME: &str = "tupai-context-menu-keyboard";
/// Controller name for the motion listener that releases the idle state.
const MOTION_CONTROLLER_NAME: &str = "tupai-context-menu-motion";

/// Focus owner, enclosing window and anchor captured before a menu takes focus.
struct FocusState {
    window: WeakRef<gtk::Window>,
    previous: WeakRef<Widget>,
    anchor: Option<WeakRef<Widget>>,
}

thread_local! {
    /// Focus state captured before each menu presentation, keyed by the menu
    /// column's pointer so `present` and the map/show/closed handlers agree.
    static PREVIOUS_FOCUS: RefCell<HashMap<usize, FocusState>> =
        RefCell::new(HashMap::new());
    /// Popovers whose map/show/closed handlers are already connected. The
    /// entry tracks the popover weakly (so a reused address is never mistaken
    /// for a live installation) and the body it currently presents (so a
    /// rebuilt menu body is rebound instead of stacking duplicate handlers).
    static INSTALLED_POPOVERS: RefCell<HashMap<usize, InstalledPopover>> =
        RefCell::new(HashMap::new());
}

/// State for one popover that already owns Tupai's map/show/closed handlers.
struct InstalledPopover {
    popover: WeakRef<Popover>,
    body: Rc<RefCell<WeakRef<Widget>>>,
}

/// Builds the focusable column for a compact context menu.
///
/// Rows are added with [`item`]; the column itself receives focus so mapping a
/// popover never flashes a highlight on a row.
#[must_use]
pub fn body() -> gtk::Box {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    body.add_css_class(BODY_CLASS);
    body.set_focusable(true);
    body.set_can_focus(true);
    body.set_focus_on_click(false);
    body
}

/// Wraps `content` in a non-focusable context-menu row.
///
/// `focusable`, `can-focus` and `focus-on-click` are cleared so GTK can never
/// move initial focus onto a row; keyboard navigation lives on the menu column.
#[must_use]
pub fn item(content: &impl IsA<Widget>) -> Button {
    let button = Button::new();
    button.add_css_class(ITEM_CLASS);
    button.set_child(Some(content.as_ref()));
    button.set_halign(gtk::Align::Fill);
    button.set_focusable(false);
    button.set_can_focus(false);
    button.set_focus_on_click(false);
    button
}

/// Installs focus, pointer-idle and keyboard handling on `popover`/`body`.
///
/// Safe to call more than once for the same pair: the first call installs the
/// controllers and popover handlers, later calls are no-ops.
pub fn install(popover: &Popover, body: &impl IsA<Widget>) {
    let body = body.upcast_ref::<Widget>().clone();
    popover.add_css_class(MENU_CLASS);
    popover.set_default_widget(None::<&Widget>);
    body.add_css_class(BODY_CLASS);
    body.set_focusable(true);
    body.set_can_focus(true);
    body.set_focus_on_click(false);

    let popover_key = popover.as_ptr() as usize;
    let existing = INSTALLED_POPOVERS.with(|map| {
        map.borrow()
            .get(&popover_key)
            .filter(|entry| {
                entry
                    .popover
                    .upgrade()
                    .is_some_and(|installed| installed == *popover)
            })
            .map(|entry| Rc::clone(&entry.body))
    });
    if let Some(slot) = existing {
        // Same popover with a rebuilt body: keep the popover handlers but
        // point them at the new column, and give the new column controllers.
        *slot.borrow_mut() = body.downgrade();
        install_body_controllers(popover, &body);
        return;
    }

    let slot = Rc::new(RefCell::new(body.downgrade()));
    INSTALLED_POPOVERS.with(|map| {
        map.borrow_mut().insert(
            popover_key,
            InstalledPopover {
                popover: popover.downgrade(),
                body: Rc::clone(&slot),
            },
        );
    });
    install_body_controllers(popover, &body);

    let slot_map = Rc::clone(&slot);
    popover.connect_map(move |popover| {
        if let Some(body) = slot_map.borrow().upgrade() {
            begin_presentation(popover, &body);
        }
    });
    let slot_show = Rc::clone(&slot);
    popover.connect_show(move |popover| {
        if let Some(body) = slot_show.borrow().upgrade() {
            begin_presentation(popover, &body);
        }
    });
    popover.connect_closed(move |_| {
        let Some(body) = slot.borrow().upgrade() else {
            return;
        };
        let body_key = menu_key(&body);
        let previous = PREVIOUS_FOCUS.with(|map| map.borrow_mut().remove(&body_key));
        clear_menu_active(&menu_items(&body));
        body.remove_css_class(IDLE_CLASS);
        let weak_after = body.downgrade();
        // Restore once the popover's unmap has settled; grabbing focus from
        // inside `closed` is undone by the pending popdown teardown.
        glib::idle_add_local_once(move || {
            if let Some(body) = weak_after.upgrade() {
                restore_focus(&body, previous);
            }
        });
    });
    popover.connect_destroy(move |_| {
        INSTALLED_POPOVERS.with(|map| map.borrow_mut().remove(&popover_key));
    });
}

/// Installs the keyboard and motion controllers on a menu column.
fn install_body_controllers(popover: &Popover, body: &Widget) {
    if has_named_controller(body, KEYBOARD_CONTROLLER_NAME) {
        return;
    }

    let weak_popover = popover.downgrade();
    let weak_body = body.downgrade();

    // Keyboard navigation lives on the column, not on individual rows.
    let key = gtk::EventControllerKey::new();
    key.set_name(Some(KEYBOARD_CONTROLLER_NAME));
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    key.connect_key_pressed(move |_, keyval, _, _| {
        use gtk::gdk::Key;
        let Some(body) = weak_body.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let items = menu_items(&body);
        let current = items
            .iter()
            .position(|button| button.has_css_class(ACTIVE_CLASS));
        match keyval {
            Key::Down | Key::KP_Down => {
                if let Some(index) = step_menu(current, items.len(), true) {
                    set_menu_active(&items, index);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            Key::Up | Key::KP_Up => {
                if let Some(index) = step_menu(current, items.len(), false) {
                    set_menu_active(&items, index);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            Key::Home | Key::KP_Home if body.has_focus() => {
                if let Some(index) = step_menu(None, items.len(), true) {
                    set_menu_active(&items, index);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            Key::End | Key::KP_End if body.has_focus() => {
                if let Some(index) = step_menu(None, items.len(), false) {
                    set_menu_active(&items, index);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            Key::Return | Key::KP_Enter => {
                if let Some(button) = current.and_then(|index| items.get(index)) {
                    button.emit_clicked();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            Key::space if body.has_focus() => {
                if let Some(button) = current.and_then(|index| items.get(index)) {
                    button.emit_clicked();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            Key::Escape => {
                if let Some(popover) = weak_popover.upgrade() {
                    popover.popdown();
                }
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    });
    body.add_controller(key);

    // Real pointer motion ends the neutral start; the initial synthetic enter
    // GTK synthesizes while mapping the popover does not.
    let weak_body_motion = body.downgrade();
    let motion = gtk::EventControllerMotion::new();
    motion.set_name(Some(MOTION_CONTROLLER_NAME));
    motion.connect_motion(move |_, _, _| {
        if let Some(body) = weak_body_motion.upgrade() {
            body.remove_css_class(IDLE_CLASS);
        }
    });
    body.add_controller(motion);

    // A body destroyed while its menu is open must not leave its focus record
    // behind in the thread-local table.
    let body_key = menu_key(body);
    body.connect_destroy(move |_| {
        PREVIOUS_FOCUS.with(|map| map.borrow_mut().remove(&body_key));
    });
}

/// Presents a menu and pins initial focus on its body.
///
/// `popup()` may map asynchronously; the idle callback settles focus once the
/// body is on screen, matching the map/show handlers installed by [`install`].
pub fn present(popover: &Popover, body: &impl IsA<Widget>) {
    let body = body.upcast_ref::<Widget>().clone();
    remember_focus(popover, &body);
    popover.popup();
    focus_menu_body(&body);
    glib::idle_add_local_once(move || {
        if body.is_mapped() {
            focus_menu_body(&body);
        }
    });
}

/// Resets a menu to its neutral, body-focused state.
fn begin_presentation(popover: &Popover, body: &Widget) {
    body.add_css_class(IDLE_CLASS);
    clear_menu_active(&menu_items(body));
    remember_focus(popover, body);
    focus_menu_body(body);
}

/// Pointer identity for `body`, used as the previous-focus table key.
fn menu_key(body: &Widget) -> usize {
    body.as_ptr() as usize
}

/// Records the window's focus owner before the menu takes focus.
fn remember_focus(popover: &Popover, body: &Widget) {
    let key = menu_key(body);
    if PREVIOUS_FOCUS.with(|map| map.borrow().contains_key(&key)) {
        return;
    }
    let window = enclosing_window(popover)
        .or_else(|| enclosing_window(body))
        .or_else(|| {
            body.root()
                .and_then(|root| root.downcast::<gtk::Window>().ok())
        });
    let Some(window) = window else {
        return;
    };
    let Some(focus) = GtkWindowExt::focus(&window) else {
        return;
    };
    if focus == *body || focus.is_ancestor(body) {
        return;
    }
    let anchor = popover.parent().map(|parent| parent.downgrade());
    PREVIOUS_FOCUS.with(|map| {
        map.borrow_mut().insert(
            key,
            FocusState {
                window: window.downgrade(),
                previous: focus.downgrade(),
                anchor,
            },
        );
    });
}

/// Walks the parent chain to the toplevel window, even before the popover maps.
fn enclosing_window(widget: &impl IsA<Widget>) -> Option<gtk::Window> {
    let mut current = widget.upcast_ref::<Widget>().parent();
    while let Some(parent) = current {
        if let Ok(window) = parent.clone().downcast::<gtk::Window>() {
            return Some(window);
        }
        current = parent.parent();
    }
    None
}

/// Returns focus to the widget that owned it before the menu opened, unless
/// an action moved focus elsewhere (for example into a dialog).
fn restore_focus(body: &Widget, previous: Option<FocusState>) {
    let Some(previous) = previous else {
        return;
    };
    let Some(window) = previous.window.upgrade() else {
        return;
    };
    let anchor = previous
        .anchor
        .and_then(|anchor| anchor.upgrade());
    let Some(previous) = previous.previous.upgrade() else {
        return;
    };
    let current = GtkWindowExt::focus(&window);
    let focus_fell_back = current.as_ref().is_none_or(|focus| {
        focus == body
            || focus.is_ancestor(body)
            || anchor
                .as_ref()
                .is_some_and(|anchor| focus == anchor || focus.is_ancestor(anchor))
    });
    if focus_fell_back
        && let Some(target) = focusable_target(previous)
    {
        target.grab_focus();
    }
}

/// Finds the widget that can take focus, starting at `widget` and walking up
/// through ancestors such as an entry's internal text widget.
fn focusable_target(widget: Widget) -> Option<Widget> {
    let mut current = Some(widget);
    while let Some(candidate) = current {
        if candidate.is_visible()
            && candidate.is_mapped()
            && candidate.is_sensitive()
            && candidate.can_focus()
        {
            return Some(candidate);
        }
        current = candidate.parent();
    }
    None
}

/// Focuses the menu column unless it hosts its own focusable control (a
/// search entry inside a picker menu); that control keeps initial focus.
fn focus_menu_body(body: &Widget) {
    if !has_focusable_descendant(body) {
        body.grab_focus();
    }
}

/// Whether any visible non-row descendant can take keyboard focus.
///
/// Row internals are skipped: labels inside a menu row report focusable in
/// GTK even though the row button itself is deliberately non-focusable.
fn has_focusable_descendant(widget: &Widget) -> bool {
    let mut child = widget.first_child();
    while let Some(next) = child {
        if !next.has_css_class(ITEM_CLASS) && !next.is::<gtk::Separator>() {
            if next.is_visible() && next.is_sensitive() && next.can_focus() {
                return true;
            }
            if has_focusable_descendant(&next) {
                return true;
            }
        }
        child = next.next_sibling();
    }
    false
}

/// Whether `body` already carries a controller with `name`.
fn has_named_controller(body: &Widget, name: &str) -> bool {
    let controllers = body.observe_controllers();
    for index in 0..controllers.n_items() {
        if let Some(controller) = controllers.item(index)
            && let Ok(controller) = controller.downcast::<gtk::EventControllerKey>()
            && controller.name().as_deref() == Some(name)
        {
            return true;
        }
    }
    false
}

/// Menu rows below `root`, in display order.
fn menu_items(root: &Widget) -> Vec<Button> {
    let mut items = Vec::new();
    collect_menu_items(root, &mut items);
    items
}

fn collect_menu_items(widget: &Widget, items: &mut Vec<Button>) {
    if let Ok(button) = widget.clone().downcast::<Button>()
        && button.has_css_class(ITEM_CLASS)
        && button.is_visible()
        && button.is_sensitive()
    {
        items.push(button);
    }
    let children = widget.observe_children();
    for index in 0..children.n_items() {
        if let Some(child) = children.item(index)
            && let Ok(child) = child.downcast::<Widget>()
        {
            collect_menu_items(&child, items);
        }
    }
}

/// Steps the active row; wraps only from "nothing active" to the first/last
/// row, matching desktop menu behaviour.
#[must_use]
fn step_menu(current: Option<usize>, len: usize, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (current, forward) {
        (Some(index), true) => (index + 1).min(len - 1),
        (None, true) => 0,
        (Some(index), false) => index.saturating_sub(1),
        (None, false) => len - 1,
    })
}

fn clear_menu_active(buttons: &[Button]) {
    for button in buttons {
        button.remove_css_class(ACTIVE_CLASS);
    }
}

fn set_menu_active(buttons: &[Button], index: usize) {
    clear_menu_active(buttons);
    if let Some(button) = buttons.get(index) {
        button.add_css_class(ACTIVE_CLASS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the window's focus widget is `widget` or one of its internals
    /// (GTK entries focus an inner text widget).
    fn focus_within(window: &gtk::Window, widget: &Widget) -> bool {
        GtkWindowExt::focus(window).is_some_and(|focus| focus == *widget || focus.is_ancestor(widget))
    }

    #[test]
    fn menu_step_stops_at_the_ends() {
        assert_eq!(step_menu(None, 0, true), None);
        assert_eq!(step_menu(None, 3, true), Some(0));
        assert_eq!(step_menu(Some(0), 3, true), Some(1));
        assert_eq!(step_menu(Some(2), 3, true), Some(2));
        assert_eq!(step_menu(None, 3, false), Some(2));
        assert_eq!(step_menu(Some(2), 3, false), Some(1));
        assert_eq!(step_menu(Some(0), 3, false), Some(0));
    }

    #[gtk::test]
    fn items_and_body_keep_focus_on_the_menu_column() {
        let body = body();
        let row = item(&gtk::Label::new(Some("Open")));
        body.append(&row);
        assert!(body.is_focusable() && body.can_focus());
        assert!(row.has_css_class(ITEM_CLASS));
        assert!(!row.is_focusable());
        assert!(!row.can_focus());
        assert!(!row.gets_focus_on_click());
    }

    #[gtk::test]
    fn focusable_controls_are_detected_outside_rows() {
        let body = body();
        let row = item(&gtk::Label::new(Some("Open")));
        body.append(&row);
        assert!(
            !has_focusable_descendant(body.upcast_ref::<Widget>()),
            "menu rows and their labels must not count as focusable controls"
        );
        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        assert!(
            !has_focusable_descendant(body.upcast_ref::<Widget>()),
            "decorative separators must not steal initial focus from the menu"
        );
        let entry = gtk::Entry::new();
        body.append(&entry);
        assert!(
            has_focusable_descendant(body.upcast_ref::<Widget>()),
            "a searchable menu keeps focus on its entry"
        );
    }

    #[gtk::test]
    fn menu_opens_neutral_and_focuses_the_body() {
        let window = gtk::Window::new();
        let anchor = Button::new();
        window.set_child(Some(&anchor));
        window.present();

        let popover = Popover::new();
        popover.set_has_arrow(false);
        let body = body();
        let first = item(&gtk::Label::new(Some("First")));
        let second = item(&gtk::Label::new(Some("Second")));
        body.append(&first);
        body.append(&second);
        install(&popover, &body);
        popover.set_child(Some(&body));
        popover.set_parent(&anchor);
        present(&popover, &body);

        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !body.has_focus() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(body.has_focus(), "the menu body must own initial focus");
        assert!(
            body.has_css_class(IDLE_CLASS),
            "menus start pointer-neutral"
        );
        assert!(popover.default_widget().is_none());
        assert!(!first.is_focusable() && !first.can_focus());
        assert!(!first.has_css_class(ACTIVE_CLASS));
        assert!(!second.has_css_class(ACTIVE_CLASS));

        // Installing twice must not attach duplicate controllers.
        install(&popover, &body);
        let controllers = body.observe_controllers();
        let keyboard = (0..controllers.n_items())
            .filter_map(|index| controllers.item(index))
            .filter_map(|controller| controller.downcast::<gtk::EventControllerKey>().ok())
            .filter(|controller| controller.name().as_deref() == Some(KEYBOARD_CONTROLLER_NAME))
            .count();
        assert_eq!(keyboard, 1);
        let motion = (0..controllers.n_items())
            .filter_map(|index| controllers.item(index))
            .filter_map(|controller| controller.downcast::<gtk::EventControllerMotion>().ok())
            .filter(|controller| controller.name().as_deref() == Some(MOTION_CONTROLLER_NAME))
            .count();
        assert_eq!(motion, 1);

        popover.popdown();
        window.destroy();
    }

    /// Locates an installed controller by CSS/controller name.
    fn named_key_controller(body: &Widget) -> gtk::EventControllerKey {
        let controllers = body.observe_controllers();
        for index in 0..controllers.n_items() {
            if let Some(controller) = controllers.item(index)
                && let Ok(key) = controller.downcast::<gtk::EventControllerKey>()
                && key.name().as_deref() == Some(KEYBOARD_CONTROLLER_NAME)
            {
                return key;
            }
        }
        panic!("keyboard controller installed");
    }

    fn named_motion_controller(body: &Widget) -> gtk::EventControllerMotion {
        let controllers = body.observe_controllers();
        for index in 0..controllers.n_items() {
            if let Some(controller) = controllers.item(index)
                && let Ok(motion) = controller.downcast::<gtk::EventControllerMotion>()
                && motion.name().as_deref() == Some(MOTION_CONTROLLER_NAME)
            {
                return motion;
            }
        }
        panic!("motion controller installed");
    }

    #[gtk::test]
    fn reinstalling_the_same_popover_with_a_new_body_rebinds_without_duplicating_handlers() {
        let window = gtk::Window::new();
        let anchor = Button::new();
        window.set_child(Some(&anchor));
        window.present();

        let popover = Popover::new();
        popover.set_has_arrow(false);
        let first_body = body();
        first_body.append(&item(&gtk::Label::new(Some("First"))));
        install(&popover, &first_body);
        popover.set_child(Some(&first_body));
        popover.set_parent(&anchor);

        // A rebuilt body presented through the same popover: controllers are
        // installed once on the new column and the popover keeps a single set
        // of presentation handlers.
        let second_body = body();
        second_body.append(&item(&gtk::Label::new(Some("Second"))));
        popover.set_child(Some(&second_body));
        install(&popover, &second_body);
        install(&popover, &second_body);

        let controllers = second_body.observe_controllers();
        let keyboard = (0..controllers.n_items())
            .filter_map(|index| controllers.item(index))
            .filter_map(|controller| controller.downcast::<gtk::EventControllerKey>().ok())
            .filter(|controller| controller.name().as_deref() == Some(KEYBOARD_CONTROLLER_NAME))
            .count();
        assert_eq!(keyboard, 1, "the rebuilt body gets exactly one keyboard controller");

        present(&popover, &second_body);
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !second_body.has_focus() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(second_body.has_focus(), "the rebound body takes focus");
        assert!(second_body.has_css_class(IDLE_CLASS));

        popover.popdown();
        popover.unparent();
        window.destroy();
    }

    #[gtk::test]
    fn destroying_a_menu_body_clears_its_focus_record() {
        let window = gtk::Window::new();
        let anchor = Button::new();
        window.set_child(Some(&anchor));
        window.present();

        let popover = Popover::new();
        let body = body();
        body.append(&item(&gtk::Label::new(Some("First"))));
        install(&popover, &body);
        popover.set_child(Some(&body));
        popover.set_parent(&anchor);

        // Seed a focus record the way `present` does before the body goes away.
        let key = menu_key(body.upcast_ref::<Widget>());
        remember_focus(&popover, body.upcast_ref::<Widget>());
        assert!(
            PREVIOUS_FOCUS.with(|map| map.borrow().contains_key(&key)),
            "focus capture needs a focusable window owner"
        );
        popover.popdown();
        body.emit_by_name::<()>("destroy", &[]);
        assert!(
            !PREVIOUS_FOCUS.with(|map| map.borrow().contains_key(&key)),
            "a destroyed body must not leave its focus record behind"
        );
        popover.unparent();
        window.destroy();
    }

    #[gtk::test]
    fn real_motion_leaves_idle_and_keyboard_navigation_works() {
        let window = gtk::Window::new();
        let anchor = Button::new();
        window.set_child(Some(&anchor));
        window.present();

        let popover = Popover::new();
        popover.set_has_arrow(false);
        let body = body();
        let first = item(&gtk::Label::new(Some("First")));
        let second = item(&gtk::Label::new(Some("Second")));
        let clicks = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let clicks = clicks.clone();
            second.connect_clicked(move |_| clicks.set(clicks.get() + 1));
        }
        body.append(&first);
        body.append(&second);
        install(&popover, &body);
        popover.set_child(Some(&body));
        popover.set_parent(&anchor);
        present(&popover, &body);

        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !popover.is_mapped() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(popover.is_mapped(), "menu must map");
        assert!(body.has_css_class(IDLE_CLASS));
        let key = named_key_controller(body.upcast_ref::<Widget>());
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Down,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert!(
            first.has_css_class(ACTIVE_CLASS),
            "Down selects the first row"
        );
        assert!(
            body.has_css_class(IDLE_CLASS),
            "keyboard selection does not fake pointer motion"
        );
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Down,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert!(
            second.has_css_class(ACTIVE_CLASS),
            "second Down moves to the next row"
        );
        assert!(!first.has_css_class(ACTIVE_CLASS));
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Down,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert!(
            second.has_css_class(ACTIVE_CLASS),
            "arrow navigation stops at the end"
        );
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Return,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert_eq!(clicks.get(), 1, "Enter activates the active row");

        let motion = named_motion_controller(body.upcast_ref::<Widget>());
        let _: () = motion.emit_by_name("motion", &[&4.0_f64, &4.0_f64]);
        assert!(
            !body.has_css_class(IDLE_CLASS),
            "real pointer motion ends idle"
        );
        assert!(
            second.has_css_class(ACTIVE_CLASS),
            "motion keeps keyboard highlight"
        );

        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Escape,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert!(
            !popover.is_mapped() || !popover.is_visible(),
            "Escape closes the menu"
        );
        window.destroy();
    }

    #[gtk::test]
    fn closing_restores_focus_to_the_previous_widget() {
        let window = gtk::Window::new();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let entry = gtk::Entry::new();
        let anchor = Button::new();
        root.append(&entry);
        root.append(&anchor);
        window.set_child(Some(&root));
        window.present();

        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !(entry.is_mapped() && window.is_active()) && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        entry.grab_focus();
        let focus_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !focus_within(&window, entry.upcast_ref::<Widget>())
            && std::time::Instant::now() < focus_deadline
        {
            entry.grab_focus();
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            focus_within(&window, entry.upcast_ref::<Widget>()),
            "the entry starts focused"
        );

        let popover = Popover::new();
        let body = body();
        let first = item(&gtk::Label::new(Some("First")));
        body.append(&first);
        install(&popover, &body);
        popover.set_child(Some(&body));
        popover.set_parent(&anchor);
        present(&popover, &body);
        let menu_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !body.has_focus() && std::time::Instant::now() < menu_deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(body.has_focus(), "the menu takes focus");

        popover.popdown();
        let restore_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !focus_within(&window, entry.upcast_ref::<Widget>())
            && std::time::Instant::now() < restore_deadline
        {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            focus_within(&window, entry.upcast_ref::<Widget>()),
            "closing the menu must restore the previous focus owner"
        );
        popover.unparent();
        window.destroy();
    }

    #[gtk::test]
    fn searchable_menu_keeps_space_home_and_end_for_the_entry() {
        let window = gtk::Window::new();
        let anchor = Button::new();
        window.set_child(Some(&anchor));
        window.present();

        let popover = Popover::new();
        let body = body();
        let search = gtk::Entry::new();
        let first = item(&gtk::Label::new(Some("First")));
        let clicks = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let clicks = clicks.clone();
            first.connect_clicked(move |_| clicks.set(clicks.get() + 1));
        }
        body.append(&search);
        body.append(&first);
        install(&popover, &body);
        popover.set_child(Some(&body));
        popover.set_parent(&anchor);
        present(&popover, &body);

        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !popover.is_mapped() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(popover.is_mapped());
        while context.pending() {
            let _ = context.iteration(false);
        }
        let focus_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !focus_within(&window, search.upcast_ref::<Widget>())
            && std::time::Instant::now() < focus_deadline
        {
            search.grab_focus();
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            focus_within(&window, search.upcast_ref::<Widget>()),
            "search entry must hold focus"
        );

        let key = named_key_controller(body.upcast_ref::<Widget>());
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Down,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert!(first.has_css_class(ACTIVE_CLASS));
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::space,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert_eq!(
            clicks.get(),
            0,
            "Space in the search entry must not activate the active row"
        );
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Home,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert!(first.has_css_class(ACTIVE_CLASS));
        let _: bool = key.emit_by_name(
            "key-pressed",
            &[
                &gtk::gdk::Key::Return,
                &0_u32,
                &gtk::gdk::ModifierType::empty(),
            ],
        );
        assert_eq!(clicks.get(), 1, "Enter still activates the active row");
        popover.popdown();
        popover.unparent();
        window.destroy();
    }

    #[gtk::test]
    fn rendered_idle_suppresses_hover_but_active_stays_visible() {
        use crate::test_support::{install_theme, pixel, settle, snapshot_widget, wait_for_layout};
        use crate::theme::SurfaceMode;

        if gtk::gdk::Display::default().is_none() {
            eprintln!("no display; skipping rendered menu idle test");
            return;
        }
        install_theme(true, SurfaceMode::Solid);
        let body = body();
        body.set_size_request(180, -1);
        let first = item(&gtk::Label::new(Some("First")));
        let second = item(&gtk::Label::new(Some("Second")));
        body.append(&first);
        body.append(&second);
        let window = gtk::Window::new();
        window.set_child(Some(&body));
        window.set_default_size(200, 90);
        window.present();
        let body_widget = body.upcast_ref::<Widget>();
        assert!(wait_for_layout(body_widget), "menu column laid out");

        first.set_state_flags(gtk::StateFlags::PRELIGHT, false);
        settle();
        let row_pixel = |row: &Button, data: &[u8], width: i32| {
            let (ox, oy) = crate::test_support::origin_in(row.upcast_ref::<Widget>(), body_widget);
            let (w, h) = (row.width(), row.height());
            pixel(data, width, ox + w - 3, oy + h / 2)
        };

        // Idle menu: a hovered row paints nothing.
        body.add_css_class(IDLE_CLASS);
        settle();
        let (w, _, idle) = snapshot_widget(body_widget).expect("idle menu renders");
        let idle_pixel = row_pixel(&first, &idle, w);
        assert_eq!(
            idle_pixel[3], 0,
            "hover must stay transparent while the menu is idle, got {idle_pixel:?}"
        );

        // Keyboard selection stays visible even while the menu is idle.
        second.add_css_class(ACTIVE_CLASS);
        settle();
        let (w, _, active) = snapshot_widget(body_widget).expect("active menu renders");
        let active_pixel = row_pixel(&second, &active, w);
        assert!(
            active_pixel[3] > 20 && active_pixel[0] > active_pixel[1],
            "keyboard active row must paint the accent wash, got {active_pixel:?}"
        );
        let hovered = row_pixel(&first, &active, w);
        assert_eq!(
            hovered[3], 0,
            "idle menu must still hide pointer hover, got {hovered:?}"
        );

        // After real pointer motion the idle class is gone and hover returns.
        body.remove_css_class(IDLE_CLASS);
        settle();
        let (w, _, hover) = snapshot_widget(body_widget).expect("hover menu renders");
        let hovered = row_pixel(&first, &hover, w);
        assert!(
            hovered[3] > 20 && hovered[0] > hovered[1],
            "hover must paint the accent wash after idle ends, got {hovered:?}"
        );
        window.destroy();
    }
}
