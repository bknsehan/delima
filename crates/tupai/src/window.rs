//! Application window with an overlay header and three header modes.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk::gdk;
use gtk::glib::Propagation;
use gtk::prelude::*;
use gtk::{
    Align, Application, ApplicationWindow, Box as GtkBox, EventControllerLegacy,
    EventControllerMotion, Orientation, Overlay, PropagationPhase, Revealer,
    RevealerTransitionType, glib,
};

use crate::headerbar::TupaiHeaderBar;
use crate::sidebar::TupaiSidebar;

/// Header height used until the real header has been measured.
const DEFAULT_HEADER_HEIGHT: i32 = 48;
/// Distance from the top edge that reveals the header in [`HeaderMode::AutohideOnTopEdge`].
const TOP_EDGE_TRIGGER_PX: f64 = 6.0;
/// Poll interval for the idle auto-hide timer.
const IDLE_TICK: Duration = Duration::from_millis(150);
/// Slide duration for the overlay header.
const TRANSITION_MS: u32 = 180;
/// Grace period before hiding after the pointer leaves, so an interactive
/// window move or a header popover can settle first.
const HIDE_GRACE: Duration = Duration::from_millis(180);
/// Any pointer button, as reported by GDK modifier state.
const BUTTON_MASK: gdk::ModifierType = gdk::ModifierType::BUTTON1_MASK
    .union(gdk::ModifierType::BUTTON2_MASK)
    .union(gdk::ModifierType::BUTTON3_MASK)
    .union(gdk::ModifierType::BUTTON4_MASK)
    .union(gdk::ModifierType::BUTTON5_MASK);

/// How the header bar reacts to the pointer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeaderMode {
    /// Always visible; the content is laid out below it.
    #[default]
    Static,
    /// Visible on pointer movement, hidden after `timeout_ms` of inactivity.
    AutohideOnIdle { timeout_ms: u64 },
    /// Hidden until the pointer enters a thin hit zone at the top edge.
    AutohideOnTopEdge,
}

impl HeaderMode {
    /// Default idle timeout for [`HeaderMode::AutohideOnIdle`].
    pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 1500;
}

/// Default toplevel width.
///
/// Chosen to fit a 1280x704 output (the common laptop panel in a 720px-high
/// session) with the panel and margins still visible, so the header bar and the
/// bottom edge are never pushed off-screen on a fresh launch.
pub const DEFAULT_WIDTH: i32 = 900;
/// Default toplevel height: 580 of 666 usable pixels leaves breathing room.
pub const DEFAULT_HEIGHT: i32 = 580;

/// Vertical space a new window must leave for the shell (panel, margins).
///
/// GDK reports the monitor's full geometry, not the compositor's work area, so
/// the default is fitted with this band reserved; anything the shell does not
/// use simply becomes extra breathing room.
pub const SHELL_RESERVE: i32 = 124;

/// Smallest default a fitted toplevel may shrink to.
pub const MIN_WIDTH: i32 = 720;
/// Smallest default height.
pub const MIN_HEIGHT: i32 = 480;

/// Fits the default toplevel size into `monitor` (logical pixels).
///
/// A 1280x704 output, the common laptop case, yields 900x580; a small screen
/// shrinks the window instead of letting its header bar and bottom edge fall
/// off the desk.
#[must_use]
pub fn default_window_size(monitor: (i32, i32)) -> (i32, i32) {
    let width = DEFAULT_WIDTH.min((monitor.0 - SHELL_RESERVE).max(MIN_WIDTH));
    let height = DEFAULT_HEIGHT.min((monitor.1 - SHELL_RESERVE).max(MIN_HEIGHT));
    (width, height)
}

/// Primary monitor geometry, if a display is up.
fn primary_monitor_size() -> Option<(i32, i32)> {
    let display = gdk::Display::default()?;
    let monitors = display.monitors();
    let monitor = monitors.item(0)?.downcast::<gdk::Monitor>().ok()?;
    let geometry = monitor.geometry();
    Some((geometry.width(), geometry.height()))
}

/// An application window hosting a [`TupaiHeaderBar`] above a content area.
///
/// The header floats in an overlay so auto-hiding does not reflow the content;
/// only [`HeaderMode::Static`] reserves space via a sized spacer.
#[derive(Clone)]
pub struct TupaiWindow {
    window: ApplicationWindow,
    inner: Rc<Inner>,
}

struct Inner {
    shell: GtkBox,
    header: TupaiHeaderBar,
    revealer: Revealer,
    spacer: GtkBox,
    content: GtkBox,
    sidebar: RefCell<Option<TupaiSidebar>>,
    mode: Cell<HeaderMode>,
    header_height: Cell<i32>,
    last_motion: Cell<Instant>,
    last_pos: Cell<(f64, f64)>,
    timer: RefCell<Option<glib::SourceId>>,
    /// A pointer button is held down somewhere in the window.
    pointer_down: Cell<bool>,
    /// Whether the header chrome is shown; `set_chrome_visible(false)` keeps
    /// later header-mode changes from resurrecting the spacer/titlebar.
    chrome_visible: Cell<bool>,
    /// Pending grace-period hide after the pointer left the header.
    hide_grace: RefCell<Option<glib::SourceId>>,
    me: RefCell<Weak<Inner>>,
}

impl TupaiWindow {
    /// Builds the window and its overlay header/content structure.
    ///
    /// GTK client-side decorations are kept through a zero-height sentinel
    /// titlebar, which provides rounded corners and resize grips without GTK
    /// drawing its own titlebar.
    pub fn new(application: &impl IsA<Application>, title: &str) -> Self {
        let (width, height) =
            default_window_size(primary_monitor_size().unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT)));
        let window = ApplicationWindow::builder()
            .application(application)
            .title(title)
            .default_width(width)
            .default_height(height)
            .build();
        // Marks this as a DELIMA top-level: `delima-gtk-unity`'s global
        // stylesheet (loaded at USER priority into every GTK process) scopes
        // every rule on `:not(.delima-native)`, so this window keeps tupai's
        // own chrome instead of being re-painted and re-padded by it.
        window.add_css_class("delima-native");
        window.add_css_class("tupai-window");

        let sentinel = GtkBox::new(Orientation::Vertical, 0);
        sentinel.add_css_class("tupai-titlebar-sentinel");
        window.set_titlebar(Some(&sentinel));

        let header = TupaiHeaderBar::new(title, None);
        let revealer = Revealer::new();
        revealer.set_halign(Align::Fill);
        revealer.set_valign(Align::Start);
        revealer.set_transition_type(RevealerTransitionType::SlideDown);
        revealer.set_transition_duration(TRANSITION_MS);
        revealer.set_child(Some(header.widget()));
        revealer.set_reveal_child(true);

        let spacer = GtkBox::new(Orientation::Vertical, 0);
        spacer.add_css_class("tupai-header-spacer");
        spacer.set_size_request(-1, DEFAULT_HEADER_HEIGHT);

        let content = GtkBox::new(Orientation::Vertical, 12);
        content.add_css_class("tupai-content");
        content.set_vexpand(true);

        let main = GtkBox::new(Orientation::Vertical, 0);
        main.add_css_class("tupai-main");
        main.set_hexpand(true);
        main.set_vexpand(true);
        main.append(&spacer);
        main.append(&content);

        let overlay = Overlay::new();
        overlay.set_child(Some(&main));
        overlay.add_overlay(&revealer);
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);

        let shell = GtkBox::new(Orientation::Horizontal, 0);
        shell.add_css_class("tupai-shell");
        shell.set_vexpand(true);
        // The sidebar is a sibling of the whole right column, so it runs from
        // the top-left to the bottom-left corner: one continuous glass pane
        // next to the header + content column.
        shell.append(&overlay);

        window.set_child(Some(&shell));

        let inner = Rc::new(Inner {
            shell,
            header,
            revealer,
            spacer,
            content,
            sidebar: RefCell::new(None),
            mode: Cell::new(HeaderMode::Static),
            header_height: Cell::new(DEFAULT_HEADER_HEIGHT),
            last_motion: Cell::new(Instant::now()),
            last_pos: Cell::new((-1.0, -1.0)),
            timer: RefCell::new(None),
            pointer_down: Cell::new(false),
            chrome_visible: Cell::new(true),
            hide_grace: RefCell::new(None),
            me: RefCell::new(Weak::new()),
        });
        *inner.me.borrow_mut() = Rc::downgrade(&inner);

        {
            let weak = Rc::downgrade(&inner);
            inner.header.widget().connect_map(move |widget| {
                if let Some(inner) = weak.upgrade() {
                    let (_, natural, _, _) = widget.measure(Orientation::Vertical, -1);
                    if natural > 0 {
                        inner.header_height.set(natural);
                        inner.spacer.set_size_request(-1, natural);
                    }
                }
            });
        }

        let motion = EventControllerMotion::new();
        {
            let weak = Rc::downgrade(&inner);
            motion.connect_motion(move |_, x, y| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_motion(x, y);
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            motion.connect_leave(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_leave();
                }
            });
        }
        window.add_controller(motion);

        // Capture-phase pointer tracking. A legacy controller is used instead
        // of a gesture because it never claims the sequence (header buttons
        // keep working) and it exposes the GDK modifier state, which carries
        // the authoritative set of held buttons. That is what lets the header
        // ignore the synthetic leave Wayland emits when `GtkWindowHandle`
        // hands the pointer to the compositor for an interactive window move.
        let events = EventControllerLegacy::new();
        events.set_propagation_phase(PropagationPhase::Capture);
        {
            let weak = Rc::downgrade(&inner);
            events.connect_event(move |_, event| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_input_event(event);
                }
                Propagation::Proceed
            });
        }
        window.add_controller(events);

        Self { window, inner }
    }

    /// The underlying application window.
    pub fn window(&self) -> &ApplicationWindow {
        &self.window
    }

    /// The header bar.
    pub fn header(&self) -> &TupaiHeaderBar {
        &self.inner.header
    }

    /// The content area; append widgets here.
    pub fn content(&self) -> &GtkBox {
        &self.inner.content
    }

    /// Places a sidebar to the left of the header/content column.
    pub fn set_sidebar(&self, sidebar: &TupaiSidebar) {
        self.inner.set_sidebar(sidebar);
    }

    /// Removes the sidebar, if any.
    pub fn clear_sidebar(&self) {
        self.inner.clear_sidebar();
    }

    /// Switches the header behavior live.
    pub fn set_header_mode(&self, mode: HeaderMode) {
        self.inner.set_mode(mode);
    }

    /// Active header behavior.
    pub fn header_mode(&self) -> HeaderMode {
        self.inner.mode.get()
    }

    /// Removes the header spacer and titlebar so the window content is the
    /// whole surface.
    ///
    /// Layer-shell surfaces are positioned and sized by the compositor; the
    /// 48 px header spacer would otherwise become part of the committed buffer.
    pub fn set_chrome_visible(&self, visible: bool) {
        self.inner.chrome_visible.set(visible);
        self.inner.spacer.set_visible(visible && self.inner.spacer_is_wanted());
        self.inner.revealer.set_visible(visible);
        if let Some(titlebar) = self.window.titlebar() {
            titlebar.set_visible(visible);
        }
    }

    /// Toggles the glass chrome treatment on the header.
    pub fn set_glass(&self, enabled: bool) {
        self.inner.header.set_glass(enabled);
    }

    /// Sets the window title on both the toplevel and the header bar.
    pub fn set_title(&self, title: &str) {
        self.window.set_title(Some(title));
        self.inner.header.set_title(title);
    }

    /// Shows or hides the header's centre title block.
    ///
    /// Use this when the application already shows its name in a full-height
    /// sidebar: the duplicate in the header only competes with the toolbar for
    /// width. The toplevel title keeps being set by [`TupaiWindow::set_title`],
    /// so the compositor and taskbar still name the window.
    pub fn set_header_title_visible(&self, visible: bool) {
        self.inner.header.set_title_visible(visible);
    }

    /// Shows the window.
    pub fn present(&self) {
        self.window.present();
    }
}

impl Inner {
    fn set_sidebar(&self, sidebar: &TupaiSidebar) {
        if let Some(previous) = self.sidebar.borrow_mut().take() {
            self.shell.remove(previous.widget());
        }
        self.shell.prepend(sidebar.widget());
        self.shell.add_css_class("tupai-with-sidebar");
        *self.sidebar.borrow_mut() = Some(sidebar.clone());
    }

    fn clear_sidebar(&self) {
        if let Some(previous) = self.sidebar.borrow_mut().take() {
            self.shell.remove(previous.widget());
        }
        self.shell.remove_css_class("tupai-with-sidebar");
    }

    fn on_motion(&self, x: f64, y: f64) {
        // Ignore motion events that do not move the pointer; input backends may
        // repeat them, and they must not count as cursor activity.
        if self.last_pos.replace((x, y)) == (x, y) {
            return;
        }
        self.cancel_grace();
        self.last_motion.set(Instant::now());
        match self.mode.get() {
            HeaderMode::Static => {}
            HeaderMode::AutohideOnIdle { timeout_ms } => {
                self.reveal();
                self.arm_idle_timer(timeout_ms);
            }
            HeaderMode::AutohideOnTopEdge => {
                if y <= TOP_EDGE_TRIGGER_PX {
                    self.reveal();
                } else if y > f64::from(self.header_height.get()) + TOP_EDGE_TRIGGER_PX {
                    self.hide();
                }
            }
        }
    }

    fn on_input_event(&self, event: &gdk::Event) {
        match event.event_type() {
            gdk::EventType::ButtonPress => self.on_pointer_press(),
            gdk::EventType::ButtonRelease => self.on_pointer_release(),
            gdk::EventType::MotionNotify => {
                // Keep the held-button state in sync with the compositor; this
                // self-heals if a release is swallowed by a window move.
                self.pointer_down
                    .set(event.modifier_state().intersects(BUTTON_MASK));
            }
            _ => {}
        }
    }

    fn on_pointer_press(&self) {
        self.pointer_down.set(true);
        self.cancel_grace();
        self.last_motion.set(Instant::now());
        let mode = self.mode.get();
        if matches!(mode, HeaderMode::Static) {
            return;
        }
        if self.header_area_has_pointer() {
            self.reveal();
        }
        if let HeaderMode::AutohideOnIdle { timeout_ms } = mode {
            self.arm_idle_timer(timeout_ms);
        }
    }

    fn on_pointer_release(&self) {
        self.pointer_down.set(false);
        self.last_motion.set(Instant::now());
        if matches!(self.mode.get(), HeaderMode::AutohideOnTopEdge)
            && self.revealer.reveals_child()
            && !self.header_area_has_pointer()
        {
            self.schedule_hide_grace();
        }
    }

    fn on_leave(&self) {
        if self.pointer_down.get() {
            // The press may have started an interactive window move: the
            // compositor owns the pointer, so wait for real evidence that the
            // pointer actually left the header.
            return;
        }
        if matches!(self.mode.get(), HeaderMode::AutohideOnTopEdge) {
            self.schedule_hide_grace();
        }
    }

    fn header_area_has_pointer(&self) -> bool {
        let (_, y) = self.last_pos.get();
        y >= 0.0 && y <= f64::from(self.header_height.get()) + TOP_EDGE_TRIGGER_PX
    }

    fn header_has_open_popover(&self) -> bool {
        fn walk(widget: &gtk::Widget) -> bool {
            let mut child = widget.first_child();
            while let Some(current) = child {
                if current.is::<gtk::Popover>() && current.is_visible() {
                    return true;
                }
                if walk(&current) {
                    return true;
                }
                child = current.next_sibling();
            }
            false
        }
        let header: gtk::Widget = self.header.widget().clone().upcast();
        walk(&header)
    }

    fn cancel_grace(&self) {
        if let Some(source) = self.hide_grace.borrow_mut().take() {
            source.remove();
        }
    }

    fn schedule_hide_grace(&self) {
        self.cancel_grace();
        let Some(inner) = self.me.borrow().upgrade() else {
            return;
        };
        let source = glib::timeout_add_local_once(HIDE_GRACE, move || {
            inner.cancel_grace();
            inner.hide_grace_fired();
        });
        *self.hide_grace.borrow_mut() = Some(source);
    }

    fn hide_grace_fired(&self) {
        if self.pointer_down.get()
            || self.header_area_has_pointer()
            || self.header_has_open_popover()
        {
            return;
        }
        if matches!(self.mode.get(), HeaderMode::AutohideOnTopEdge) {
            self.hide();
        }
    }

    fn reveal(&self) {
        if !self.revealer.reveals_child() {
            self.revealer.set_reveal_child(true);
        }
    }

    fn hide(&self) {
        if self.pointer_down.get() {
            return;
        }
        if self.revealer.reveals_child() {
            self.revealer.set_reveal_child(false);
        }
        self.stop_timer();
    }

    /// Whether the current header mode wants the spacer allocated.
    fn spacer_is_wanted(&self) -> bool {
        matches!(self.mode.get(), HeaderMode::Static)
    }

    fn stop_timer(&self) {
        if let Some(source) = self.timer.borrow_mut().take() {
            source.remove();
        }
    }

    fn set_mode(&self, mode: HeaderMode) {
        self.stop_timer();
        self.cancel_grace();
        self.mode.set(mode);
        match mode {
            HeaderMode::Static => {
                self.spacer.set_visible(self.chrome_visible.get());
                self.revealer
                    .set_transition_type(RevealerTransitionType::None);
                self.revealer.set_reveal_child(true);
            }
            HeaderMode::AutohideOnIdle { timeout_ms } => {
                self.spacer.set_visible(false);
                self.revealer
                    .set_transition_type(RevealerTransitionType::SlideDown);
                self.revealer.set_transition_duration(TRANSITION_MS);
                self.revealer.set_reveal_child(true);
                self.last_motion.set(Instant::now());
                self.arm_idle_timer(timeout_ms);
            }
            HeaderMode::AutohideOnTopEdge => {
                self.spacer.set_visible(false);
                self.revealer
                    .set_transition_type(RevealerTransitionType::SlideDown);
                self.revealer.set_transition_duration(TRANSITION_MS);
                self.revealer.set_reveal_child(false);
            }
        }
    }

    fn arm_idle_timer(&self, timeout_ms: u64) {
        if self.timer.borrow().is_some() {
            return;
        }
        let Some(inner) = self.me.borrow().upgrade() else {
            return;
        };
        let timeout = Duration::from_millis(timeout_ms);
        let source = glib::timeout_add_local(IDLE_TICK, move || {
            if !matches!(inner.mode.get(), HeaderMode::AutohideOnIdle { .. }) {
                inner.stop_timer();
                return glib::ControlFlow::Break;
            }
            // Holding a button (window drag, click) or keeping a header
            // popover open counts as activity: pause the countdown instead of
            // hiding the header out from under the pointer.
            if inner.pointer_down.get() || inner.header_has_open_popover() {
                inner.last_motion.set(Instant::now());
                return glib::ControlFlow::Continue;
            }
            let idle = Instant::now().duration_since(inner.last_motion.get());
            if inner.revealer.reveals_child() && idle >= timeout {
                inner.revealer.set_reveal_child(false);
                inner.stop_timer();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        *self.timer.borrow_mut() = Some(source);
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitted_window_size_respects_the_shell_reserve() {
        assert_eq!(default_window_size((1280, 704)), (900, 580));
        assert_eq!(default_window_size((1920, 1080)), (DEFAULT_WIDTH, DEFAULT_HEIGHT));
        // Tiny monitors clamp to the minimum usable size instead of going
        // negative or invisible.
        assert_eq!(default_window_size((100, 100)), (MIN_WIDTH, MIN_HEIGHT));
    }

    #[gtk::test]
    fn header_mode_change_after_hiding_chrome_does_not_show_the_spacer() {
        let app = gtk::Application::builder()
            .application_id("dev.delima.tupai.window-chrome-test")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let _ = app.register(None::<&gtk::gio::Cancellable>);
        let window = TupaiWindow::new(&app, "Chrome");
        let spacer_shown = || window.inner.spacer.property::<bool>("visible");
        let revealer_shown = || window.inner.revealer.property::<bool>("visible");
        assert!(spacer_shown());

        window.set_chrome_visible(false);
        assert!(!spacer_shown());
        assert!(!revealer_shown());

        window.set_header_mode(HeaderMode::AutohideOnIdle {
            timeout_ms: HeaderMode::DEFAULT_IDLE_TIMEOUT_MS,
        });
        window.set_header_mode(HeaderMode::Static);
        assert!(
            !spacer_shown(),
            "switching header modes must not resurrect a hidden header spacer"
        );
        assert!(!revealer_shown());

        window.set_chrome_visible(true);
        assert!(spacer_shown());
        assert!(revealer_shown());
        window.window().destroy();
    }
}
