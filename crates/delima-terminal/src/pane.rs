//! One terminal pane: the drawing area, its session and all input wiring.
//!
//! A pane owns exactly one [`Session`]. It paints only when something changed
//! (PTY output, a key, a resize, the cursor animation), so an idle terminal
//! produces no frames at all.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use alacritty_terminal::index::Side;
use alacritty_terminal::term::{ClipboardType, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape as EngineCursorShape, NamedColor};
use tupai::ThemeManager;
use gtk::gdk;
use gtk::gio;
use gtk::gio::prelude::FileExt as _;
use gtk::glib::{self, ControlFlow};
use gtk::prelude::*;
use gtk::{
    Adjustment, Align, Box as GtkBox, DrawingArea, IMMulticontext,
    Orientation, Overlay, Popover, Scrollbar,
};

use crate::color::{Palette, Rgb};
use crate::keys::{self, Modifiers};
use crate::layout::PaneId;
use crate::links::{self, LinkSpan, LinkTarget};
use crate::mouse::{self, Button, ClickAction, ClickContext};
use crate::render::{Frame, Metrics, Renderer};
use crate::search::SearchState;
use crate::session::{RenderCell, Session, SessionEvent};
use crate::smear::{Rect as SmearRect, Smear, should_animate};
use crate::{FONT_SIZE_MAX, FONT_SIZE_MIN};

/// Smallest allocation, in logical pixels, that is treated as a real layout.
///
/// Below this a pane is mid-reparent or hidden, and resizing the grid would
/// discard content for a size nobody ever sees.
const MIN_GRID_PX: f64 = 48.0;

/// GNOME-like cursor blink timing, in milliseconds.
const BLINK_SOLID_MS: f64 = 500.0;
const BLINK_FADE_MS: f64 = 150.0;
const BLINK_OFF_MS: f64 = 350.0;
const BLINK_PERIOD_MS: f64 = 1200.0;

/// How long an explicit navigation input waits for PTY-confirmed movement.
///
/// The marker stays live across a burst of small cursor updates so a click or
/// held arrow sequence is not consumed by its first update, but expires before
/// unrelated application redraws can animate.
const NAV_PENDING_WINDOW: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlinkStage {
    Solid,
    FadeDown,
    Off,
    FadeUp,
}

/// Pure blink phase, in milliseconds since the last reset.
#[derive(Clone, Copy, Debug, Default)]
struct BlinkPhase {
    elapsed_ms: f64,
}

impl BlinkPhase {
    fn after(elapsed_ms: f64) -> Self {
        Self {
            elapsed_ms: elapsed_ms.rem_euclid(BLINK_PERIOD_MS),
        }
    }

    #[cfg(test)]
    fn reset(&mut self) {
        self.elapsed_ms = 0.0;
    }

    #[cfg(test)]
    fn advance(&mut self, dt_ms: f64) {
        self.elapsed_ms = (self.elapsed_ms + dt_ms).rem_euclid(BLINK_PERIOD_MS);
    }

    fn stage(self) -> BlinkStage {
        let phase = self.elapsed_ms;
        if phase < BLINK_SOLID_MS {
            BlinkStage::Solid
        } else if phase < BLINK_SOLID_MS + BLINK_FADE_MS {
            BlinkStage::FadeDown
        } else if phase < BLINK_SOLID_MS + BLINK_FADE_MS + BLINK_OFF_MS {
            BlinkStage::Off
        } else if phase < BLINK_SOLID_MS + BLINK_FADE_MS + BLINK_OFF_MS + BLINK_FADE_MS {
            BlinkStage::FadeUp
        } else {
            BlinkStage::Solid
        }
    }

    fn alpha(self) -> f64 {
        let phase = self.elapsed_ms;
        match self.stage() {
            BlinkStage::Solid => 1.0,
            BlinkStage::FadeDown => {
                let t = (phase - BLINK_SOLID_MS) / BLINK_FADE_MS;
                1.0 - blink_smoothstep(t)
            }
            BlinkStage::Off => 0.0,
            BlinkStage::FadeUp => {
                let start = BLINK_SOLID_MS + BLINK_FADE_MS + BLINK_OFF_MS;
                let t = (phase - start) / BLINK_FADE_MS;
                blink_smoothstep(t)
            }
        }
    }

    fn fading(self) -> bool {
        matches!(self.stage(), BlinkStage::FadeDown | BlinkStage::FadeUp)
    }

    /// Milliseconds from this phase to the next stage boundary.
    fn next_change_ms(self) -> f64 {
        let phase = self.elapsed_ms;
        let fade_end = BLINK_SOLID_MS + BLINK_FADE_MS;
        let off_end = fade_end + BLINK_OFF_MS;
        let cycle_end = off_end + BLINK_FADE_MS;
        match self.stage() {
            BlinkStage::Solid if phase < BLINK_SOLID_MS => BLINK_SOLID_MS - phase,
            BlinkStage::Solid => (BLINK_PERIOD_MS - phase) + BLINK_SOLID_MS,
            BlinkStage::FadeDown => fade_end - phase,
            BlinkStage::Off => off_end - phase,
            BlinkStage::FadeUp => cycle_end - phase,
        }
    }
}

fn blink_smoothstep(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Maps a widget-local pointer position to the grid cell and selection side.
///
/// The side tracks which half of the cell the pointer is in, clamped to
/// `Side::Left` left of the padding and `Side::Right` right of the content.
#[must_use]
pub fn cell_and_side_at(
    metrics: &Metrics,
    x: f64,
    y: f64,
    columns: usize,
    rows: usize,
) -> (usize, usize, Side) {
    let columns = columns.max(1);
    let rows = rows.max(1);
    let content_x = x - crate::render::PADDING;
    let content_y = y - crate::render::PADDING;
    let row = if content_y <= 0.0 {
        0
    } else {
        ((content_y / metrics.cell_height).floor() as usize).min(rows - 1)
    };
    if content_x <= 0.0 {
        return (row, 0, Side::Left);
    }
    let content_width = columns as f64 * metrics.cell_width;
    if content_x >= content_width {
        return (row, columns - 1, Side::Right);
    }
    let cell = (content_x / metrics.cell_width).floor() as usize;
    let column = cell.min(columns - 1);
    let fraction = content_x / metrics.cell_width - column as f64;
    let side = if fraction < 0.5 {
        Side::Left
    } else {
        Side::Right
    };
    (row, column, side)
}

/// Callbacks a pane reports upward.
#[derive(Default)]
struct Hooks {
    title: Option<Rc<dyn Fn(PaneId, String)>>,
    cwd: Option<Rc<dyn Fn(PaneId, PathBuf)>>,
    focus: Option<Rc<dyn Fn(PaneId)>>,
    exited: Option<Rc<dyn Fn(PaneId)>>,
    running: Option<Rc<dyn Fn(PaneId, bool, Option<i32>)>>,
    zoom: Option<Rc<dyn Fn(PaneId, f64)>>,
    split: Option<Rc<dyn Fn(PaneId, bool)>>,
    close_split: Option<Rc<dyn Fn(PaneId)>>,
}

#[derive(Default)]
struct DragState {
    pressed: bool,
    start: (f64, f64),
    moved: bool,
    /// Button whose press the terminal handled itself (link activation or
    /// Shift+right-click menu); its release must be consumed too, never
    /// forwarded to a mouse-reporting TUI.
    terminal_button: Option<u32>,
}

impl DragState {
    fn track(&mut self, x: f64, y: f64) {
        self.moved |= (x - self.start.0).abs() > 2.0 || (y - self.start.1).abs() > 2.0;
    }
}

/// Explicit navigation input awaiting PTY-confirmed cursor movement.
#[derive(Clone, Copy, Debug)]
struct PendingNav {
    /// When the navigation key or click was issued.
    at: Instant,
    /// Cursor rectangle when the input was issued, used as the trail origin
    /// and to measure the full jump across incremental PTY updates.
    origin: Option<SmearRect>,
}

/// Destination for an engine clipboard store (`OSC 52`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClipboardTarget {
    Clipboard,
    Primary,
}

impl ClipboardTarget {
    fn label(self) -> &'static str {
        match self {
            Self::Clipboard => "CLIPBOARD",
            Self::Primary => "PRIMARY",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Clipboard => 0,
            Self::Primary => 1,
        }
    }
}

/// Maps the engine's clipboard kind to the GTK clipboard that owns it.
fn clipboard_target(kind: ClipboardType) -> ClipboardTarget {
    match kind {
        ClipboardType::Clipboard => ClipboardTarget::Clipboard,
        ClipboardType::Selection => ClipboardTarget::Primary,
    }
}

/// Whether `DELIMA_TERMINAL_CLIPBOARD_TRACE=1` is set for this event.
fn clipboard_trace_enabled() -> bool {
    std::env::var_os("DELIMA_TERMINAL_CLIPBOARD_TRACE")
        .is_some_and(|value| value == "1")
}

/// Length and a short non-reversible fingerprint, never clipboard contents.
fn clipboard_marker(text: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("len:{},fnv1a64:{hash:016x}", text.len())
}

/// Emits one trace line per clipboard decision when tracing is enabled.
fn trace_clipboard(
    event: &str,
    target: ClipboardTarget,
    path: &str,
    details: impl FnOnce() -> String,
) {
    if !clipboard_trace_enabled() {
        return;
    }
    eprintln!(
        "DELIMA_TERMINAL_CLIPBOARD_TRACE event={event} target={} path={path} {}",
        target.label(),
        details()
    );
}

/// Builds pasted bytes, wrapping with bracketed-paste markers when active.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + if bracketed { 12 } else { 0 });
    if bracketed {
        bytes.extend_from_slice(b"\x1b[200~");
    }
    bytes.extend_from_slice(text.as_bytes());
    if bracketed {
        bytes.extend_from_slice(b"\x1b[201~");
    }
    bytes
}

/// An offer can change while GDK is fetching text or converting a file list.
/// Keep the same guard through file-to-text fallback and disconnect it when
/// the last callback finishes. Never paste a replacement without a new request.
struct PasteOffer {
    clipboard: gdk::Clipboard,
    changed: Option<glib::SignalHandlerId>,
    stale: Rc<Cell<bool>>,
}

impl PasteOffer {
    fn watch(
        clipboard: &gdk::Clipboard,
        target: ClipboardTarget,
        path: &'static str,
        generation: u64,
    ) -> Rc<Self> {
        let stale = Rc::new(Cell::new(false));
        let mark = stale.clone();
        let changed = clipboard.connect_changed(move |_| {
            mark.set(true);
            trace_clipboard("offer-changed", target, path, || {
                format!("gen={generation} stale=true")
            });
        });
        trace_clipboard("offer-watch", target, path, || format!("gen={generation}"));
        Rc::new(Self {
            clipboard: clipboard.clone(),
            changed: Some(changed),
            stale,
        })
    }
}

impl Drop for PasteOffer {
    fn drop(&mut self) {
        if let Some(handler) = self.changed.take() {
            self.clipboard.disconnect(handler);
        }
    }
}

/// Per-target generation counters for async clipboard reads in one pane.
///
/// A new paste on one selection supersedes earlier callbacks for that target
/// only; CLIPBOARD and PRIMARY never cancel each other. Pane teardown cancels
/// both so a closed pane never writes to its PTY.
#[derive(Default)]
struct PasteRequests {
    generations: [Cell<u64>; 2],
}

impl PasteRequests {
    fn begin(&self, target: ClipboardTarget) -> u64 {
        let cell = &self.generations[target.index()];
        let next = cell.get().wrapping_add(1);
        cell.set(next);
        next
    }

    fn is_current(&self, target: ClipboardTarget, generation: u64) -> bool {
        self.generations[target.index()].get() == generation
    }

    #[cfg(test)]
    fn generation(&self, target: ClipboardTarget) -> u64 {
        self.generations[target.index()].get()
    }

    fn cancel(&self, path: &str) {
        for target in [ClipboardTarget::Clipboard, ClipboardTarget::Primary] {
            let generation = self.begin(target);
            trace_clipboard("cancel", target, path, || format!("gen={generation}"));
        }
    }
}

/// A terminal pane. Cheap to clone; every clone shares the same widgets.
#[derive(Clone)]
pub struct TerminalPane {
    inner: Rc<Inner>,
}

struct Inner {
    id: PaneId,
    root: GtkBox,
    area: DrawingArea,
    scrollbar: Scrollbar,
    adjustment: Adjustment,
    /// Guards adjustment updates driven by the session so `value-changed`
    /// never feeds back into `Session::scroll`.
    syncing_scrollbar: Cell<bool>,
    /// Coalesces deferred scrollbar syncs triggered from `draw_func`.
    scrollbar_sync_queued: Cell<bool>,
    session: RefCell<Session>,
    renderer: RefCell<Renderer>,
    palette: RefCell<Palette>,
    theme: ThemeManager,
    font_size: Cell<f64>,
    /// Font size from the configuration, restored by `Ctrl+0`.
    base_font_size: Cell<f64>,
    /// Font family from the configuration.
    font_family: RefCell<String>,
    cells: RefCell<Vec<RenderCell>>,
    search: RefCell<SearchState>,
    smear: RefCell<Option<Smear>>,
    smear_tick: RefCell<Option<gtk::TickCallbackId>>,
    /// Cursor blink cycle start (last reset).
    blink_start: Cell<Instant>,
    /// Cursor opacity last painted.
    blink_alpha: Cell<f64>,
    /// Frame-clock callback driving a blink fade ramp.
    blink_tick: RefCell<Option<gtk::TickCallbackId>>,
    /// One-shot timeout driving the next blink stage boundary.
    blink_timeout: RefCell<Option<glib::SourceId>>,
    /// Invalidation counter for blink callbacks.
    blink_generation: Cell<u64>,
    /// Cursor cell when blink was last reset, for PTY movement detection.
    last_blink_cursor: Cell<Option<(usize, usize)>>,
    drag: RefCell<DragState>,
    /// Latest pointer modifier state, sampled from the event stream.
    modifiers: Cell<gdk::ModifierType>,
    /// Cursor cell at the last paint, for detecting jumps.
    last_cursor: Cell<Option<SmearRect>>,
    /// Explicit navigation input awaiting a PTY-confirmed cursor update.
    pending_nav: Cell<Option<PendingNav>>,
    /// Alternate-screen state observed at the previous cursor update.
    last_alt_screen: Cell<Option<bool>>,
    /// Latest widget-local pointer position, used for mouse wheel reports.
    pointer: Cell<Option<(f64, f64)>>,
    /// Fractional wheel accumulated for application mouse/alternate-scroll
    /// reports, kept separate from local scrollback accumulation.
    app_scroll_fraction: Cell<f64>,
    /// Directory last reported upward, so repeated `OSC 7` is a no-op.
    last_cwd: RefCell<Option<PathBuf>>,
    /// Whether a command is running, as reported by `OSC 133`.
    running: Cell<bool>,
    /// Exit status of the last finished command.
    last_status: Cell<Option<i32>>,
    /// Whether the cursor comet is enabled.
    smear_enabled: Cell<bool>,
    /// Whether the cursor blinks while focused.
    cursor_blink_enabled: Cell<bool>,
    /// Fractional scroll accumulated from touchpad deltas.
    scroll_fraction: Cell<f64>,
    /// Fractional Ctrl+wheel zoom accumulated from touchpad deltas.
    zoom_fraction: Cell<f64>,
    /// Link span under the pointer, for pointer cursor and underline.
    hovered_link: RefCell<Option<LinkSpan>>,
    /// Cell last tested for hover, so pointer jitter skips link scans.
    last_hover_cell: Cell<Option<(usize, usize)>>,
    /// Active right-click context popover, if any.
    context_popover: RefCell<Option<Popover>>,
    /// Cancels superseded or torn-down async clipboard read callbacks.
    paste_requests: PasteRequests,
    /// Whether the owning tab has more than one pane.
    split_available: Cell<bool>,
    hooks: RefCell<Hooks>,
    me: RefCell<Weak<Inner>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.blink_generation
            .set(self.blink_generation.get().wrapping_add(1));
        if let Some(id) = self.blink_tick.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.blink_timeout.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.smear_tick.borrow_mut().take() {
            id.remove();
        }
        self.paste_requests.cancel("pane-drop");
    }
}

impl TerminalPane {
    /// Builds a pane and starts its shell.
    ///
    /// `cwd` is the directory a split or a new tab inherits; `shell` overrides
    /// `$SHELL`.
    pub fn new(
        id: PaneId,
        theme: &ThemeManager,
        cwd: Option<PathBuf>,
        shell: Option<OsString>,
        config: &crate::config::Config,
    ) -> Self {
        let area = DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_focusable(true);
        area.set_can_focus(true);
        area.set_overflow(gtk::Overflow::Hidden);
        area.add_css_class("delima-terminal-pane");

        let adjustment = Adjustment::new(0.0, 0.0, 0.0, 1.0, 1.0, 0.0);
        let scrollbar = Scrollbar::new(Orientation::Vertical, Some(&adjustment));
        scrollbar.add_css_class("delima-terminal-scrollbar");
        scrollbar.set_hexpand(false);
        scrollbar.set_vexpand(true);
        scrollbar.set_halign(Align::End);
        scrollbar.set_valign(Align::Fill);
        scrollbar.set_margin_end(2);
        scrollbar.set_margin_top(2);
        scrollbar.set_margin_bottom(2);
        scrollbar.set_can_focus(false);
        scrollbar.set_visible(false);

        let overlay = Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.set_child(Some(&area));
        overlay.add_overlay(&scrollbar);

        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("delima-terminal-pane-root");
        // The pane fills whatever slot it is given: a `GtkPaned` child or a tab.
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.append(&overlay);

        let context = area.create_pango_context();
        let renderer = Renderer::new(&context, &config.font_family, config.font_size);
        let initial = renderer.metrics().grid(720.0, 440.0);
        let mut session = Session::spawn_with(initial, cwd, shell, config.scrollback)
            .expect("delima-terminal: failed to start a shell");
        session.set_cursor_shape_override(Some(engine_cursor_shape(config.cursor_shape)));

        let inner = Rc::new(Inner {
            id,
            root,
            area: area.clone(),
            scrollbar,
            adjustment,
            syncing_scrollbar: Cell::new(false),
            scrollbar_sync_queued: Cell::new(false),
            session: RefCell::new(session),
            renderer: RefCell::new(renderer),
            palette: RefCell::new(Self::palette_for(theme)),
            theme: theme.clone(),
            font_size: Cell::new(config.font_size),
            base_font_size: Cell::new(config.font_size),
            font_family: RefCell::new(config.font_family.clone()),
            cells: RefCell::new(Vec::new()),
            search: RefCell::new(SearchState::default()),
            smear: RefCell::new(None),
            smear_tick: RefCell::new(None),
            blink_start: Cell::new(Instant::now()),
            blink_alpha: Cell::new(1.0),
            blink_tick: RefCell::new(None),
            blink_timeout: RefCell::new(None),
            blink_generation: Cell::new(0),
            last_blink_cursor: Cell::new(None),
            drag: RefCell::new(DragState::default()),
            modifiers: Cell::new(gdk::ModifierType::empty()),
            last_cursor: Cell::new(None),
            pending_nav: Cell::new(None),
            last_alt_screen: Cell::new(None),
            pointer: Cell::new(None),
            app_scroll_fraction: Cell::new(0.0),
            last_cwd: RefCell::new(None),
            running: Cell::new(false),
            last_status: Cell::new(None),
            smear_enabled: Cell::new(config.cursor_smear),
            cursor_blink_enabled: Cell::new(config.cursor_blink),
            scroll_fraction: Cell::new(0.0),
            zoom_fraction: Cell::new(0.0),
            hovered_link: RefCell::new(None),
            last_hover_cell: Cell::new(None),
            context_popover: RefCell::new(None),
            paste_requests: PasteRequests::default(),
            split_available: Cell::new(false),
            hooks: RefCell::new(Hooks::default()),
            me: RefCell::new(Weak::new()),
        });
        *inner.me.borrow_mut() = Rc::downgrade(&inner);
        let pane = Self { inner };
        pane.wire_draw();
        pane.wire_input();
        pane.wire_drop();
        pane.wire_session();
        pane.wire_theme();
        pane.wire_scrollbar();
        pane.sync_scrollbar();
        pane.focus();
        pane
    }

    /// Pane identifier.
    pub fn id(&self) -> PaneId {
        self.inner.id
    }

    /// The widget to place in a split or a tab.
    pub fn widget(&self) -> &GtkBox {
        &self.inner.root
    }

    /// The drawing area that receives focus.
    pub fn area(&self) -> &DrawingArea {
        &self.inner.area
    }

    /// Registers the title callback (`OSC 0`/`OSC 2`).
    pub fn connect_title(&self, handler: impl Fn(PaneId, String) + 'static) {
        self.inner.hooks.borrow_mut().title = Some(Rc::new(handler));
    }

    /// Registers the directory callback (`OSC 7`).
    pub fn connect_cwd(&self, handler: impl Fn(PaneId, PathBuf) + 'static) {
        self.inner.hooks.borrow_mut().cwd = Some(Rc::new(handler));
    }

    /// Registers the focus callback.
    pub fn connect_focus(&self, handler: impl Fn(PaneId) + 'static) {
        self.inner.hooks.borrow_mut().focus = Some(Rc::new(handler));
    }

    /// Registers the command-running callback (`OSC 133` `C`/`D`).
    ///
    /// The handler receives the running flag and the last exit status, so a tab
    /// can show both "busy" and "failed".
    pub fn connect_running(&self, handler: impl Fn(PaneId, bool, Option<i32>) + 'static) {
        self.inner.hooks.borrow_mut().running = Some(Rc::new(handler));
    }

    /// Whether a command is running, per `OSC 133`.
    pub fn is_running(&self) -> bool {
        self.inner.session.borrow().prompts().is_running()
    }

    /// Exit status of the last finished command, per `OSC 133`.
    pub fn last_status(&self) -> Option<i32> {
        self.inner.session.borrow().prompts().last_status()
    }

    /// Registers the child-exit callback.
    pub fn connect_exited(&self, handler: impl Fn(PaneId) + 'static) {
        self.inner.hooks.borrow_mut().exited = Some(Rc::new(handler));
    }

    /// Registers the zoom callback (Ctrl + wheel).
    pub fn connect_zoom(&self, handler: impl Fn(PaneId, f64) + 'static) {
        self.inner.hooks.borrow_mut().zoom = Some(Rc::new(handler));
    }

    /// Registers the split callback (`true` for a vertical split).
    pub fn connect_split(&self, handler: impl Fn(PaneId, bool) + 'static) {
        self.inner.hooks.borrow_mut().split = Some(Rc::new(handler));
    }

    /// Registers the close-split callback.
    pub fn connect_close_split(&self, handler: impl Fn(PaneId) + 'static) {
        self.inner.hooks.borrow_mut().close_split = Some(Rc::new(handler));
    }

    /// Tells the pane whether its tab currently has more than one pane.
    pub fn set_split_available(&self, available: bool) {
        self.inner.split_available.set(available);
    }

    /// Zoom relative to the configured base size, in percent.
    pub fn zoom_percent(&self) -> f64 {
        self.inner.font_size.get() / self.inner.base_font_size.get().max(1.0) * 100.0
    }

    /// Directory the shell last reported.
    pub fn cwd(&self) -> Option<PathBuf> {
        self.inner.session.borrow().cwd().map(Path::to_path_buf)
    }

    /// Focuses the terminal.
    pub fn focus(&self) {
        self.inner.area.grab_focus();
    }

    /// Tells the window this pane holds focus, so the tab and `active_pane()`
    /// follow every interaction that moves GTK focus.
    fn notify_focus(&self) {
        if let Some(hook) = self.inner.hooks.borrow().focus.as_ref() {
            hook(self.inner.id);
        }
    }

    /// Whether this pane holds keyboard focus.
    pub fn is_focused(&self) -> bool {
        self.inner.area.has_focus()
    }

    /// The palette currently in effect.
    #[must_use]
    pub fn palette(&self) -> Palette {
        self.inner.palette.borrow().clone()
    }

    /// Current font size in points.
    pub fn font_size(&self) -> f64 {
        self.inner.font_size.get()
    }

    /// Changes the font size and resizes the grid to match.
    pub fn set_font_size(&self, size: f64) {
        let size = size.clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
        if (size - self.inner.font_size.get()).abs() < f64::EPSILON {
            return;
        }
        self.inner.font_size.set(size);
        self.clear_smear();
        self.inner.last_cursor.set(None);
        self.inner.pending_nav.set(None);
        let context = self.inner.area.create_pango_context();
        let family = self.inner.font_family.borrow().clone();
        self.inner
            .renderer
            .borrow_mut()
            .set_font(&context, &family, size);
        self.sync_grid();
        self.inner.area.queue_draw();
    }

    /// Applies one zoom step (`+1` or `-1`); `0.0` restores the configured size.
    pub fn zoom(&self, step: f64) {
        let target = if step == 0.0 {
            self.inner.base_font_size.get()
        } else {
            self.inner.font_size.get() + step
        };
        self.set_font_size(target);
    }

    /// Toggles the cursor comet.
    pub fn set_smear_enabled(&self, enabled: bool) {
        self.inner.smear_enabled.set(enabled);
        if !enabled {
            self.clear_smear();
            self.inner.pending_nav.set(None);
            self.inner.area.queue_draw();
        }
    }

    /// Applies a new font family without changing the current zoom size.
    pub fn set_font_family(&self, family: &str) {
        if self.inner.font_family.borrow().as_str() == family {
            return;
        }
        *self.inner.font_family.borrow_mut() = family.to_owned();
        self.clear_smear();
        self.inner.last_cursor.set(None);
        self.inner.pending_nav.set(None);
        let context = self.inner.area.create_pango_context();
        let size = self.inner.font_size.get();
        self.inner
            .renderer
            .borrow_mut()
            .set_font(&context, family, size);
        self.sync_grid();
        self.inner.area.queue_draw();
    }

    /// Applies the configured cursor shape live.
    pub fn set_cursor_shape(&self, shape: crate::config::CursorShape) {
        self.inner
            .session
            .borrow_mut()
            .set_cursor_shape_override(Some(engine_cursor_shape(shape)));
        self.inner.area.queue_draw();
    }

    /// Applies the blink preference live.
    pub fn set_cursor_blink(&self, enabled: bool) {
        if self.inner.cursor_blink_enabled.replace(enabled) == enabled {
            return;
        }
        if enabled {
            self.reset_blink();
        } else {
            self.stop_blink_timers();
            self.inner.blink_alpha.set(1.0);
            self.inner.area.queue_draw();
        }
    }

    /// Clears this pane's scrollback and visible screen.
    pub fn clear_scrollback(&self) {
        self.inner.session.borrow_mut().clear_scrollback();
        self.clear_smear();
        self.inner.last_cursor.set(None);
        self.inner.pending_nav.set(None);
        self.sync_scrollbar();
        self.inner.area.queue_draw();
    }

    /// Test hook: marks an active foreground command via `OSC 133`.
    #[cfg(test)]
    pub(crate) fn set_running_for_test(&self, running: bool) {
        use crate::osc::PromptMark;

        self.inner.session.borrow_mut().record_prompt(if running {
            PromptMark::OutputStart
        } else {
            PromptMark::Finished(Some(0))
        });
    }

    /// Recomputes the grid from the current widget size.
    pub fn sync_grid(&self) {
        self.sync_grid_for(
            f64::from(self.inner.area.width()),
            f64::from(self.inner.area.height()),
        );
    }

    /// Recomputes the grid for an explicit allocation.
    ///
    /// The draw function passes its own `width`/`height`, which are the only
    /// authoritative values: GTK4 exposes no size signal, and a widget that was
    /// just re-parented still reports its previous allocation through
    /// `Widget::width()`.
    fn sync_grid_for(&self, width: f64, height: f64) {
        if self.sync_grid_only(width, height) {
            self.sync_scrollbar();
        } else {
            // Output may still have grown history without changing grid dimensions.
            self.sync_scrollbar();
        }
    }

    /// Updates PTY grid dimensions when `width` and `height` are valid,
    /// returning `true` when the grid changed size.
    ///
    /// Safe to call from `DrawingArea::draw_func` because it never mutates
    /// sibling GTK widgets or triggers layout invalidation synchronously.
    fn sync_grid_only(&self, width: f64, height: f64) -> bool {
        // Re-parenting a pane (a split, a tab switch) transiently allocates it
        // at a pixel or two. Resizing to that grid would destroy the shell's
        // output, and growing back does not restore it, so small allocations
        // are ignored; the next real layout pass resizes normally.
        if width < MIN_GRID_PX || height < MIN_GRID_PX {
            return false;
        }
        let metrics = self.inner.renderer.borrow().metrics().clone();
        let size = metrics.grid(width, height);
        let mut session = self.inner.session.borrow_mut();
        let changed = session.columns() != size.columns || session.rows() != size.rows;
        if changed {
            session.resize(size);
        }
        drop(session);
        if changed {
            self.clear_smear();
            self.inner.last_cursor.set(None);
            self.inner.pending_nav.set(None);
            self.clear_hover();
        }
        changed
    }

    /// Schedules a deferred scrollbar update safely outside `draw_func`.
    fn schedule_scrollbar_sync(&self) {
        if self.inner.scrollbar_sync_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(&self.inner);
        glib::idle_add_local_once(move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.scrollbar_sync_queued.set(false);
            TerminalPane { inner }.sync_scrollbar();
        });
    }

    /// The pane's vertical scrollbar.
    pub fn scrollbar(&self) -> &Scrollbar {
        &self.inner.scrollbar
    }

    /// Mirrors the session's scrollback state into the adjustment.
    fn sync_scrollbar(&self) {
        let (history, rows, offset) = {
            let session = self.inner.session.borrow();
            (
                session.history_size(),
                session.rows(),
                session.display_offset(),
            )
        };
        let (upper, page_size) = scrollbar_range(history, rows);
        let visible = history > 0 && page_size < upper;
        // Compare the widget's own `visible` property, not `is_visible()`:
        // the latter is false while an ancestor (for example an inactive tab)
        // is unmapped, which would leave stale scrollbar state behind.
        if self.inner.scrollbar.get_visible() != visible {
            self.inner.scrollbar.set_visible(visible);
        }
        let value = value_for_offset(offset, history);
        self.inner.syncing_scrollbar.set(true);
        self.inner
            .adjustment
            .configure(value, 0.0, upper, 1.0, page_size.max(1.0), page_size);
        self.inner.syncing_scrollbar.set(false);
    }

    fn wire_scrollbar(&self) {
        let weak = Rc::downgrade(&self.inner);
        self.inner
            .adjustment
            .connect_value_changed(move |adjustment| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.syncing_scrollbar.get() {
                    return;
                }
                let pane = TerminalPane { inner };
                let (history, current) = {
                    let session = pane.inner.session.borrow();
                    (session.history_size(), session.display_offset())
                };
                let target = offset_for_value(adjustment.value(), history);
                let delta = i32::try_from(target).unwrap_or(i32::MAX)
                    - i32::try_from(current).unwrap_or(i32::MAX);
                if delta != 0 {
                    pane.clear_smear();
                    pane.inner.last_cursor.set(None);
                    pane.inner.pending_nav.set(None);
                    pane.inner.session.borrow_mut().scroll(delta);
                    pane.clear_hover();
                    pane.inner.area.queue_draw();
                    pane.sync_scrollbar();
                }
            });
    }

    /// Opens or closes the search bar.
    pub fn set_search_open(&self, open: bool) {
        if open {
            self.inner.search.borrow_mut().open();
        } else {
            self.inner.search.borrow_mut().close();
        }
        self.inner.area.queue_draw();
    }

    /// Updates the search query and refreshes the highlight.
    pub fn set_search_query(&self, query: &str) {
        let lines = self.inner.session.borrow().visible_lines();
        self.inner.search.borrow_mut().set_query(query, &lines);
        self.inner.area.queue_draw();
    }

    /// Selects the next search match.
    pub fn search_next(&self) {
        self.inner.search.borrow_mut().next_match();
        self.inner.area.queue_draw();
    }

    /// Selects the previous search match.
    pub fn search_previous(&self) {
        self.inner.search.borrow_mut().previous_match();
        self.inner.area.queue_draw();
    }

    /// Summary text for the search bar.
    pub fn search_summary(&self) -> String {
        self.inner.search.borrow().summary()
    }

    /// Scrolls to the previous or next `OSC 133` prompt.
    pub fn jump_prompt(&self, forward: bool) {
        let delta = self.inner.session.borrow().prompt_scroll_delta(forward);
        if let Some(delta) = delta
            && delta != 0
        {
            self.clear_smear();
            self.inner.last_cursor.set(None);
            self.inner.pending_nav.set(None);
            self.inner.session.borrow_mut().scroll(delta);
            self.clear_hover();
            self.sync_scrollbar();
            self.inner.area.queue_draw();
        }
    }

    /// Selection text, trimmed and non-empty, ready for a clipboard write.
    fn selection_for_clipboard(&self) -> Option<String> {
        let mut text = self.inner.session.borrow().selection_text()?;
        let end = text.trim_end().len();
        if end == 0 {
            return None;
        }
        text.truncate(end);
        Some(text)
    }

    /// Complete the selection request before returning to the caller. A flush
    /// only queues bytes on the socket. If a focus change overtakes them,
    /// Wayland rejects the copy while GTK still has the local text.
    fn publish_clipboard_text(&self, target: ClipboardTarget, path: &str, text: &str) {
        trace_clipboard("publish", target, path, || {
            format!("marker={}", clipboard_marker(text))
        });
        match target {
            ClipboardTarget::Clipboard => self.inner.area.clipboard().set_text(text),
            ClipboardTarget::Primary => self.inner.area.primary_clipboard().set_text(text),
        }
        self.inner.area.display().sync();
    }

    /// Copies the selection to `CLIPBOARD` (explicit `Copy`).
    pub fn copy_selection(&self) {
        if let Some(text) = self.selection_for_clipboard() {
            self.publish_clipboard_text(ClipboardTarget::Clipboard, "explicit-copy", &text);
        }
    }

    /// A completed drag publishes `PRIMARY` only, once, on release. Explicit
    /// Copy remains the only terminal writer of `CLIPBOARD`.
    fn copy_drag_selection(&self) {
        if let Some(text) = self.selection_for_clipboard() {
            self.publish_clipboard_text(ClipboardTarget::Primary, "drag-release", &text);
        }
    }

    /// Whether a non-empty selection exists in this pane.
    pub fn has_selection(&self) -> bool {
        self.selection_for_clipboard().is_some()
    }

    /// Writes `text` to the shell, bracketed when the program asked for it.
    fn write_pasted(inner: &Inner, text: &str) {
        // Bracketed paste keeps the shell from executing each line as it
        // arrives, and from treating a newline inside a quote as Enter.
        let bracketed = inner
            .session
            .borrow()
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        let bytes = paste_bytes(text, bracketed);
        inner.session.borrow_mut().write(&bytes);
        inner.area.queue_draw();
    }

    /// Pastes the clipboard into the shell.
    ///
    /// Copied files (`GdkFileList` / `text/uri-list`) become shell-quoted
    /// paths; everything else is pasted verbatim.
    pub fn paste(&self) {
        const TARGET: ClipboardTarget = ClipboardTarget::Clipboard;
        const PATH: &str = "paste";
        let generation = self.inner.paste_requests.begin(TARGET);
        trace_clipboard("paste-request", TARGET, PATH, || {
            format!("gen={generation}")
        });
        let weak = Rc::downgrade(&self.inner);
        // Let the display dispatch pending selection events and GTK finish
        // normal-priority idle work before we snapshot the offer.
        glib::idle_add_local_full(glib::Priority::LOW, move || {
            if let Some(inner) = weak.upgrade() {
                if inner.paste_requests.is_current(TARGET, generation) {
                    Self { inner }.read_paste(generation);
                } else {
                    trace_clipboard("supersede", TARGET, PATH, || {
                        format!("gen={generation} reason=generation-superseded stage=idle")
                    });
                }
            }
            ControlFlow::Break
        });
    }

    fn read_paste(&self, generation: u64) {
        const TARGET: ClipboardTarget = ClipboardTarget::Clipboard;
        const PATH: &str = "paste";
        let weak = Rc::downgrade(&self.inner);
        let clipboard = self.inner.area.clipboard();
        let offer = PasteOffer::watch(&clipboard, TARGET, PATH, generation);
        let formats = clipboard.formats();
        let has_files = formats.contains_type(gdk::FileList::static_type())
            || formats.contain_mime_type("text/uri-list");
        trace_clipboard("read-start", TARGET, PATH, || {
            format!("gen={generation} has_files={has_files}")
        });
        let read_text = {
            let offer = offer.clone();
            let weak = weak.clone();
            let clipboard = clipboard.clone();
            move || {
                let weak = weak.clone();
                let clipboard = clipboard.clone();
                let offer = offer.clone();
                clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
                    let Ok(Some(text)) = result else {
                        trace_clipboard("read-empty", TARGET, PATH, || {
                            format!("gen={generation}")
                        });
                        return;
                    };
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    if offer.stale.get() || !inner.paste_requests.is_current(TARGET, generation) {
                        trace_clipboard("supersede", TARGET, PATH, || {
                            let reason = if offer.stale.get() {
                                "offer-changed"
                            } else {
                                "generation-superseded"
                            };
                            format!(
                                "gen={generation} reason={reason} marker={}",
                                clipboard_marker(text.as_str())
                            )
                        });
                        return;
                    }
                    trace_clipboard("read-result", TARGET, PATH, || {
                        format!(
                            "gen={generation} marker={}",
                            clipboard_marker(text.as_str())
                        )
                    });
                    let text = text_to_paste(text.as_str());
                    Self::write_pasted(&inner, &text);
                });
            }
        };
        if !has_files {
            read_text();
            return;
        }
        clipboard.read_value_async(
            gdk::FileList::static_type(),
            glib::Priority::DEFAULT,
            None::<&gio::Cancellable>,
            move |result| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if offer.stale.get() || !inner.paste_requests.is_current(TARGET, generation) {
                    trace_clipboard("supersede", TARGET, PATH, || {
                        let reason = if offer.stale.get() {
                            "offer-changed"
                        } else {
                            "generation-superseded"
                        };
                        format!("gen={generation} reason={reason} stage=file-list")
                    });
                    return;
                }
                let paths = result
                    .ok()
                    .and_then(|value| value.get::<gdk::FileList>().ok())
                    .map(|list| files_to_paths(&list.files()))
                    .unwrap_or_default();
                if paths.is_empty() {
                    read_text();
                } else {
                    let text = format_dropped_paths(&paths);
                    trace_clipboard("read-result", TARGET, PATH, || {
                        format!(
                            "gen={generation} marker={}",
                            clipboard_marker(&text)
                        )
                    });
                    Self::write_pasted(&inner, &text);
                }
            },
        );
    }

    /// Accepts files and text dropped onto the terminal.
    fn wire_drop(&self) {
        let target = gtk::DropTarget::new(glib::Type::INVALID, gdk::DragAction::COPY);
        target.set_types(&[gdk::FileList::static_type(), String::static_type()]);
        let weak = Rc::downgrade(&self.inner);
        target.connect_drop(move |_, value, _, _| {
            let Some(inner) = weak.upgrade() else {
                return false;
            };
            let text = if let Ok(list) = value.get::<gdk::FileList>() {
                let paths = files_to_paths(&list.files());
                if paths.is_empty() {
                    return false;
                }
                format_dropped_paths(&paths)
            } else if let Ok(text) = value.get::<String>() {
                text_to_paste(&text)
            } else {
                return false;
            };
            Self::write_pasted(&inner, &text);
            inner.area.grab_focus();
            TerminalPane { inner }.notify_focus();
            true
        });
        self.inner.area.add_controller(target);
    }

    /// Pastes the primary selection (middle click).
    fn paste_primary(&self) {
        const TARGET: ClipboardTarget = ClipboardTarget::Primary;
        const PATH: &str = "paste-primary";
        let generation = self.inner.paste_requests.begin(TARGET);
        trace_clipboard("paste-request", TARGET, PATH, || {
            format!("gen={generation}")
        });
        let weak = Rc::downgrade(&self.inner);
        let clipboard = self.inner.area.primary_clipboard();
        let offer = PasteOffer::watch(&clipboard, TARGET, PATH, generation);
        trace_clipboard("read-start", TARGET, PATH, || format!("gen={generation}"));
        clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
            let Ok(Some(text)) = result else {
                trace_clipboard("read-empty", TARGET, PATH, || format!("gen={generation}"));
                return;
            };
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if offer.stale.get() || !inner.paste_requests.is_current(TARGET, generation) {
                trace_clipboard("supersede", TARGET, PATH, || {
                    let reason = if offer.stale.get() {
                        "offer-changed"
                    } else {
                        "generation-superseded"
                    };
                    format!(
                        "gen={generation} reason={reason} marker={}",
                        clipboard_marker(text.as_str())
                    )
                });
                return;
            }
            trace_clipboard("read-result", TARGET, PATH, || {
                format!(
                    "gen={generation} marker={}",
                    clipboard_marker(text.as_str())
                )
            });
            Self::write_pasted(&inner, text.as_str());
        });
    }

    /// Palette derived from the current appearance.
    fn palette_for(theme: &ThemeManager) -> Palette {
        Palette::for_theme(
            theme.is_dark(),
            theme.accent(),
            theme.tinted_surfaces(),
            theme.surface_mode(),
            theme.glass_opacity(),
        )
    }

    fn wire_draw(&self) {
        let weak = Rc::downgrade(&self.inner);
        self.inner
            .area
            .set_draw_func(move |area, cr, width, height| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                draw(&inner, area, cr, width, height);
            });
    }

    fn wire_input(&self) {
        // One capture-phase controller: it samples pointer modifiers, owns the
        // input method, and encodes keys the IM did not consume.
        let im = IMMulticontext::new();
        im.set_client_widget(Some(&self.inner.area));
        im.set_use_preedit(false);
        {
            let weak = Rc::downgrade(&self.inner);
            im.connect_commit(move |_, text| {
                if let Some(inner) = weak.upgrade() {
                    let pane = TerminalPane { inner };
                    pane.scroll_to_bottom();
                    pane.inner.pending_nav.set(None);
                    pane.inner.session.borrow_mut().write(text.as_bytes());
                    pane.reset_blink();
                    pane.after_input();
                }
            });
        }

        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let weak = Rc::downgrade(&self.inner);
            let im = im.clone();
            events.connect_event(move |_, event| {
                let Some(inner) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                match event.event_type() {
                    gdk::EventType::KeyPress => {
                        inner.modifiers.set(event.modifier_state());
                        // The input method gets first refusal: dead keys and
                        // IME composition must never be bypassed.
                        if im.filter_keypress(event) {
                            return glib::Propagation::Stop;
                        }
                        let Some(key_event) = event.downcast_ref::<gdk::KeyEvent>() else {
                            return glib::Propagation::Proceed;
                        };
                        TerminalPane { inner }.on_key(key_event.keyval(), event.modifier_state())
                    }
                    _ => {
                        inner.modifiers.set(event.modifier_state());
                        glib::Propagation::Proceed
                    }
                }
            });
        }
        self.inner.area.add_controller(events);

        // The input method follows widget focus, so dead keys compose only
        // while this pane receives text.
        let focus = gtk::EventControllerFocus::new();
        {
            let im = im.clone();
            focus.connect_enter(move |_| im.focus_in());
        }
        {
            let im = im.clone();
            focus.connect_leave(move |_| im.focus_out());
        }
        {
            let weak = Rc::downgrade(&self.inner);
            focus.connect_enter(move |_| {
                if let Some(inner) = weak.upgrade() {
                    TerminalPane { inner }.on_focus_in();
                }
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            focus.connect_leave(move |_| {
                if let Some(inner) = weak.upgrade() {
                    TerminalPane { inner }.on_focus_leave();
                }
            });
        }
        self.inner.area.add_controller(focus);

        {
            let weak = Rc::downgrade(&self.inner);
            self.inner.area.connect_unmap(move |_| {
                if let Some(inner) = weak.upgrade() {
                    TerminalPane { inner }.on_focus_leave();
                }
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            self.inner.area.connect_map(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let pane = TerminalPane { inner };
                    if pane.inner.area.has_focus() {
                        pane.reset_blink();
                    } else {
                        pane.sync_blink_activity();
                    }
                }
            });
        }

        self.wire_pointer();
        self.wire_scroll();
    }

    fn on_key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        self.notify_focus();
        let mode = self.inner.session.borrow().mode();
        let modifiers = Modifiers::from_gdk(state);
        match keys::encode(key, key.to_unicode(), modifiers, mode) {
            Some(bytes) => {
                self.scroll_to_bottom();
                if is_navigation_key(key) || is_word_jump(key, modifiers) {
                    self.inner.pending_nav.set(Some(PendingNav {
                        at: Instant::now(),
                        origin: self.cursor_rect(),
                    }));
                } else {
                    self.inner.pending_nav.set(None);
                }
                self.inner.session.borrow_mut().write(&bytes);
                self.reset_blink();
                self.after_input();
                glib::Propagation::Stop
            }
            None => glib::Propagation::Proceed,
        }
    }

    /// Scrolls straight back to the live prompt (`display_offset == 0`) when
    /// the user types while inspecting scrollback history.
    fn scroll_to_bottom(&self) {
        let offset = self.inner.session.borrow().display_offset();
        if offset == 0 {
            return;
        }
        self.clear_smear();
        self.inner.last_cursor.set(None);
        self.inner.pending_nav.set(None);
        self.inner
            .session
            .borrow_mut()
            .scroll(-i32::try_from(offset).unwrap_or(i32::MAX));
        self.clear_hover();
        self.sync_scrollbar();
    }

    /// Repaints after input or PTY output and animates explicit navigation
    /// jumps once the engine cursor has actually moved.
    fn after_input(&self) {
        let (alternate, offset) = {
            let session = self.inner.session.borrow();
            (
                session.mode().contains(TermMode::ALT_SCREEN),
                session.display_offset(),
            )
        };
        let screen_changed = self
            .inner
            .last_alt_screen
            .replace(Some(alternate))
            .is_some_and(|previous| previous != alternate);
        let current = self.cursor_rect();
        let previous = self.inner.last_cursor.replace(current);
        let cursor = self.inner.session.borrow().cursor();
        let position = (cursor.column, cursor.row);
        let moved = self.inner.last_blink_cursor.replace(Some(position)) != Some(position);
        if moved {
            self.reset_blink();
        } else {
            self.sync_blink_activity();
        }

        let fresh_pending = self
            .inner
            .pending_nav
            .get()
            .filter(|pending| pending.at.elapsed() <= NAV_PENDING_WINDOW);
        if self.inner.pending_nav.get().is_some() && fresh_pending.is_none() {
            self.inner.pending_nav.set(None);
        }

        if screen_changed || alternate || offset != 0 || current.is_none() {
            // Screen swaps, fullscreen repaint steps, scrollback, and a hidden
            // cursor all leave the coordinate system of the trail.
            self.clear_smear();
            self.inner.pending_nav.set(None);
            self.clear_hover();
        } else {
            let cursor_changed = match (previous, current) {
                (Some(a), Some(b)) => {
                    (a.x - b.x).abs() > 0.01
                        || (a.y - b.y).abs() > 0.01
                        || (a.width - b.width).abs() > 0.01
                        || (a.height - b.height).abs() > 0.01
                }
                (None, Some(_)) => true,
                _ => false,
            };
            if cursor_changed {
                if let Some(pending) = fresh_pending {
                    // Keep the marker live: a click or held navigation burst
                    // can arrive as several small PTY cursor updates.
                    if let Some(current) = current {
                        let origin = pending.origin.or(previous);
                        if let Some(origin) = origin {
                            if should_animate(origin, current) {
                                self.start_smear(origin, current);
                            } else {
                                self.clear_smear();
                            }
                        } else {
                            self.clear_smear();
                        }
                    } else {
                        self.clear_smear();
                    }
                } else {
                    // Ordinary typing, output scrolling, or an application
                    // repaint step must not leave a persistent trail behind.
                    self.clear_smear();
                }
            }
        }
        self.inner.area.queue_draw();
    }

    /// Drops cached hover state after the grid, viewport offset, or screen changes.
    fn clear_hover(&self) {
        self.inner.last_hover_cell.set(None);
        if self.inner.hovered_link.borrow_mut().take().is_some() {
            self.inner.area.set_cursor_from_name(Some("text"));
            self.inner.area.queue_draw();
        }
    }

    /// Resets the cursor blink to a solid hold starting now.
    fn reset_blink(&self) {
        self.stop_blink_timers();
        self.inner.blink_start.set(Instant::now());
        self.inner.blink_alpha.set(1.0);
        self.schedule_blink_from_phase(BlinkPhase::default());
        self.inner.area.queue_draw();
    }

    fn on_focus_in(&self) {
        self.reset_blink();
    }

    fn on_focus_leave(&self) {
        self.stop_blink_timers();
        self.clear_smear();
        self.inner.pending_nav.set(None);
        self.inner.blink_alpha.set(1.0);
        self.inner.area.queue_draw();
    }

    fn blink_active(&self) -> bool {
        if !self.inner.cursor_blink_enabled.get() || !self.inner.area.has_focus() {
            return false;
        }
        self.inner.session.borrow().cursor().shape != EngineCursorShape::Hidden
    }

    fn blink_phase(&self) -> BlinkPhase {
        BlinkPhase::after(self.inner.blink_start.get().elapsed().as_secs_f64() * 1000.0)
    }

    /// Stops any blink frame clock or timer and invalidates callbacks.
    fn stop_blink_timers(&self) {
        self.inner
            .blink_generation
            .set(self.inner.blink_generation.get().wrapping_add(1));
        if let Some(id) = self.inner.blink_tick.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.inner.blink_timeout.borrow_mut().take() {
            id.remove();
        }
    }

    /// Ensures the blink timers match focus/visibility/cursor movement.
    fn sync_blink_activity(&self) {
        if !self.blink_active() {
            if self.inner.blink_tick.borrow().is_some()
                || self.inner.blink_timeout.borrow().is_some()
                || self.inner.blink_alpha.get() != 1.0
            {
                self.stop_blink_timers();
                if (self.inner.blink_alpha.replace(1.0) - 1.0).abs() > 1e-9 {
                    self.inner.area.queue_draw();
                }
            }
            return;
        }
        if self.inner.blink_tick.borrow().is_some() || self.inner.blink_timeout.borrow().is_some() {
            return;
        }
        self.blink_advance_now();
    }

    /// Updates alpha from the current phase and schedules the next change.
    fn blink_advance_now(&self) {
        let phase = self.blink_phase();
        let alpha = phase.alpha();
        if (self.inner.blink_alpha.replace(alpha) - alpha).abs() > 1e-6 {
            self.inner.area.queue_draw();
        }
        self.schedule_blink_from_phase(phase);
    }

    fn schedule_blink_from_phase(&self, phase: BlinkPhase) {
        if !self.blink_active() {
            return;
        }
        if phase.fading() {
            self.start_blink_tick();
        } else {
            self.schedule_blink_timeout(phase.next_change_ms());
        }
    }

    fn schedule_blink_timeout(&self, delay_ms: f64) {
        if let Some(old) = self.inner.blink_timeout.borrow_mut().take() {
            old.remove();
        }
        let delay = delay_ms.max(1.0).ceil() as u64;
        let generation = self.inner.blink_generation.get();
        let weak = Rc::downgrade(&self.inner);
        let id = glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.blink_generation.get() != generation {
                return;
            }
            inner.blink_timeout.borrow_mut().take();
            TerminalPane { inner }.on_blink_transition();
        });
        *self.inner.blink_timeout.borrow_mut() = Some(id);
    }

    fn on_blink_transition(&self) {
        if !self.blink_active() {
            self.stop_blink_timers();
            if (self.inner.blink_alpha.replace(1.0) - 1.0).abs() > 1e-9 {
                self.inner.area.queue_draw();
            }
            return;
        }
        self.blink_advance_now();
    }

    fn start_blink_tick(&self) {
        if self.inner.blink_tick.borrow().is_some() {
            return;
        }
        let generation = self.inner.blink_generation.get();
        let weak = Rc::downgrade(&self.inner);
        let id = self.inner.area.add_tick_callback(move |area, _clock| {
            let Some(inner) = weak.upgrade() else {
                return ControlFlow::Break;
            };
            if inner.blink_generation.get() != generation {
                return ControlFlow::Break;
            }
            let pane = TerminalPane { inner };
            if !pane.blink_active() {
                pane.inner.blink_tick.borrow_mut().take();
                pane.inner.blink_alpha.set(1.0);
                area.queue_draw();
                return ControlFlow::Break;
            }
            let phase = pane.blink_phase();
            pane.inner.blink_alpha.set(phase.alpha());
            area.queue_draw();
            if !phase.fading() {
                pane.inner.blink_tick.borrow_mut().take();
                if pane.blink_active() {
                    pane.schedule_blink_timeout(phase.next_change_ms());
                }
                return ControlFlow::Break;
            }
            ControlFlow::Continue
        });
        *self.inner.blink_tick.borrow_mut() = Some(id);
    }

    fn wire_pointer(&self) {
        let click = gtk::GestureClick::new();
        click.set_button(0);
        {
            let weak = Rc::downgrade(&self.inner);
            click.connect_pressed(move |gesture, _, x, y| {
                if let Some(inner) = weak.upgrade() {
                    TerminalPane { inner }.on_press(gesture.current_button(), x, y);
                }
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            click.connect_released(move |gesture, _, x, y| {
                if let Some(inner) = weak.upgrade() {
                    TerminalPane { inner }.on_release(gesture.current_button(), x, y);
                }
            });
        }
        self.inner.area.add_controller(click);

        let motion = gtk::EventControllerMotion::new();
        {
            let weak = Rc::downgrade(&self.inner);
            motion.connect_enter(move |_, x, y| {
                if let Some(inner) = weak.upgrade() {
                    inner.pointer.set(Some((x, y)));
                }
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            motion.connect_motion(move |_, x, y| {
                if let Some(inner) = weak.upgrade() {
                    TerminalPane { inner }.on_motion(x, y);
                }
            });
        }
        {
            let weak = Rc::downgrade(&self.inner);
            motion.connect_leave(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.pointer.set(None);
                let pane = TerminalPane { inner };
                pane.clear_hover();
            });
        }
        self.inner.area.add_controller(motion);
    }

    fn wire_scroll(&self) {
        // Both flags: a wheel notch arrives as a whole unit, a touchpad as a
        // fraction, and `on_scroll` tells them apart.
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        {
            let weak = Rc::downgrade(&self.inner);
            scroll.connect_scroll(move |controller, _dx, dy| {
                let Some(inner) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let state = controller.current_event_state();
                inner.modifiers.set(state);
                let pane = TerminalPane { inner };
                // Ctrl + wheel/touchpad zooms, matching the header buttons and
                // the keyboard shortcuts; the shell never sees the wheel.
                if state.contains(gdk::ModifierType::CONTROL_MASK) {
                    let accumulated = pane.inner.zoom_fraction.get() + dy;
                    let whole = accumulated.trunc();
                    pane.inner.zoom_fraction.set(accumulated - whole);
                    if whole != 0.0 {
                        pane.notify_focus();
                        pane.zoom(-whole.signum());
                        if let Some(hook) = pane.inner.hooks.borrow().zoom.as_ref() {
                            hook(pane.inner.id, pane.font_size());
                        }
                    }
                    return glib::Propagation::Stop;
                }
                pane.on_scroll(dy)
            });
        }
        self.inner.area.add_controller(scroll);
    }

    fn wire_session(&self) {
        // PTY output: one future per pane, event driven, no polling.
        let data = self.inner.session.borrow().data_receiver();
        let recycle = self.inner.session.borrow().recycle_sender();
        let weak = Rc::downgrade(&self.inner);
        glib::spawn_future_local(async move {
            while let Ok(chunk) = data.recv().await {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                inner.session.borrow_mut().feed(&chunk);
                let _ = recycle.try_send(chunk);
                let pane = TerminalPane { inner };
                pane.sync_grid();
                pane.on_pane_output();
            }
        });

        let events = self.inner.session.borrow().events();
        let weak = Rc::downgrade(&self.inner);
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                TerminalPane { inner }.on_event(event);
            }
        });
    }

    fn on_event(&self, event: SessionEvent) {
        match event {
            SessionEvent::Title(title) => {
                if let Some(hook) = self.inner.hooks.borrow().title.as_ref() {
                    hook(self.inner.id, title);
                }
            }
            SessionEvent::ClipboardStore(kind, text) => {
                self.publish_clipboard_text(clipboard_target(kind), "osc52-store", &text);
            }
            SessionEvent::Bell => self.inner.area.queue_draw(),
            SessionEvent::Exited => {
                self.inner.session.borrow_mut().mark_exited();
                if let Some(hook) = self.inner.hooks.borrow().exited.as_ref() {
                    hook(self.inner.id);
                }
            }
        }
        self.inner.area.queue_draw();
    }

    /// Reports a directory change and repaints after PTY output.
    fn on_pane_output(&self) {
        // `OSC 133` also says whether a command is still running, which the tab
        // strip shows as a live indicator.
        let (running, status) = {
            let session = self.inner.session.borrow();
            let prompts = session.prompts();
            (prompts.is_running(), prompts.last_status())
        };
        let changed = self.inner.running.replace(running) != running
            || self.inner.last_status.get() != status;
        self.inner.last_status.set(status);
        if changed && let Some(hook) = self.inner.hooks.borrow().running.as_ref() {
            hook(self.inner.id, running, status);
        }

        let cwd = self.cwd();
        let changed = match (&cwd, self.inner.last_cwd.borrow().as_ref()) {
            (Some(new), Some(old)) => new != old,
            (Some(_), None) => true,
            _ => false,
        };
        if changed {
            *self.inner.last_cwd.borrow_mut() = cwd.clone();
            if let Some(hook) = self.inner.hooks.borrow().cwd.as_ref()
                && let Some(cwd) = cwd
            {
                hook(self.inner.id, cwd);
            }
        }
        self.clear_hover();
        self.after_input();
    }

    fn wire_theme(&self) {
        let weak = Rc::downgrade(&self.inner);
        self.inner.theme.connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                TerminalPane { inner }.reload_palette();
            }
        });
        let weak = Rc::downgrade(&self.inner);
        self.inner.theme.connect_appearance_changed(move || {
            if let Some(inner) = weak.upgrade() {
                TerminalPane { inner }.reload_palette();
            }
        });
    }

    fn reload_palette(&self) {
        *self.inner.palette.borrow_mut() = Self::palette_for(&self.inner.theme);
        self.inner.renderer.borrow_mut().invalidate();
        self.inner.area.queue_draw();
    }

    fn modifiers(&self) -> mouse::Modifiers {
        Modifiers::from_gdk(self.inner.modifiers.get()).into_mouse()
    }

    fn current_modifiers(&self) -> gdk::ModifierType {
        self.inner.modifiers.get()
    }

    fn on_press(&self, button: u32, x: f64, y: f64) {
        self.inner.pointer.set(Some((x, y)));
        self.inner.area.grab_focus();
        self.notify_focus();
        if button == gdk::BUTTON_MIDDLE {
            self.paste_primary();
            return;
        }
        if button == gdk::BUTTON_SECONDARY {
            let mode = self.inner.session.borrow().mode();
            let reporting = mouse::mouse_reporting(mode);
            let shift = self
                .current_modifiers()
                .contains(gdk::ModifierType::SHIFT_MASK);
            if !reporting || shift {
                self.inner.drag.borrow_mut().terminal_button = Some(gdk::BUTTON_SECONDARY);
                self.show_context_menu(x, y);
            } else {
                self.inner.drag.borrow_mut().terminal_button = None;
                let (row, column) = self.cell_at(x, y);
                let sequence =
                    mouse::mouse_report(mode, Button::Right, column, row, true, self.modifiers());
                self.inner.session.borrow_mut().write(sequence.as_bytes());
            }
            return;
        }
        if button != gdk::BUTTON_PRIMARY {
            return;
        }

        let metrics = self.inner.renderer.borrow().metrics().clone();
        let (row, column, side) = {
            let session = self.inner.session.borrow();
            cell_and_side_at(&metrics, x, y, session.columns(), session.rows())
        };
        let ctrl = self
            .current_modifiers()
            .contains(gdk::ModifierType::CONTROL_MASK);
        // Ctrl+click on a recognized link is a terminal gesture: consume the
        // press here so a mouse-reporting TUI never sees it, then open the
        // target on release if the pointer did not drag.
        if ctrl && self.link_at(row, column).is_some() {
            *self.inner.drag.borrow_mut() = DragState {
                pressed: true,
                start: (x, y),
                moved: false,
                terminal_button: Some(gdk::BUTTON_PRIMARY),
            };
            self.inner.area.queue_draw();
            return;
        }
        let mode = self.inner.session.borrow().mode();
        let reporting = mouse::mouse_reporting(mode);
        if reporting {
            let sequence =
                mouse::mouse_report(mode, Button::Left, column, row, true, self.modifiers());
            self.inner.session.borrow_mut().write(sequence.as_bytes());
        } else {
            self.inner
                .session
                .borrow_mut()
                .start_selection(row, column, side);
        }
        *self.inner.drag.borrow_mut() = DragState {
            pressed: true,
            start: (x, y),
            moved: false,
            terminal_button: None,
        };
        self.inner.area.queue_draw();
    }

    fn on_motion(&self, x: f64, y: f64) {
        self.inner.pointer.set(Some((x, y)));
        let metrics = self.inner.renderer.borrow().metrics().clone();
        let (row, column, side) = {
            let session = self.inner.session.borrow();
            cell_and_side_at(&metrics, x, y, session.columns(), session.rows())
        };
        let cell = (row, column);
        if self.inner.last_hover_cell.get() != Some(cell) {
            self.inner.last_hover_cell.set(Some(cell));
            let hovered = self.link_at(row, column);
            let changed = *self.inner.hovered_link.borrow() != hovered;
            if changed {
                self.inner
                    .area
                    .set_cursor_from_name(Some(if hovered.is_some() { "pointer" } else { "text" }));
                *self.inner.hovered_link.borrow_mut() = hovered;
                self.inner.area.queue_draw();
            }
        }
        let (pressed, terminal_owned) = {
            let mut drag = self.inner.drag.borrow_mut();
            if !drag.pressed {
                (false, false)
            } else {
                drag.track(x, y);
                (true, drag.terminal_button.is_some())
            }
        };
        if !pressed {
            return;
        }
        // A terminal-owned gesture never leaks motion into the TUI.
        if terminal_owned {
            return;
        }
        let mode = self.inner.session.borrow().mode();
        if mouse::mouse_reporting(mode) {
            let sequence = mouse::mouse_motion_report(
                mode,
                column,
                row,
                Some(Button::Left),
                self.modifiers(),
            );
            self.inner.session.borrow_mut().write(sequence.as_bytes());
        } else if self.inner.drag.borrow().moved {
            self.inner
                .session
                .borrow_mut()
                .extend_selection(row, column, side);
            self.inner.area.queue_draw();
        }
    }

    fn on_release(&self, button: u32, x: f64, y: f64) {
        let mode = self.inner.session.borrow().mode();
        let reporting = mouse::mouse_reporting(mode);
        let metrics = self.inner.renderer.borrow().metrics().clone();
        let (row, column, side) = {
            let session = self.inner.session.borrow();
            cell_and_side_at(&metrics, x, y, session.columns(), session.rows())
        };
        if button == gdk::BUTTON_SECONDARY {
            let consumed = {
                let mut drag = self.inner.drag.borrow_mut();
                if drag.terminal_button == Some(gdk::BUTTON_SECONDARY) {
                    drag.terminal_button = None;
                    true
                } else {
                    false
                }
            };
            if consumed {
                return;
            }
            if reporting {
                let sequence =
                    mouse::mouse_report(mode, Button::Right, column, row, false, self.modifiers());
                self.inner.session.borrow_mut().write(sequence.as_bytes());
            }
            return;
        }
        if button != gdk::BUTTON_PRIMARY {
            return;
        }

        let mut drag = std::mem::take(&mut *self.inner.drag.borrow_mut());
        // Motion can be coalesced. The release has the final coordinates.
        drag.track(x, y);
        let state = self.current_modifiers();
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = state.contains(gdk::ModifierType::ALT_MASK);

        // A Ctrl+click link activation owns both press and release. Even a
        // mouse-reporting TUI must not see the release.
        if drag.terminal_button == Some(gdk::BUTTON_PRIMARY) {
            if ctrl && !drag.moved {
                if let Some(span) = self.link_at(row, column) {
                    self.open_link(&span.target);
                    self.inner.session.borrow_mut().clear_selection();
                }
            }
            self.inner.area.queue_draw();
            return;
        }
        if reporting {
            let sequence =
                mouse::mouse_report(mode, Button::Left, column, row, false, self.modifiers());
            self.inner.session.borrow_mut().write(sequence.as_bytes());
        }
        if !drag.pressed {
            return;
        }

        // Ctrl+Click on a link opens it before any cursor logic runs.
        if ctrl && !drag.moved {
            if let Some(span) = self.link_at(row, column) {
                self.open_link(&span.target);
                self.inner.session.borrow_mut().clear_selection();
                self.inner.area.queue_draw();
                return;
            }
        }

        let (cursor, columns, wrapped, prompt_start_line, running, app_cursor) = {
            let session = self.inner.session.borrow();
            let cursor = session.cursor();
            let wrapped = row != cursor.row && session.same_wrapped_line(cursor.row, row);
            (
                cursor,
                session.columns(),
                wrapped,
                session.prompt_start_line(),
                session.prompts().is_running(),
                session.mode().contains(TermMode::APP_CURSOR),
            )
        };
        let action = mouse::plan_click(ClickContext {
            cursor_column: cursor.column,
            cursor_line: i32::try_from(cursor.row).unwrap_or(i32::MAX),
            column,
            line: i32::try_from(row).unwrap_or(i32::MAX),
            columns,
            wrapped,
            prompt_start_line,
            running,
            alt,
            dragged: drag.moved,
            mouse_reporting: reporting,
            ctrl,
        });

        match action {
            ClickAction::MoveCursor { delta } => {
                let origin = self.cursor_rect();
                self.inner
                    .session
                    .borrow_mut()
                    .write(mouse::arrow_sequence(delta).as_bytes());
                self.inner.session.borrow_mut().clear_selection();
                // The engine cursor only moves once the shell answers; let
                // the PTY-confirmed update drive the smear.
                self.inner.pending_nav.set(Some(PendingNav {
                    at: Instant::now(),
                    origin,
                }));
                self.reset_blink();
                self.inner.area.queue_draw();
            }
            ClickAction::MoveCursorLines {
                row_delta,
                column_delta,
            } => {
                let origin = self.cursor_rect();
                let sequence = mouse::move_cursor_sequence(row_delta, column_delta, app_cursor);
                self.inner.session.borrow_mut().write(sequence.as_bytes());
                self.inner.session.borrow_mut().clear_selection();
                self.inner.pending_nav.set(Some(PendingNav {
                    at: Instant::now(),
                    origin,
                }));
                self.reset_blink();
                self.inner.area.queue_draw();
            }
            ClickAction::Select => {
                if drag.moved {
                    self.inner.session.borrow_mut().extend_selection(row, column, side);
                    self.inner.area.queue_draw();
                    self.copy_drag_selection();
                }
            }
            ClickAction::Forward | ClickAction::Ignore => {}
        }
    }

    fn pointer_cell(&self) -> (usize, usize) {
        let metrics = self.inner.renderer.borrow().metrics().clone();
        let (x, y) = self.inner.pointer.get().unwrap_or((0.0, 0.0));
        let session = self.inner.session.borrow();
        let (row, column, _) = cell_and_side_at(&metrics, x, y, session.columns(), session.rows());
        (row, column)
    }

    fn on_scroll(&self, dy: f64) -> glib::Propagation {
        if dy == 0.0 {
            return glib::Propagation::Proceed;
        }
        let mode = self.inner.session.borrow().mode();
        if mouse::mouse_reporting(mode) {
            // An application that owns the mouse gets wheel reports; this is
            // what makes `htop`, Codex, and `less` scroll their own content.
            // Coalesce fractional touchpad samples into whole wheel notches so
            // the application is not flooded.
            let mut fraction = self.inner.app_scroll_fraction.get();
            let notches = scroll_notches(dy, &mut fraction);
            self.inner.app_scroll_fraction.set(fraction);
            if notches == 0 {
                return glib::Propagation::Stop;
            }
            let (row, column) = self.pointer_cell();
            let button = if notches > 0 {
                Button::WheelUp
            } else {
                Button::WheelDown
            };
            let sequence = mouse::mouse_report(mode, button, column, row, true, self.modifiers());
            let count = usize::try_from(notches.unsigned_abs()).unwrap_or(1);
            let mut bytes = String::with_capacity(sequence.len().saturating_mul(count));
            for _ in 0..count {
                bytes.push_str(&sequence);
            }
            self.inner.session.borrow_mut().write(bytes.as_bytes());
            return glib::Propagation::Stop;
        }
        if mode.contains(TermMode::ALT_SCREEN) {
            if mode.contains(TermMode::ALTERNATE_SCROLL) {
                // xterm's alternate-scroll fallback: an app without mouse
                // reporting turns wheel notches into cursor Up/Down.
                let mut fraction = self.inner.app_scroll_fraction.get();
                let notches = scroll_notches(dy, &mut fraction);
                self.inner.app_scroll_fraction.set(fraction);
                if notches != 0 {
                    let sequence = mouse::alternate_scroll_sequence(
                        notches,
                        mode.contains(TermMode::APP_CURSOR),
                    );
                    self.inner.session.borrow_mut().write(sequence.as_bytes());
                }
            }
            return glib::Propagation::Stop;
        }
        let mut fraction = self.inner.scroll_fraction.get();
        let lines = scrollback_lines(dy, &mut fraction);
        self.inner.scroll_fraction.set(fraction);
        if lines != 0 {
            self.clear_smear();
            self.inner.last_cursor.set(None);
            self.inner.pending_nav.set(None);
            self.inner.session.borrow_mut().scroll(lines);
            self.clear_hover();
            self.sync_scrollbar();
            self.inner.area.queue_draw();
        }
        glib::Propagation::Stop
    }

    /// Grid cell under a widget-local point.
    fn cell_at(&self, x: f64, y: f64) -> (usize, usize) {
        let metrics = self.inner.renderer.borrow().metrics().clone();
        let session = self.inner.session.borrow();
        let (row, column, _) = cell_and_side_at(&metrics, x, y, session.columns(), session.rows());
        (row, column)
    }

    /// Clickable link under a cell, if any.
    fn link_at(&self, row: usize, column: usize) -> Option<LinkSpan> {
        let (osc8, lines, base) = {
            let session = self.inner.session.borrow();
            (
                session.hyperlink_span_at(row, column),
                session.visible_lines_aligned(),
                session.cwd().map(Path::to_path_buf),
            )
        };
        let osc8 = osc8
            .as_ref()
            .map(|(uri, start, end)| (uri.as_str(), *start, *end));
        links::link_at_with_osc8(row, column, &lines, osc8, base.as_deref())
            .filter(LinkSpan::is_clickable)
    }

    fn open_link(&self, target: &LinkTarget) {
        let launcher = gtk::UriLauncher::new(&target_uri(target));
        let window = self
            .inner
            .area
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        launcher.launch(window.as_ref(), None::<&gio::Cancellable>, |result| {
            let _ = result;
        });
    }

    /// Opens a local path with the default application, or reveals it in
    /// `delima-files` when a file manager is available.
    fn open_in_files(&self, target: &LinkTarget) {
        let Some(path) = target.resolved_path() else {
            return;
        };
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let path_env = std::env::var_os("PATH");
        if let Some(program) =
            links::tool_path("delima-files", exe_dir.as_deref(), path_env.as_deref())
        {
            let mut command = std::process::Command::new(program);
            if path.is_dir() {
                command.arg("--path").arg(path.as_os_str());
            } else {
                command.arg("--select").arg(path.as_os_str());
            }
            let _ = command.spawn();
            return;
        }
        let directory = links::directory_for(&path);
        let uri = gio::File::for_path(&directory).uri().to_string();
        let launcher = gtk::UriLauncher::new(&uri);
        let window = self
            .inner
            .area
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok());
        launcher.launch(window.as_ref(), None::<&gio::Cancellable>, |result| {
            let _ = result;
        });
    }

    /// Shows the terminal context menu at widget-local `(x, y)`.
    ///
    /// Applications that own the mouse (`vim`, `htop`) keep right-click; hold
    /// `Shift` there to reach this menu instead.
    fn show_context_menu(&self, x: f64, y: f64) {
        let previous = self.inner.context_popover.borrow_mut().take();
        if let Some(popover) = previous {
            popover.popdown();
        }
        let (row, column) = self.cell_at(x, y);
        let link = self.link_at(row, column);
        let popover = Popover::new();
        popover.set_has_arrow(false);
        popover.set_parent(&self.inner.area);

        let body = tupai::context_menu::body();
        let add_group = |items: Vec<(&str, bool, Rc<dyn Fn()>)>| {
            for (label, enabled, action) in items {
                let text = gtk::Label::new(Some(label));
                text.set_halign(Align::Start);
                text.set_hexpand(true);
                let button = tupai::context_menu::item(&text);
                button.add_css_class("tupai-popover-row");
                button.set_sensitive(enabled);
                let popover = popover.clone();
                let run_before_popdown = matches!(label, "Copy" | "Copy Link" | "Copy Path");
                button.connect_clicked(move |_| {
                    if run_before_popdown {
                        // Publish CLIPBOARD while the popup surface still holds
                        // keyboard focus, otherwise Wayland rejects SetSelection
                        // while GTK keeps the text locally.
                        action();
                        popover.popdown();
                    } else {
                        popover.popdown();
                        action();
                    }
                });
                body.append(&button);
            }
        };

        if let Some(span) = link.as_ref() {
            let target = span.target.clone();
            match &target {
                LinkTarget::Url(url) => {
                    let uri = url.clone();
                    let open_target = target.clone();
                    let this_open = self.clone();
                    let this_copy = self.clone();
                    add_group(vec![
                        (
                            "Open Link",
                            true,
                            Rc::new(move || this_open.open_link(&open_target)),
                        ),
                        (
                            "Copy Link",
                            true,
                            Rc::new(move || this_copy.copy_text(&uri)),
                        ),
                    ]);
                }
                LinkTarget::Path { raw, .. } => {
                    let copy_raw = raw.clone();
                    let open_target = target.clone();
                    let files_target = target.clone();
                    let this_open = self.clone();
                    let this_files = self.clone();
                    let this_copy = self.clone();
                    add_group(vec![
                        (
                            "Open",
                            true,
                            Rc::new(move || this_open.open_link(&open_target)),
                        ),
                        (
                            "Open in Files",
                            true,
                            Rc::new(move || this_files.open_in_files(&files_target)),
                        ),
                        (
                            "Copy Path",
                            true,
                            Rc::new(move || this_copy.copy_text(&copy_raw)),
                        ),
                    ]);
                }
            }
            body.append(&gtk::Separator::new(Orientation::Horizontal));
        }

        let has_selection = self.has_selection();
        let has_split = self.inner.split_available.get();
        let this_copy = self.clone();
        let this_paste = self.clone();
        let this_close = self.clone();
        let this_split_h = self.clone();
        let this_split_v = self.clone();
        let this_clear = self.clone();
        add_group(vec![
            (
                "Copy",
                has_selection,
                Rc::new(move || this_copy.copy_selection()),
            ),
            ("Paste", true, Rc::new(move || this_paste.paste())),
            (
                "Clear Scrollback",
                true,
                Rc::new(move || this_clear.clear_scrollback()),
            ),
            (
                "Split Right",
                true,
                Rc::new(move || {
                    if let Some(hook) = this_split_h.inner.hooks.borrow().split.as_ref() {
                        hook(this_split_h.inner.id, false);
                    }
                }),
            ),
            (
                "Split Down",
                true,
                Rc::new(move || {
                    if let Some(hook) = this_split_v.inner.hooks.borrow().split.as_ref() {
                        hook(this_split_v.inner.id, true);
                    }
                }),
            ),
            (
                "Close Split",
                has_split,
                Rc::new(move || {
                    if let Some(hook) = this_close.inner.hooks.borrow().close_split.as_ref() {
                        hook(this_close.inner.id);
                    }
                }),
            ),
        ]);

        tupai::context_menu::install(&popover, &body);
        let weak_inner = Rc::downgrade(&self.inner);
        popover.connect_closed(move |popover| {
            if let Some(inner) = weak_inner.upgrade() {
                let mut slot = inner.context_popover.borrow_mut();
                if slot.as_ref().is_some_and(|active| active == popover) {
                    slot.take();
                }
            }
            if popover.parent().is_some() {
                popover.unparent();
            }
        });
        popover.set_child(Some(&body));
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        *self.inner.context_popover.borrow_mut() = Some(popover.clone());
        tupai::context_menu::present(&popover, &body);
    }

    fn copy_text(&self, text: &str) {
        self.publish_clipboard_text(ClipboardTarget::Clipboard, "copy-text", text);
    }

    /// Cursor cell rectangle in widget coordinates.
    fn cursor_rect(&self) -> Option<SmearRect> {
        let metrics = self.inner.renderer.borrow().metrics().clone();
        let session = self.inner.session.borrow();
        if session.display_offset() != 0 {
            return None;
        }
        let cursor = session.cursor();
        if cursor.shape == EngineCursorShape::Hidden {
            return None;
        }
        Some(SmearRect::new(
            metrics.column_x(cursor.column) + crate::render::PADDING,
            metrics.row_y(cursor.row) + crate::render::PADDING,
            metrics.cell_width,
            metrics.cell_height,
        ))
    }

    /// Cancels an active trail and removes its frame-clock callback.
    fn clear_smear(&self) {
        *self.inner.smear.borrow_mut() = None;
        if let Some(id) = self.inner.smear_tick.borrow_mut().take() {
            id.remove();
        }
    }

    /// Animates the comet toward the cursor's new position.
    ///
    /// `origin` is the input origin (the cursor before navigation input); when
    /// a trail is already in flight its current visual head is used as the
    /// geometry origin so repeated updates continue instead of snapping back.
    /// The lifetime still reflects the full jump from `origin` to `to`.
    fn start_smear(&self, origin: SmearRect, to: SmearRect) {
        if !self.inner.smear_enabled.get() {
            self.clear_smear();
            return;
        }
        let from = self
            .inner
            .smear
            .borrow()
            .as_ref()
            .map_or(origin, Smear::visual_head);
        *self.inner.smear.borrow_mut() = Some(Smear::with_input_origin(from, to, origin));
        self.schedule_smear_tick();
    }

    fn schedule_smear_tick(&self) {
        if self.inner.smear_tick.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(&self.inner);
        let last = Cell::new(Instant::now());
        let id = self.inner.area.add_tick_callback(move |area, _clock| {
            let Some(inner) = weak.upgrade() else {
                return ControlFlow::Break;
            };
            let now = Instant::now();
            let dt = now.duration_since(last.replace(now)).as_secs_f64();
            let running = match inner.smear.borrow_mut().as_mut() {
                Some(active) => active.advance(dt),
                None => false,
            };
            if !running {
                *inner.smear.borrow_mut() = None;
                *inner.smear_tick.borrow_mut() = None;
                area.queue_draw();
                return ControlFlow::Break;
            }
            area.queue_draw();
            ControlFlow::Continue
        });
        *self.inner.smear_tick.borrow_mut() = Some(id);
    }
}

/// Maps the configured cursor shape to the engine enum.
fn engine_cursor_shape(shape: crate::config::CursorShape) -> EngineCursorShape {
    match shape {
        crate::config::CursorShape::Block => EngineCursorShape::Block,
        crate::config::CursorShape::Beam => EngineCursorShape::Beam,
        crate::config::CursorShape::Underline => EngineCursorShape::Underline,
    }
}

/// Resolves one engine color through the palette.
fn resolve_color(palette: &Palette, color: Color) -> Rgb {
    match color {
        Color::Spec(rgb) => Rgb::new(rgb.r, rgb.g, rgb.b),
        Color::Indexed(index) => palette.indexed_color(index),
        Color::Named(named) => match named {
            NamedColor::Foreground | NamedColor::BrightForeground => palette.foreground,
            NamedColor::Background => palette.background,
            NamedColor::DimForeground => palette.foreground.mix(palette.background, 0.42),
            NamedColor::Cursor => palette.cursor,
            NamedColor::DimBlack
            | NamedColor::DimRed
            | NamedColor::DimGreen
            | NamedColor::DimYellow
            | NamedColor::DimBlue
            | NamedColor::DimMagenta
            | NamedColor::DimCyan
            | NamedColor::DimWhite => {
                let index = (named as usize)
                    .saturating_sub(NamedColor::DimBlack as usize)
                    .min(7) as u8;
                palette.ansi_color(index).mix(palette.background, 0.42)
            }
            other => palette.ansi_color(other as u8),
        },
    }
}

/// URI for a link target, used by both the launcher and "Copy Link".
fn target_uri(target: &LinkTarget) -> String {
    match target {
        LinkTarget::Url(url) => url.clone(),
        LinkTarget::Path { raw, base } => {
            let path = links::resolve_path(raw, base.as_deref());
            gio::File::for_path(&path).uri().to_string()
        }
    }
}

/// Paints one frame.
fn draw(inner: &Rc<Inner>, area: &DrawingArea, cr: &gtk::cairo::Context, width: i32, height: i32) {
    // The draw size is the real allocation; syncing here keeps the grid, the
    // shell's `SIGWINCH` and the painted cells in step after every resize and
    // re-parent (splits, tab switches). Scrollbar widget updates are deferred
    // onto an idle tick so `draw_func` never mutates sibling widget layout.
    let pane = TerminalPane {
        inner: Rc::clone(inner),
    };
    if pane.sync_grid_only(f64::from(width), f64::from(height)) {
        pane.schedule_scrollbar_sync();
    }
    let session = inner.session.borrow();
    let resolve = |color: Color| resolve_color(&inner.palette.borrow(), color);
    let selection_fill = inner.palette.borrow().selection_background;
    let mut cells = inner.cells.borrow_mut();
    session.collect_cells(&mut cells, resolve, selection_fill);

    let cursor = {
        let cursor = session.cursor();
        if cursor.shape == EngineCursorShape::Hidden || cursor.row >= session.rows() {
            None
        } else {
            Some(cursor)
        }
    };

    let smear = if cursor.is_some() {
        inner.smear.borrow().as_ref().map(Smear::polygon)
    } else {
        None
    };
    let search = inner.search.borrow();
    let palette = inner.palette.borrow();
    let context = area.create_pango_context();
    let hovered_link = inner
        .hovered_link
        .borrow()
        .as_ref()
        .map(|span| (span.row, span.start, span.end));
    let frame = Frame {
        palette: &palette,
        cells: &cells,
        columns: session.columns(),
        rows: session.rows(),
        cursor,
        smear,
        search: search.matches(),
        search_current: search.current_index(),
        focused: area.has_focus(),
        cursor_alpha: inner.blink_alpha.get(),
        hovered_link,
    };
    inner.renderer.borrow_mut().paint(cr, &context, &frame);
}

/// Scrollbar adjustment bounds for a grid: the scrollable content is the
/// scrollback history plus the visible rows, and the page is the visible rows.
fn scrollbar_range(history: usize, rows: usize) -> (f64, f64) {
    (history.saturating_add(rows) as f64, rows as f64)
}

/// Maps a session display offset to an adjustment value.
///
/// `display_offset == 0` is the live bottom, which sits at
/// `value == history == upper - page_size`; the oldest top line is `value == 0`.
fn value_for_offset(offset: usize, history: usize) -> f64 {
    let offset = offset.min(history);
    history.saturating_sub(offset) as f64
}

/// Maps an adjustment value back to a clamped display offset.
fn offset_for_value(value: f64, history: usize) -> usize {
    if !value.is_finite() || history == 0 {
        return 0;
    }
    let offset = (history as f64 - value).round();
    if offset <= 0.0 {
        0
    } else if offset >= history as f64 {
        history
    } else {
        offset as usize
    }
}

/// Whether a key is an explicit cursor-navigation request whose PTY-confirmed
/// move may animate.
fn is_navigation_key(key: gdk::Key) -> bool {
    matches!(
        key,
        gdk::Key::Up
            | gdk::Key::Down
            | gdk::Key::Left
            | gdk::Key::Right
            | gdk::Key::Home
            | gdk::Key::End
            | gdk::Key::Page_Up
            | gdk::Key::Page_Down
    )
}

/// Readline's emacs word-motion bindings (`Alt+B`/`Alt+F`), which move the
/// shell caret several cells and should smear like any other navigation jump.
fn is_word_jump(key: gdk::Key, modifiers: Modifiers) -> bool {
    modifiers.alt && !modifiers.ctrl && matches!(key, gdk::Key::b | gdk::Key::f)
}

/// Converts one GTK wheel/touchpad delta into whole wheel notches.
///
/// Positive results mean wheel-up (GTK reports negative `dy` for up).
fn scroll_notches(dy: f64, fraction: &mut f64) -> i32 {
    let total = *fraction + dy;
    let whole = total.trunc();
    *fraction = total - whole;
    -(whole as i32)
}

/// Converts one GTK wheel/touchpad delta into a scrollback line delta.
///
/// GTK reports negative `dy` when scrolling up, while
/// `alacritty_terminal::Term::scroll_display(Scroll::Delta(n))` scrolls up
/// into history on positive `n`. Wheel notches arrive as whole units and pass
/// through; touchpad deltas are fractional and are accumulated so a slow
/// two-finger swipe scrolls smoothly instead of jumping a line per pixel.
fn scrollback_lines(dy: f64, fraction: &mut f64) -> i32 {
    scroll_notches(dy, fraction).saturating_mul(3)
}

/// Quotes `text` for a POSIX shell using single quotes.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Formats dropped paths as shell words, each followed by a space.
#[must_use]
pub fn format_dropped_paths(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for path in paths {
        out.push_str(&shell_quote(&path.to_string_lossy()));
        out.push(' ');
    }
    out
}

/// Parses a `text/uri-list` into local paths.
///
/// Returns an empty list unless every non-comment line is a `file://` URI.
#[must_use]
pub fn parse_uri_list_paths(text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with('#') {
            continue;
        }
        match crate::osc::parse_file_uri(line) {
            Some(path) => paths.push(path),
            None => return Vec::new(),
        }
    }
    paths
}

/// Plain text to paste: `file://` lists turn into quoted paths.
fn text_to_paste(text: &str) -> String {
    let paths = parse_uri_list_paths(text);
    if paths.is_empty() {
        text.to_owned()
    } else {
        format_dropped_paths(&paths)
    }
}

fn files_to_paths(files: &[gio::File]) -> Vec<PathBuf> {
    files
        .iter()
        .filter_map(gio::prelude::FileExt::path)
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn dropped_paths_are_shell_quoted() {
        let paths = [PathBuf::from("/tmp/a'b c"), PathBuf::from("/x")];
        assert_eq!(format_dropped_paths(&paths), "'/tmp/a'\\''b c' '/x' ");
        assert_eq!(format_dropped_paths(&[]), "");
    }

    #[test]
    fn clipboard_target_maps_osc52_kinds() {
        assert_eq!(
            clipboard_target(ClipboardType::Clipboard),
            ClipboardTarget::Clipboard
        );
        assert_eq!(
            clipboard_target(ClipboardType::Selection),
            ClipboardTarget::Primary
        );
    }

    #[test]
    fn paste_wraps_bracketed_text_and_leaves_plain_text_raw() {
        assert_eq!(
            paste_bytes("one\ntwo", true),
            b"\x1b[200~one\ntwo\x1b[201~"
        );
        assert_eq!(paste_bytes("one\ntwo", false), b"one\ntwo");
        assert_eq!(paste_bytes("", true), b"\x1b[200~\x1b[201~");
    }

    /// Peer of delima-files' copy_path_menu_reaches_terminal integration test.
    #[gtk::test]
    #[ignore = "launched by the Files clipboard test on an isolated display"]
    fn paste_from_files_menu() {
        let expected = std::env::var("DELIMA_EXPECTED_PATH").unwrap();
        let theme_path = temp_theme_path("paste-files");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        win.present();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !win.window().is_active() {
            assert!(Instant::now() < deadline, "terminal never gained focus");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!pane.area().clipboard().is_local());
        pane.paste();
        pump_visible_all(&pane, &[&expected]);
        win.window().destroy();
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn paste_after_queued_selection_change_reaches_pty() {
        check_paste_handoff(false);
    }

    #[gtk::test]
    fn paste_during_selection_handoff_reaches_pty() {
        check_paste_handoff(true);
    }

    fn check_paste_handoff(change_after_shortcut: bool) {
        let _lock = crate::gtk_test_lock::lock();
        let theme_path = temp_theme_path("paste-change");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        let clipboard = pane.area().clipboard();
        if clipboard_usable(&clipboard, "OLD_OFFER") {
            // Queue a new offer on the same main loop turn as the shortcut.
            let next = clipboard.clone();
            if change_after_shortcut {
                pane.paste();
                glib::idle_add_local_once(move || next.set_text("NEW_OFFER"));
            } else {
                glib::idle_add_local_once(move || next.set_text("NEW_OFFER"));
                pane.paste();
            }
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                context.iteration(false);
                let text = pane.inner.session.borrow().visible_lines().join("\n");
                assert!(!text.contains("OLD_OFFER"));
                if text.contains("NEW_OFFER") {
                    break;
                }
                assert!(Instant::now() < deadline, "new offer never reached PTY");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        win.window().destroy();
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn clipboard_change_invalidates_only_the_pending_offer() {
        let _lock = crate::gtk_test_lock::lock();
        let display = gdk::Display::default().unwrap();
        let clipboard = display.clipboard();
        let old = PasteOffer::watch(&clipboard, ClipboardTarget::Clipboard, "test", 1);
        clipboard.emit_by_name::<()>("changed", &[]);
        assert!(old.stale.get());
        let latest = PasteOffer::watch(&clipboard, ClipboardTarget::Clipboard, "test", 2);
        drop(old);
        assert!(!latest.stale.get());
        clipboard.emit_by_name::<()>("changed", &[]);
        assert!(latest.stale.get());
    }

    #[test]
    fn paste_requests_supersede_per_target_and_cancel_all() {
        let requests = PasteRequests::default();
        let first_clipboard = requests.begin(ClipboardTarget::Clipboard);
        let first_primary = requests.begin(ClipboardTarget::Primary);
        assert!(requests.is_current(ClipboardTarget::Clipboard, first_clipboard));
        assert!(requests.is_current(ClipboardTarget::Primary, first_primary));

        let second_clipboard = requests.begin(ClipboardTarget::Clipboard);
        assert!(!requests.is_current(ClipboardTarget::Clipboard, first_clipboard));
        assert!(requests.is_current(ClipboardTarget::Clipboard, second_clipboard));
        assert!(
            requests.is_current(ClipboardTarget::Primary, first_primary),
            "a clipboard paste must not supersede a primary paste"
        );

        let second_primary = requests.begin(ClipboardTarget::Primary);
        assert!(!requests.is_current(ClipboardTarget::Primary, first_primary));
        assert!(requests.is_current(ClipboardTarget::Primary, second_primary));
        assert!(
            requests.is_current(ClipboardTarget::Clipboard, second_clipboard),
            "a primary paste must not supersede a clipboard paste"
        );

        requests.cancel("test");
        assert!(!requests.is_current(ClipboardTarget::Clipboard, second_clipboard));
        assert!(!requests.is_current(ClipboardTarget::Primary, second_primary));
    }

    #[test]
    fn clipboard_marker_is_length_and_hash_without_contents() {
        let marker = clipboard_marker("SECRET_CLIPBOARD_TEXT");
        assert!(marker.starts_with("len:21,fnv1a64:"));
        assert!(!marker.contains("SECRET"));
        assert!(!marker.contains("CLIPBOARD"));
        assert_eq!(marker, clipboard_marker("SECRET_CLIPBOARD_TEXT"));
        assert_ne!(marker, clipboard_marker("SECRET_CLIPBOARD_TEXU"));
    }

    #[test]
    fn uri_lists_are_decoded() {
        let text = "# c\r\nfile:///tmp/a%20b\r\nfile://localhost/x%27y\r\n";
        assert_eq!(
            parse_uri_list_paths(text),
            vec![PathBuf::from("/tmp/a b"), PathBuf::from("/x'y")]
        );
        assert!(parse_uri_list_paths("file:///a\nhello").is_empty());
        assert!(parse_uri_list_paths("plain").is_empty());
        assert_eq!(text_to_paste("plain text"), "plain text");
        assert_eq!(text_to_paste("file:///a%20b"), "'/a b' ");
    }

    use super::*;

    fn palette() -> Palette {
        Palette::for_theme(
            true,
            tupai::AccentColor::OCEAN,
            false,
            tupai::SurfaceMode::Solid,
            100,
        )
    }

    fn fixture_script(tag: &str, body: &str) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "delima-{tag}-{}-{stamp}.sh",
            std::process::id()
        ));
        if std::fs::write(&path, body).is_err()
            || std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).is_err()
        {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(path)
    }

    fn temp_theme_path(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "delima-term-{tag}-{}-{stamp}.conf",
            std::process::id()
        ))
    }

    fn cell_center(pane: &TerminalPane, row: usize, column: usize) -> (f64, f64) {
        let metrics = pane.inner.renderer.borrow().metrics().clone();
        (
            crate::render::PADDING + (column as f64 + 0.5) * metrics.cell_width,
            crate::render::PADDING + (row as f64 + 0.5) * metrics.cell_height,
        )
    }

    fn click_cell(pane: &TerminalPane, row: usize, column: usize) {
        let (x, y) = cell_center(pane, row, column);
        pane.on_press(gdk::BUTTON_PRIMARY, x, y);
        pane.on_release(gdk::BUTTON_PRIMARY, x, y);
    }

    /// Reads clipboard text, pumping the main context the async read needs.
    fn read_clipboard(clipboard: &gdk::Clipboard) -> Option<String> {
        let result: Rc<RefCell<Option<Option<String>>>> = Rc::new(RefCell::new(None));
        {
            let slot = result.clone();
            clipboard.read_text_async(None::<&gio::Cancellable>, move |outcome| {
                *slot.borrow_mut() =
                    Some(outcome.ok().flatten().map(|text| text.as_str().to_owned()));
            });
        }
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(value) = result.borrow_mut().take() {
                return value;
            }
            if Instant::now() >= deadline {
                return None;
            }
            let _ = context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether this display allows the test to own `clipboard`; a Wayland
    /// compositor may reject `set_selection` from an unfocused client.
    fn clipboard_usable(clipboard: &gdk::Clipboard, sentinel: &str) -> bool {
        clipboard.set_text(sentinel);
        read_clipboard(clipboard).as_deref() == Some(sentinel)
    }

    /// Replaces the pane's grid with `text` and selects it.
    fn select_text(pane: &TerminalPane, text: &str) -> String {
        let end = text.chars().count().saturating_sub(1);
        {
            let mut session = pane.inner.session.borrow_mut();
            session.feed(format!("\x1b[2J\x1b[H{text}").as_bytes());
            session.start_selection(0, 0, Side::Left);
            session.extend_selection(0, end, Side::Right);
        }
        pane.selection_for_clipboard()
            .unwrap_or_else(|| panic!("selection for {text:?} is empty"))
    }

    fn next_output_chunk(pane: &TerminalPane, timeout: Duration) -> Option<Vec<u8>> {
        let data = pane.inner.session.borrow().data_receiver();
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(chunk) = data.try_recv() {
                return Some(chunk);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn feed_output_chunk(pane: &TerminalPane, chunk: &[u8]) {
        pane.inner.session.borrow_mut().feed(chunk);
        pane.on_pane_output();
    }

    /// Pumps the main context until every marker is visible in the session.
    fn pump_visible_all(pane: &TerminalPane, markers: &[&str]) -> String {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            context.iteration(false);
            let text = pane.inner.session.borrow().visible_lines().join("\n");
            if markers.iter().all(|marker| text.contains(marker)) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "markers {markers:?} never reached PTY:\n{text}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn pump_visible(pane: &TerminalPane, marker: &str) -> String {
        let data = pane.inner.session.borrow().data_receiver();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut text = String::new();
        while Instant::now() < deadline {
            while let Ok(chunk) = data.try_recv() {
                feed_output_chunk(pane, &chunk);
            }
            text = pane.inner.session.borrow().visible_lines().join("\n");
            if text.contains(marker) {
                return text;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("fixture marker {marker:?} never arrived:\n{text}");
    }

    fn pump_until_cursor_column(
        pane: &TerminalPane,
        column: usize,
        timeout: Duration,
    ) -> bool {
        let data = pane.inner.session.borrow().data_receiver();
        let deadline = Instant::now() + timeout;
        loop {
            while let Ok(chunk) = data.try_recv() {
                feed_output_chunk(pane, &chunk);
            }
            if pane.inner.session.borrow().cursor().column == column {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn wheel_up_scrolls_into_history() {
        let mut fraction = 0.0;
        // GTK sends negative dy for wheel-up; the engine wants a positive delta.
        let up = scrollback_lines(-1.0, &mut fraction);
        assert!(up > 0, "wheel-up must scroll up into history, got {up}");
        assert_eq!(up, 3);
        assert_eq!(scrollback_lines(1.0, &mut fraction), -3);

        // Touchpad fractions accumulate until they cross a whole line.
        assert_eq!(scrollback_lines(-0.5, &mut fraction), 0);
        assert_eq!(scrollback_lines(-0.5, &mut fraction), 3);
    }

    #[test]
    fn wheel_notches_coalesce_fractional_touchpad_samples() {
        let mut fraction = 0.0;
        // Fractional samples must not each become an application report.
        for _ in 0..3 {
            assert_eq!(scroll_notches(-0.25, &mut fraction), 0);
        }
        assert_eq!(scroll_notches(-0.25, &mut fraction), 1);
        assert_eq!(scroll_notches(0.6, &mut fraction), 0);
        assert_eq!(scroll_notches(0.4, &mut fraction), -1);
        // Whole wheel notches pass through unchanged.
        assert_eq!(scroll_notches(-1.0, &mut fraction), 1);
        assert_eq!(scroll_notches(1.0, &mut fraction), -1);
    }

    #[test]
    fn navigation_key_classification_matches_animation_policy() {
        for key in [
            gdk::Key::Up,
            gdk::Key::Down,
            gdk::Key::Left,
            gdk::Key::Right,
            gdk::Key::Home,
            gdk::Key::End,
            gdk::Key::Page_Up,
            gdk::Key::Page_Down,
        ] {
            assert!(is_navigation_key(key));
        }
        assert!(!is_navigation_key(gdk::Key::a));
        assert!(!is_navigation_key(gdk::Key::Return));
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        assert!(is_word_jump(gdk::Key::b, alt));
        assert!(is_word_jump(gdk::Key::f, alt));
        assert!(!is_word_jump(gdk::Key::b, Modifiers::default()));
        assert!(!is_word_jump(
            gdk::Key::b,
            Modifiers {
                alt: true,
                ctrl: true,
                ..Modifiers::default()
            }
        ));
    }

    #[test]
    fn wheel_up_raises_display_offset() {
        use crate::session::{GridSize, Session};

        let Ok(mut session) = Session::spawn(
            GridSize::new(20, 4),
            None,
            Some(std::ffi::OsString::from("/bin/sh")),
        ) else {
            // No PTY available in this environment.
            return;
        };
        let mut output = String::new();
        for line in 0..40 {
            output.push_str(&format!("line {line}\r\n"));
        }
        session.feed(output.as_bytes());
        assert!(session.history_size() > 0, "expected scrollback history");

        let mut fraction = 0.0;
        let delta = scrollback_lines(-1.0, &mut fraction);
        assert!(delta > 0);
        session.scroll(delta);
        assert!(
            session.display_offset() > 0,
            "wheel-up at the bottom must move the viewport into history"
        );
    }

    #[test]
    fn scrollbar_maps_between_offset_and_value() {
        let (upper, page) = scrollbar_range(0, 24);
        assert_eq!((upper, page), (24.0, 24.0));
        assert_eq!(value_for_offset(0, 0), 0.0);
        assert_eq!(offset_for_value(0.0, 0), 0);

        let (upper, page) = scrollbar_range(100, 24);
        assert_eq!((upper, page), (124.0, 24.0));
        assert_eq!(value_for_offset(0, 100), 100.0);
        assert_eq!(value_for_offset(100, 100), 0.0);
        assert_eq!(value_for_offset(37, 100), 63.0);
        assert_eq!(offset_for_value(100.0, 100), 0);
        assert_eq!(offset_for_value(0.0, 100), 100);
        assert_eq!(offset_for_value(63.0, 100), 37);
        assert_eq!(offset_for_value(-5.0, 100), 100);
        assert_eq!(offset_for_value(500.0, 100), 0);
        // Round-trip every offset.
        for offset in 0..=100 {
            let value = value_for_offset(offset, 100);
            assert_eq!(offset_for_value(value, 100), offset);
        }
    }

    #[gtk::test]
    fn split_panes_own_independent_scrollbars() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let Ok(theme_path) = std::env::temp_dir()
            .join(format!("delima-term-scrollbar-{}.conf", std::process::id()))
            .into_os_string()
            .into_string()
        else {
            return;
        };
        let theme = ThemeManager::install_with_path(PathBuf::from(&theme_path));
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        win.split(crate::layout::Orientation::Horizontal);

        let ids = win.pane_ids_for_test();
        assert_eq!(ids.len(), 2, "split must create two panes");
        let mut adjustments = Vec::new();
        for id in ids {
            let pane = win.pane_for_test(id).expect("pane exists");
            let overlay = pane
                .widget()
                .first_child()
                .and_then(|child| child.downcast::<Overlay>().ok())
                .expect("pane root holds an overlay");
            assert_eq!(
                overlay.child().as_ref(),
                Some(pane.area().upcast_ref::<gtk::Widget>()),
                "area is the full-width base child of the overlay"
            );
            let scrollbar = pane.scrollbar();
            assert_eq!(
                scrollbar.parent().as_ref(),
                Some(overlay.upcast_ref::<gtk::Widget>()),
                "scrollbar is attached as an overlay child"
            );
            assert_eq!(scrollbar.halign(), Align::End);
            assert_eq!(scrollbar.valign(), Align::Fill);
            assert_eq!(scrollbar.orientation(), Orientation::Vertical);
            adjustments.push(scrollbar.adjustment());
        }
        assert_ne!(
            adjustments[0], adjustments[1],
            "each pane owns its own adjustment"
        );
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn drag_publishes_primary_only_on_release() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let theme_path = temp_theme_path("clipboard-primary");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");

        const KEEP: &str = "clipboard-keep-me";
        let clipboard = pane.area().clipboard();
        let primary = pane.area().primary_clipboard();
        if !clipboard_usable(&clipboard, KEEP) {
            // No writable clipboard in this environment (a compositor may
            // refuse a selection from an unfocused client); the split-pane
            // test still covers focus routing through `paste_requests`.
            drop(win);
            let _ = std::fs::remove_file(theme_path);
            return;
        }

        pane.inner
            .session
            .borrow_mut()
            .feed(b"\x1b[2J\x1b[H0123456789abcdefghijklmnopqrstuvwxyz");
        let (x0, y0) = cell_center(&pane, 0, 2);
        let (x1, y1) = cell_center(&pane, 0, 8);
        pane.on_press(gdk::BUTTON_PRIMARY, x0, y0);
        pane.on_motion(x1, y1);
        assert_eq!(read_clipboard(&clipboard).as_deref(), Some(KEEP));
        pane.on_release(gdk::BUTTON_PRIMARY, x1, y1);

        let selected = pane.selection_for_clipboard().expect("drag selects text");
        // Cell 2 is the right half of the press, so the selection starts at
        // cell 3 and runs through the release cell 8.
        assert_eq!(selected, "345678", "unexpected dragged selection");
        assert_eq!(
            read_clipboard(&primary).as_deref(),
            Some(selected.as_str()),
            "a mouse drag must publish the selection to PRIMARY"
        );
        assert_eq!(
            read_clipboard(&clipboard).as_deref(),
            Some(KEEP),
            "a mouse drag must not overwrite desktop CLIPBOARD"
        );

        clipboard.set_text(KEEP);
        click_cell(&pane, 0, 1);
        assert_eq!(read_clipboard(&clipboard).as_deref(), Some(KEEP));

        drop(win);
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn drag_without_motion_completes_selection_and_middle_paste() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let theme_path = temp_theme_path("drag-no-motion");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        let clipboard = pane.area().clipboard();
        let primary = pane.area().primary_clipboard();
        if !clipboard_usable(&clipboard, "DRAG_KEEP")
            || !clipboard_usable(&primary, "primary-seed")
        {
            drop(win);
            let _ = std::fs::remove_file(theme_path);
            return;
        }
        pane.publish_clipboard_text(ClipboardTarget::Clipboard, "test-seed", "DRAG_KEEP");
        pane.publish_clipboard_text(ClipboardTarget::Primary, "test-seed", "primary-seed");
        pane.inner
            .session
            .borrow_mut()
            .feed(b"\x1b[2J\x1b[H0123456789abcdefghijklmnopqrstuvwxyz");
        let (x0, y0) = cell_center(&pane, 0, 2);
        let (x1, y1) = cell_center(&pane, 0, 8);
        // No motion events: release coordinates must complete the selection.
        pane.on_press(gdk::BUTTON_PRIMARY, x0, y0);
        pane.on_release(gdk::BUTTON_PRIMARY, x1, y1);
        assert_eq!(
            pane.selection_for_clipboard().as_deref(),
            Some("345678"),
            "release coordinates must complete the drag selection"
        );
        assert_eq!(
            read_clipboard(&primary).as_deref(),
            Some("345678"),
            "drag release must publish PRIMARY"
        );
        assert_eq!(
            read_clipboard(&clipboard).as_deref(),
            Some("DRAG_KEEP"),
            "drag release must leave CLIPBOARD untouched"
        );
        // Middle-click pastes the freshly dragged PRIMARY into the PTY.
        pane.on_press(gdk::BUTTON_MIDDLE, x0, y0);
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            context.iteration(false);
            let text = pane.inner.session.borrow().visible_lines().join("\n");
            if text.matches("345678").count() >= 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "middle click did not paste the dragged text: {text:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(win);
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn middle_click_and_keyboard_paste_do_not_cancel_each_other() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let theme_path = temp_theme_path("paste-both-targets");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        let clipboard = pane.area().clipboard();
        let primary = pane.area().primary_clipboard();
        if !clipboard_usable(&clipboard, "seed-clip")
            || !clipboard_usable(&primary, "seed-primary")
        {
            drop(win);
            let _ = std::fs::remove_file(theme_path);
            return;
        }
        let (middle_x, middle_y) = cell_center(&pane, 0, 0);
        for round in 0..10 {
            let clipboard_marker = format!("C0000{round}");
            let primary_marker = format!("P0000{round}");
            pane.publish_clipboard_text(
                ClipboardTarget::Clipboard,
                "test-seed",
                &clipboard_marker,
            );
            pane.publish_clipboard_text(ClipboardTarget::Primary, "test-seed", &primary_marker);
            pane.inner.session.borrow_mut().feed(b"\x1b[2J\x1b[H");
            glib::MainContext::default().iteration(false);
            if round % 2 == 0 {
                win.paste();
                pane.on_press(gdk::BUTTON_MIDDLE, middle_x, middle_y);
            } else {
                pane.on_press(gdk::BUTTON_MIDDLE, middle_x, middle_y);
                win.paste();
            }
            pump_visible_all(&pane, &[&clipboard_marker, &primary_marker]);
        }
        drop(win);
        let _ = std::fs::remove_file(theme_path);
    }

    /// Run only inside an isolated, focus-granting Wayland compositor.
    /// A second connection forces a real data-device transfer, bypassing
    /// GDK's in-process clipboard cache.
    #[gtk::test]
    #[ignore = "requires an isolated DELIMA display with no other windows"]
    fn cross_process_terminal_paste() {
        use std::io::Write;
        let dir = PathBuf::from(std::env::var_os("DELIMA_TEST_RUNTIME").unwrap());
        assert_eq!(std::env::var_os("XDG_RUNTIME_DIR").unwrap(), dir);
        assert_eq!(std::env::var("WAYLAND_DISPLAY").unwrap(), "dtest");
        let child = std::env::var_os("DELIMA_SECOND_TERMINAL").is_some();
        let theme_path = temp_theme_path("two-terminals");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        let mut ipc =
            std::os::unix::net::UnixStream::connect(dir.join("delima-shell.sock")).unwrap();
        let wait = |condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !condition() {
                assert!(
                    Instant::now() < deadline,
                    "terminal handoff timed out, child={child}"
                );
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        win.present();
        wait(&|| win.window().is_active());
        // Initial mapping re-announces keyboard focus. Wait through the
        // first frame before using activation as a signal to paste.
        let settled = Instant::now() + Duration::from_millis(120);
        wait(&|| Instant::now() >= settled && win.window().is_active());
        let mut peer = None;
        if !child {
            select_text(&pane, "FIRST");
            pane.copy_selection();
            peer = Some(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--ignored", "cross_process_terminal_paste", "--nocapture"])
                    .env("DELIMA_SECOND_TERMINAL", "1")
                    .spawn()
                    .unwrap(),
            );
            wait(&|| !win.window().is_active());
        }
        for index in 0..60 {
            wait(&|| win.window().is_active());
            let expected = if child && index == 0 {
                "FIRST".to_string()
            } else if child {
                format!("PARENT{}", index - 1)
            } else {
                format!("CHILD{index}")
            };
            // The previous iteration alternates explicit copy (CLIPBOARD)
            // and drag release (PRIMARY); read the matching target.
            if index >= 2 && index % 2 == 0 {
                pane.paste_primary();
            } else {
                pane.paste();
            }
            wait(&|| {
                pane.inner
                    .session
                    .borrow()
                    .visible_lines()
                    .join("")
                    .contains(&expected)
            });
            let message = if child {
                format!("CHILD{index}")
            } else {
                format!("PARENT{index}")
            };
            select_text(&pane, &message);
            if index % 2 == 0 {
                pane.copy_selection();
            } else {
                pane.copy_drag_selection();
            }
            writeln!(ipc, "focus-window {}", if child { 1 } else { 2 }).unwrap();
            wait(&|| !win.window().is_active());
        }
        wait(&|| win.window().is_active());
        if let Some(mut process) = peer {
            assert!(process.wait().unwrap().success());
        }
        win.window().destroy();
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    #[ignore = "requires two focused windows on an isolated Wayland display"]
    fn drag_reaches_another_wayland_client() {
        let _lock = crate::gtk_test_lock::lock();
        let theme_path = temp_theme_path("drag-transfer");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        let wait_active = |window: &gtk::Window| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !window.is_active() {
                assert!(Instant::now() < deadline, "window did not gain focus");
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        win.present();
        wait_active(win.window().upcast_ref());
        pane.inner.session.borrow_mut().feed(b"\x1b[2J\x1b[H0123456789");
        let (x0, y0) = cell_center(&pane, 0, 2);
        let (x1, y1) = cell_center(&pane, 0, 8);
        // A quick drag can release before GTK delivers any motion. A
        // previous clipboard value must not survive that gesture.
        pane.publish_clipboard_text(ClipboardTarget::Clipboard, "test-old", "OLD");
        pane.on_press(gdk::BUTTON_PRIMARY, x0, y0);
        pane.on_release(gdk::BUTTON_PRIMARY, x1, y1);

        let other = gdk::Display::open(None).expect("second Wayland connection");
        let receiver = gtk::Window::new();
        receiver.set_display(&other);
        receiver.present();
        wait_active(&receiver);
        assert!(!other.clipboard().is_local());
        assert_eq!(
            read_clipboard(&other.clipboard()).as_deref(),
            Some("OLD"),
            "a drag must leave CLIPBOARD untouched"
        );
        assert_eq!(read_clipboard(&other.primary_clipboard()).as_deref(), Some("345678"));
        receiver.destroy();
        win.window().destroy();
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn terminal_menu_copy_action_uses_the_selection() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let theme_path = temp_theme_path("menu-copy");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        let clipboard = pane.area().clipboard();
        if !clipboard_usable(&clipboard, "before") { return; }
        let selected = select_text(&pane, "MENUCOPY");
        assert_eq!(selected, "MENUCOPY");
        let (x, y) = cell_center(&pane, 0, 3);
        pane.show_context_menu(x, y);
        let popover = pane.inner.context_popover.borrow().clone().expect("menu");
        let body = popover.child().unwrap();
        let mut stack = vec![body];
        let mut found = false;
        while let Some(widget) = stack.pop() {
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                stack.push(current.clone());
            }
            if let Ok(button) = widget.downcast::<gtk::Button>() {
                if let Some(label) = button.child().and_then(|c| c.downcast::<gtk::Label>().ok()) {
                    if label.text().as_str() == "Copy" {
                        assert!(button.is_sensitive(), "Copy must be enabled");
                        button.emit_clicked();
                        found = true;
                    }
                }
            }
        }
        assert!(found, "menu has a Copy item");
        assert_eq!(read_clipboard(&clipboard).as_deref(), Some("MENUCOPY"));
        if let Some(popover) = pane.inner.context_popover.borrow_mut().take() { popover.popdown(); }
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn tui_mouse_gestures_consume_shift_right_and_ctrl_click_but_forward_drags() {
        let _lock = crate::gtk_test_lock::lock();
        use std::os::unix::fs::PermissionsExt;
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let input_path =
            std::env::temp_dir().join(format!("delima-gesture-in-{}-{stamp}.bin", std::process::id()));
        let link_path = std::env::temp_dir().join(format!("delima-link-{}-{stamp}.txt", std::process::id()));
        std::fs::write(&link_path, b"x").unwrap();
        let script = std::env::temp_dir().join(format!("delima-gesture-{}-{stamp}.sh", std::process::id()));
        let body = format!(
            "#!/bin/sh\nstty raw -echo\nprintf '\\033[?1000h\\033[?1006h\\033[2J\\033[H{} https://example.com'\ndd bs=1 count=256 of='{}' 2>/dev/null\nsleep 5\n",
            link_path.display(),
            input_path.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let theme_path = temp_theme_path("gestures");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(
            &app,
            &theme,
            script.to_str().unwrap(),
        );
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        let wait_input = |duration: Duration| -> String {
            let deadline = Instant::now() + duration;
            loop {
                let data = pane.inner.session.borrow().data_receiver();
                while let Ok(chunk) = data.try_recv() {
                    pane.inner.session.borrow_mut().feed(&chunk);
                }
                let text = std::fs::read(&input_path)
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .unwrap_or_default();
                if !text.is_empty() || Instant::now() >= deadline {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // Wait for the fixture to enable SGR mouse reporting and draw the link.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let data = pane.inner.session.borrow().data_receiver();
            while let Ok(chunk) = data.try_recv() {
                pane.inner.session.borrow_mut().feed(&chunk);
            }
            if mouse::mouse_reporting(pane.inner.session.borrow().mode())
                && !pane.inner.session.borrow().visible_lines()[0].trim().is_empty()
            {
                break;
            }
            assert!(Instant::now() < deadline, "fixture never became ready");
            std::thread::sleep(Duration::from_millis(5));
        }
        let metrics = pane.inner.renderer.borrow().metrics().clone();
        let x = crate::render::PADDING + 1.5 * metrics.cell_width;
        let y = crate::render::PADDING + 0.5 * metrics.cell_height;

        // Shift+right-click opens the terminal menu and consumes both edges.
        pane.inner.modifiers.set(gdk::ModifierType::SHIFT_MASK);
        pane.on_press(gdk::BUTTON_SECONDARY, x, y);
        pane.on_release(gdk::BUTTON_SECONDARY, x, y);
        assert_eq!(pane.inner.drag.borrow().terminal_button, None);
        assert!(pane.inner.context_popover.borrow().is_some(), "menu opened");
        let popover = pane.inner.context_popover.borrow_mut().take();
        if let Some(popover) = popover {
            popover.popdown();
        }
        assert_eq!(
            wait_input(Duration::from_millis(120)),
            "",
            "Shift+right-click must not reach the TUI"
        );

        // Ctrl+left-click on the recognized path consumes press and release.
        pane.inner.modifiers.set(gdk::ModifierType::CONTROL_MASK);
        let link_chars = link_path.to_string_lossy().chars().count() as f64;
        let link_x = crate::render::PADDING + (link_chars * 0.5) * metrics.cell_width;
        pane.on_press(gdk::BUTTON_PRIMARY, link_x, y);
        assert!(pane.inner.drag.borrow().terminal_button.is_some());
        pane.on_motion(link_x + 10.0, y);
        pane.inner.modifiers.set(gdk::ModifierType::empty());
        pane.on_release(gdk::BUTTON_PRIMARY, link_x + 10.0, y);
        assert_eq!(
            wait_input(Duration::from_millis(120)),
            "",
            "Ctrl+click must not reach the TUI"
        );

        // A normal drag is forwarded to a mouse-reporting application.
        pane.inner.drag.borrow_mut().terminal_button = None;
        pane.on_press(gdk::BUTTON_PRIMARY, x, y);
        pane.on_motion(x + 8.0, y);
        pane.on_release(gdk::BUTTON_PRIMARY, x + 8.0, y);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut captured = String::new();
        while Instant::now() < deadline {
            captured = std::fs::read_to_string(&input_path).unwrap_or_default();
            if captured.contains('M') && captured.contains('m') {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(captured.contains("\x1b[<0;"), "drag press/release must reach TUI: {captured:?}");
        assert!(captured.contains('m'), "drag release must reach TUI: {captured:?}");

        let _ = std::fs::remove_file(script);
        let _ = std::fs::remove_file(link_path);
        let _ = std::fs::remove_file(input_path);
        let _ = std::fs::remove_file(theme_path);
        drop(win);
    }

    #[gtk::test]
    #[ignore = "requires two focused windows on an isolated Wayland display"]
    fn explicit_copy_reaches_another_wayland_client() {
        let _lock = crate::gtk_test_lock::lock();
        let theme_path = temp_theme_path("explicit-copy-transfer");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let pane = win.pane_for_test(win.pane_ids_for_test()[0]).unwrap();
        let wait_active = |window: &gtk::Window| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !window.is_active() {
                assert!(Instant::now() < deadline, "window did not gain focus");
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        win.present();
        wait_active(win.window().upcast_ref());
        assert_eq!(select_text(&pane, "FIRST_EXPLICIT"), "FIRST_EXPLICIT");
        pane.copy_selection();
        assert_eq!(select_text(&pane, "SECOND_EXPLICIT"), "SECOND_EXPLICIT");
        pane.copy_selection();
        pane.area().display().flush();
        let other = gdk::Display::open(None).expect("second Wayland connection");
        let receiver = gtk::Window::new();
        receiver.set_display(&other);
        receiver.present();
        wait_active(&receiver);
        assert_eq!(
            read_clipboard(&other.clipboard()).as_deref(),
            Some("SECOND_EXPLICIT")
        );
        receiver.destroy();
        win.window().destroy();
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn explicit_copy_updates_clipboard_only() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let theme_path = temp_theme_path("clipboard-copy");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");

        const KEEP: &str = "clipboard-still-here";
        let clipboard = pane.area().clipboard();
        let primary = pane.area().primary_clipboard();
        if !clipboard_usable(&clipboard, KEEP) {
            drop(win);
            let _ = std::fs::remove_file(theme_path);
            return;
        }
        let primary_usable = clipboard_usable(&primary, "primary-still-here");

        let selected = select_text(&pane, "COPYME");
        assert_eq!(selected, "COPYME");
        pane.copy_selection();

        assert_eq!(
            read_clipboard(&clipboard).as_deref(),
            Some("COPYME"),
            "explicit copy must replace CLIPBOARD with the selection"
        );
        if primary_usable {
            assert_eq!(
                read_clipboard(&primary).as_deref(),
                Some("primary-still-here"),
                "explicit copy must leave PRIMARY alone"
            );
        }

        drop(win);
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn split_focus_routes_copy_and_paste_to_focused_pane() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gdk::Display::default().is_none() {
            return;
        }
        let theme_path = temp_theme_path("split-focus-clipboard");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/cat");
        win.split(crate::layout::Orientation::Horizontal);

        let ids = win.pane_ids_for_test();
        assert_eq!(ids.len(), 2, "split must create two panes");
        let (first_id, second_id) = (ids[0], ids[1]);
        let first = win.pane_for_test(first_id).expect("first pane exists");
        let second = win.pane_for_test(second_id).expect("second pane exists");
        assert_eq!(
            win.active_pane().map(|pane| pane.id()),
            Some(second_id),
            "a split focuses the new pane"
        );

        let clipboard_generation = |pane: &TerminalPane| {
            pane.inner
                .paste_requests
                .generation(ClipboardTarget::Clipboard)
        };
        let primary_generation = |pane: &TerminalPane| {
            pane.inner
                .paste_requests
                .generation(ClipboardTarget::Primary)
        };
        let clipboard = first.area().clipboard();
        let clipboard_ready = clipboard_usable(&clipboard, "split-sentinel");

        // A plain click focuses the clicked pane, so later shortcuts target it.
        click_cell(&first, 0, 0);
        assert_eq!(win.active_pane().map(|pane| pane.id()), Some(first_id));

        // Ctrl+Tab walks reading order, Ctrl+Shift+Arrow walks geometry.
        win.focus_pane(true);
        assert_eq!(win.active_pane().map(|pane| pane.id()), Some(second_id));
        win.focus_direction(crate::layout::Direction::Left);
        assert_eq!(win.active_pane().map(|pane| pane.id()), Some(first_id));
        win.focus_direction(crate::layout::Direction::Right);
        assert_eq!(win.active_pane().map(|pane| pane.id()), Some(second_id));

        // Middle click focuses and pastes into the clicked pane.
        let (middle_x, middle_y) = cell_center(&first, 0, 0);
        let before = primary_generation(&first);
        first.on_press(gdk::BUTTON_MIDDLE, middle_x, middle_y);
        assert_eq!(win.active_pane().map(|pane| pane.id()), Some(first_id));
        assert!(
            primary_generation(&first) > before,
            "middle click must paste into the pane it focused"
        );

        // Right click focuses too, so the menu and Ctrl+Shift+V agree.
        let (right_x, right_y) = cell_center(&second, 0, 0);
        second.on_press(gdk::BUTTON_SECONDARY, right_x, right_y);
        assert_eq!(win.active_pane().map(|pane| pane.id()), Some(second_id));
        second.on_release(gdk::BUTTON_SECONDARY, right_x, right_y);
        // Take first: `popdown()` emits `closed`, whose handler borrows the
        // same slot.
        let open_menu = second.inner.context_popover.borrow_mut().take();
        if let Some(popover) = open_menu {
            popover.popdown();
        }

        let first_text = select_text(&first, "FIRST");
        let second_text = select_text(&second, "SECOND");
        assert_eq!(first_text, "FIRST");
        assert_eq!(second_text, "SECOND");

        if clipboard_ready {
            // `copy()` follows the same active pane as the shortcuts.
            win.copy();
            assert_eq!(read_clipboard(&clipboard).as_deref(), Some("SECOND"));
            win.focus_direction(crate::layout::Direction::Left);
            assert_eq!(win.active_pane().map(|pane| pane.id()), Some(first_id));
            win.copy();
            assert_eq!(read_clipboard(&clipboard).as_deref(), Some("FIRST"));
        }

        // `paste()` reads the clipboard for the focused pane only.
        win.focus_direction(crate::layout::Direction::Right);
        let (first_before, second_before) = (
            clipboard_generation(&first),
            clipboard_generation(&second),
        );
        win.paste();
        assert!(
            clipboard_generation(&second) > second_before,
            "paste must target the focused second pane"
        );
        assert_eq!(
            clipboard_generation(&first),
            first_before,
            "paste must not touch the unfocused pane"
        );

        win.focus_direction(crate::layout::Direction::Left);
        let first_before = clipboard_generation(&first);
        let second_before = clipboard_generation(&second);
        win.paste();
        assert!(
            clipboard_generation(&first) > first_before,
            "paste must follow directional focus"
        );
        assert_eq!(clipboard_generation(&second), second_before);

        drop(win);
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn pty_fixture_wheel_report_uses_pointer_cell_and_sgr_encoding() {
        let _lock = crate::gtk_test_lock::lock();
        use std::os::unix::fs::PermissionsExt;

        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let script = std::env::temp_dir().join(format!(
            "delima-wheel-fixture-{}-{stamp}.sh",
            std::process::id()
        ));
        let body = r#"#!/bin/sh
stty -echo -icanon min 1 time 0
printf '\033[?1049h\033[?1003h\033[?1006h\033[2J\033[H'
printf 'WHEEL_READY'
report=$(dd bs=1 count=10 2>/dev/null | od -An -tx1 | tr -d ' \n')
printf '\033[?1049lWHEEL:%s' "$report"
"#;
        if std::fs::write(&script, body).is_err()
            || std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).is_err()
        {
            let _ = std::fs::remove_file(&script);
            return;
        }
        let theme_path = std::env::temp_dir().join(format!(
            "delima-term-wheel-fixture-{}-{stamp}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(
            &app,
            &theme,
            script.to_str().unwrap_or("/bin/sh"),
        );
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");
        let pump_until = |marker: &str| -> String {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut text = String::new();
            while Instant::now() < deadline {
                let data = pane.inner.session.borrow().data_receiver();
                while let Ok(chunk) = data.try_recv() {
                    pane.inner.session.borrow_mut().feed(&chunk);
                }
                text = pane.inner.session.borrow().visible_lines().join("\n");
                if text.contains(marker) {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("fixture marker {marker:?} never arrived:\n{text}");
        };

        pump_until("WHEEL_READY");
        {
            let mode = pane.inner.session.borrow().mode();
            assert!(mode.contains(TermMode::ALT_SCREEN));
            assert!(mode.contains(TermMode::MOUSE_MOTION));
            assert!(mode.contains(TermMode::SGR_MOUSE));
            assert!(mouse::mouse_reporting(mode));
        }
        let metrics = pane.inner.renderer.borrow().metrics().clone();
        let x = crate::render::PADDING + (5.17) * metrics.cell_width;
        let y = crate::render::PADDING + (2.61) * metrics.cell_height;
        pane.on_motion(x, y);
        assert_eq!(pane.on_scroll(-1.0), glib::Propagation::Stop);
        let text = pump_until("WHEEL:1b5b3c36343b363b334d");
        assert!(
            text.contains("WHEEL:1b5b3c36343b363b334d"),
            "wheel report did not carry cell (5,2) as SGR wheel-up: {text}"
        );
        drop(win);
        let _ = std::fs::remove_file(theme_path);
        let _ = std::fs::remove_file(script);
    }

    #[gtk::test]
    fn pty_fixture_alternate_scroll_fallback_respects_cursor_mode() {
        let _lock = crate::gtk_test_lock::lock();
        use std::os::unix::fs::PermissionsExt;

        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let script = std::env::temp_dir().join(format!(
            "delima-alt-scroll-fixture-{}-{stamp}.sh",
            std::process::id()
        ));
        let body = r#"#!/bin/sh
stty -echo -icanon min 1 time 0
printf '\033[?1049h\033[?1000l\033[?1002l\033[?1003l\033[?1h\033[2J\033[H'
printf 'ALT_APP_CURSOR'
first=$(dd bs=1 count=3 2>/dev/null | od -An -tx1 | tr -d ' \n')
printf '\033[?1lAPP:%s' "$first"
second=$(dd bs=1 count=3 2>/dev/null | od -An -tx1 | tr -d ' \n')
printf '\033[?1049lESC:%s' "$second"
"#;
        if std::fs::write(&script, body).is_err()
            || std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).is_err()
        {
            let _ = std::fs::remove_file(&script);
            return;
        }
        let theme_path = std::env::temp_dir().join(format!(
            "delima-term-alt-fallback-{}-{stamp}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(
            &app,
            &theme,
            script.to_str().unwrap_or("/bin/sh"),
        );
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");
        let pump_until = |marker: &str| -> String {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut text = String::new();
            while Instant::now() < deadline {
                let data = pane.inner.session.borrow().data_receiver();
                while let Ok(chunk) = data.try_recv() {
                    pane.inner.session.borrow_mut().feed(&chunk);
                }
                text = pane.inner.session.borrow().visible_lines().join("\n");
                if text.contains(marker) {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("fixture marker {marker:?} never arrived:\n{text}");
        };

        pump_until("ALT_APP_CURSOR");
        {
            let mode = pane.inner.session.borrow().mode();
            assert!(mode.contains(TermMode::ALT_SCREEN));
            assert!(mode.contains(TermMode::ALTERNATE_SCROLL));
            assert!(mode.contains(TermMode::APP_CURSOR));
            assert!(!mouse::mouse_reporting(mode));
        }
        assert_eq!(pane.on_scroll(-1.0), glib::Propagation::Stop);
        pump_until("APP:1b4f41");
        assert!(
            !pane
                .inner
                .session
                .borrow()
                .mode()
                .contains(TermMode::APP_CURSOR)
        );
        assert_eq!(pane.on_scroll(1.0), glib::Propagation::Stop);
        pump_until("ESC:1b5b42");
        drop(win);
        let _ = std::fs::remove_file(theme_path);
        let _ = std::fs::remove_file(script);
    }

    #[gtk::test]
    fn smear_follows_pty_confirmed_navigation_and_cancels_cleanly() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let theme_path = std::env::temp_dir().join(format!(
            "delima-term-smear-{}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");

        // Establish a primary-grid baseline at row 2, column 3.
        pane.inner
            .session
            .borrow_mut()
            .feed(b"\x1b[2J\x1b[2;3H");
        pane.after_input();
        assert!(pane.cursor_rect().is_some());

        // Ordinary character entry stays trail-free.
        pane.inner.session.borrow_mut().feed(b"x");
        pane.after_input();
        assert!(pane.inner.smear.borrow().is_none());

        // Writing an arrow sequence to the PTY does not move the engine cursor:
        // only the subsequent PTY-confirmed cursor update starts the smear.
        assert_eq!(
            pane.on_key(gdk::Key::Right, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        pane.after_input();
        assert!(
            pane.inner.smear.borrow().is_none(),
            "PTY input alone must not start a smear"
        );
        assert!(pane.inner.pending_nav.get().is_some());

        pane.inner
            .session
            .borrow_mut()
            .feed(b"\x1b[2;20H");
        pane.after_input();
        {
            let smear = pane.inner.smear.borrow().expect("PTY move starts smear");
            assert!(smear.front_progress() < 1.0);
            assert!(smear.rear_progress() == 0.0);
        }

        // A one-cell arrow tap must smear too, with the restrained lifetime.
        pane.inner.session.borrow_mut().feed(b"\x1b[2;20H");
        pane.after_input();
        assert_eq!(
            pane.on_key(gdk::Key::Left, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        pane.inner.session.borrow_mut().feed(b"\x1b[2;19H");
        pane.after_input();
        {
            let smear = pane.inner.smear.borrow().expect("one-cell smear");
            assert_eq!(smear.duration(), crate::smear::Smear::MIN_DURATION);
        }

        // Advance mid-flight, then jump diagonally to another row. The new
        // trail must start from the current visual head, not the old origin.
        pane.inner
            .smear
            .borrow_mut()
            .as_mut()
            .expect("active smear")
            .advance(0.05);
        let mid_head = pane
            .inner
            .smear
            .borrow()
            .as_ref()
            .expect("active smear")
            .visual_head();
        assert_eq!(
            pane.on_key(gdk::Key::Down, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        pane.inner.session.borrow_mut().feed(b"\x1b[5;25H");
        pane.after_input();
        {
            let smear = pane.inner.smear.borrow().expect("diagonal smear");
            assert_eq!(smear.visual_head().x, mid_head.x);
            assert_eq!(smear.visual_head().y, mid_head.y);
            assert!(should_animate(mid_head, pane.cursor_rect().unwrap()));
        }

        // Hidden cursor cancels the animation and its pending state.
        pane.inner.session.borrow_mut().feed(b"\x1b[?25l");
        pane.after_input();
        assert!(pane.inner.smear.borrow().is_none());

        // Focus loss and disabling the feature cancel an active trail.
        pane.inner
            .session
            .borrow_mut()
            .feed(b"\x1b[?25h\x1b[2;3H");
        pane.after_input();
        assert_eq!(
            pane.on_key(gdk::Key::End, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        pane.inner.session.borrow_mut().feed(b"\x1b[2;20H");
        pane.after_input();
        assert!(pane.inner.smear.borrow().is_some());
        pane.on_focus_leave();
        assert!(pane.inner.smear.borrow().is_none());

        pane.inner.session.borrow_mut().feed(b"\x1b[2;3H");
        pane.after_input();
        assert_eq!(
            pane.on_key(gdk::Key::End, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        pane.inner.session.borrow_mut().feed(b"\x1b[2;20H");
        pane.after_input();
        assert!(pane.inner.smear.borrow().is_some());
        pane.set_smear_enabled(false);
        assert!(pane.inner.smear.borrow().is_none());

        // Scrollback also drops any live trail.
        pane.set_smear_enabled(true);
        pane.inner
            .session
            .borrow_mut()
            .feed(b"\x1b[2;3H");
        pane.after_input();
        assert_eq!(
            pane.on_key(gdk::Key::End, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        pane.inner.session.borrow_mut().feed(b"\x1b[2;20H");
        pane.after_input();
        assert!(pane.inner.smear.borrow().is_some());
        pane.inner.session.borrow_mut().scroll(1);
        pane.after_input();
        assert!(pane.inner.smear.borrow().is_none());

        // A pointer drag selects and stays quiet, as does a later unrelated
        // application redraw that moves the cursor without navigation input.
        pane.set_smear_enabled(true);
        pane.inner.session.borrow_mut().feed(b"\x1b[2;3H");
        pane.after_input();
        let (x0, y0) = cell_center(&pane, 1, 8);
        let (x1, y1) = cell_center(&pane, 1, 12);
        pane.on_press(gdk::BUTTON_PRIMARY, x0, y0);
        pane.on_motion(x1, y1);
        pane.on_release(gdk::BUTTON_PRIMARY, x1, y1);
        assert!(pane.inner.pending_nav.get().is_none());
        assert!(pane.inner.smear.borrow().is_none());
        pane.inner.session.borrow_mut().feed(b"\x1b[2;10H");
        pane.after_input();
        assert!(pane.inner.smear.borrow().is_none());

        // A stale navigation marker cannot animate a later app redraw.
        pane.inner.pending_nav.set(Some(PendingNav {
            at: Instant::now() - Duration::from_millis(300),
            origin: pane.cursor_rect(),
        }));
        pane.inner.session.borrow_mut().feed(b"\x1b[2;20H");
        pane.after_input();
        assert!(pane.inner.pending_nav.get().is_none());
        assert!(pane.inner.smear.borrow().is_none());
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn fixture_click_incremental_updates_retarget_from_visual_head() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let body = r#"#!/bin/sh
stty -echo -icanon min 1 time 0
printf '\033[2J\033[2;1HPROMPT_READY 0123456789abcdefghijklmnopqrstuvwxyz'
printf '\033[2;10H'
dd bs=1 count=24 2>/dev/null >/dev/null
printf '\033[2;12H'
dd bs=1 count=1 2>/dev/null >/dev/null
printf '\033[2;14H'
dd bs=1 count=1 2>/dev/null >/dev/null
printf '\033[2;16H'
dd bs=1 count=1 2>/dev/null >/dev/null
printf '\033[2;18H'
"#;
        let Some(script) = fixture_script("click-incremental", body) else {
            return;
        };
        let theme_path = temp_theme_path("click-incremental");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(
            &app,
            &theme,
            script.to_str().unwrap_or("/bin/sh"),
        );
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");

        pump_visible(&pane, "PROMPT_READY");
        assert!(pump_until_cursor_column(&pane, 9, Duration::from_secs(1)));
        let origin = pane.cursor_rect().expect("visible cursor");
        let before = pane.inner.session.borrow().cursor();
        assert_eq!((before.row, before.column), (1, 9));

        click_cell(&pane, 1, 17);
        assert!(
            pane.inner.pending_nav.get().is_some(),
            "pointer click entry point must arm the navigation marker"
        );
        assert!(
            pane.inner.smear.borrow().is_none(),
            "click alone must wait for PTY-confirmed movement"
        );

        let mut updates = 0;
        let mut previous_head: Option<SmearRect> = None;
        let mut first_duration: Option<Duration> = None;
        loop {
            let Some(chunk) = next_output_chunk(&pane, Duration::from_secs(3)) else {
                panic!("incremental click response stopped after {updates} updates");
            };
            feed_output_chunk(&pane, &chunk);
            updates += 1;
            let cursor = pane.inner.session.borrow().cursor();
            assert_eq!(cursor.row, 1);
            let (duration, head) = {
                let smear = pane.inner.smear.borrow();
                let smear = smear.as_ref().unwrap_or_else(|| {
                    panic!("incremental click update {updates} dropped the smear")
                });
                (smear.duration(), smear.visual_head())
            };
            if let Some(previous_head) = previous_head {
                assert_eq!(head.x, previous_head.x);
                assert_eq!(head.y, previous_head.y);
            }
            assert_eq!(
                duration,
                Smear::duration_for(origin, pane.cursor_rect().expect("cursor"))
            );
            first_duration.get_or_insert(duration);
            if cursor.column == 17 {
                break;
            }
            if updates == 1 {
                pane.inner
                    .smear
                    .borrow_mut()
                    .as_mut()
                    .expect("active smear")
                    .advance(0.03);
                previous_head = Some(
                    pane.inner
                        .smear
                        .borrow()
                        .as_ref()
                        .expect("active smear")
                        .visual_head(),
                );
            }
            // Acknowledge the update so the fixture emits the next small PTY
            // chunk deterministically instead of coalescing all of them.
            pane.inner.session.borrow_mut().write(b"!");
        }
        assert_eq!(updates, 4, "fixture must deliver four distinct updates");
        assert_eq!(
            pane.inner.session.borrow().cursor().column,
            17,
            "click must move the shell caret to the clicked cell"
        );
        let final_duration = pane
            .inner
            .smear
            .borrow()
            .as_ref()
            .expect("final smear")
            .duration();
        assert!(final_duration > Smear::MIN_DURATION);
        assert!(final_duration > first_duration.expect("first update duration"));

        drop(win);
        let _ = std::fs::remove_file(theme_path);
        let _ = std::fs::remove_file(script);
    }

    #[gtk::test]
    fn fixture_click_single_jump_moves_shell_caret_and_smears() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let body = r#"#!/bin/sh
stty -echo -icanon min 1 time 0
printf '\033[2J\033[2;1HPROMPT_READY 0123456789abcdefghijklmnopqrstuvwxyz'
printf '\033[2;10H'
dd bs=1 count=24 2>/dev/null >/dev/null
printf '\033[2;18H'
"#;
        let Some(script) = fixture_script("click-single", body) else {
            return;
        };
        let theme_path = temp_theme_path("click-single");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(
            &app,
            &theme,
            script.to_str().unwrap_or("/bin/sh"),
        );
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");

        pump_visible(&pane, "PROMPT_READY");
        assert!(pump_until_cursor_column(&pane, 9, Duration::from_secs(1)));
        let origin = pane.cursor_rect().expect("visible cursor");
        click_cell(&pane, 1, 17);
        assert!(pane.inner.pending_nav.get().is_some());
        assert!(pane.inner.smear.borrow().is_none());

        assert!(pump_until_cursor_column(
            &pane,
            17,
            Duration::from_secs(3)
        ));
        let cursor = pane.inner.session.borrow().cursor();
        assert_eq!((cursor.row, cursor.column), (1, 17));
        let smear = pane.inner.smear.borrow();
        let smear = smear.as_ref().expect("single jump starts smear");
        assert_eq!(
            smear.duration(),
            Smear::duration_for(origin, pane.cursor_rect().expect("cursor"))
        );
        assert!(smear.duration() > Smear::MIN_DURATION);

        drop(win);
        let _ = std::fs::remove_file(theme_path);
        let _ = std::fs::remove_file(script);
    }

    #[gtk::test]
    fn fixture_multiline_prompt_cross_line_click_smears() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let body = r#"#!/bin/sh
stty -echo -icanon min 1 time 0
printf '\033[2J\033[H\033]133;A\a'
printf 'user@host:~/Projects/Desktop-Projects/delima\r\n'
printf '> MULTILINE_READY 0123456789abcdefghijklmnopqrstuvwxyz\r\n'
printf '\033[3;10H'
dd bs=1 count=21 2>/dev/null >/dev/null
printf '\033[1;15H'
"#;
        let Some(script) = fixture_script("multiline-prompt", body) else {
            return;
        };
        let theme_path = temp_theme_path("multiline-prompt");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(
            &app,
            &theme,
            script.to_str().unwrap_or("/bin/sh"),
        );
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");

        pump_visible(&pane, "MULTILINE_READY");
        assert!(pump_until_cursor_column(&pane, 9, Duration::from_secs(1)));
        {
            let session = pane.inner.session.borrow();
            let cursor = session.cursor();
            assert_eq!((cursor.row, cursor.column), (2, 9));
            assert_eq!(session.prompt_start_line(), Some(0));
            assert!(!session.prompts().is_running());
        }
        let origin = pane.cursor_rect().expect("visible cursor");
        click_cell(&pane, 0, 14);
        assert!(pane.inner.pending_nav.get().is_some());
        assert!(pane.inner.smear.borrow().is_none());

        assert!(pump_until_cursor_column(
            &pane,
            14,
            Duration::from_secs(3)
        ));
        let cursor = pane.inner.session.borrow().cursor();
        assert_eq!((cursor.row, cursor.column), (0, 14));
        let smear = pane.inner.smear.borrow();
        let smear = smear.as_ref().expect("cross-line click starts smear");
        assert_eq!(
            smear.duration(),
            Smear::duration_for(origin, pane.cursor_rect().expect("cursor"))
        );
        assert!(smear.duration() > Smear::MIN_DURATION);

        drop(win);
        let _ = std::fs::remove_file(theme_path);
        let _ = std::fs::remove_file(script);
    }

    #[gtk::test]
    fn fixture_mouse_reporting_tui_forwards_clicks_without_smear() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let body = r#"#!/bin/sh
stty -echo -icanon min 1 time 0
printf '\033[?1049h\033[?1000h\033[?1003h\033[?1006h\033[2J\033[HTUI_READY'
report=$(dd bs=1 count=18 2>/dev/null | od -An -tx1 | tr -d ' \n')
printf '\033[?1003l\033[?1000l\033[?1006l\033[?1049lTUI:%s' "$report"
"#;
        let Some(script) = fixture_script("mouse-tui", body) else {
            return;
        };
        let theme_path = temp_theme_path("mouse-tui");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(
            &app,
            &theme,
            script.to_str().unwrap_or("/bin/sh"),
        );
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");

        pump_visible(&pane, "TUI_READY");
        assert!(mouse::mouse_reporting(pane.inner.session.borrow().mode()));
        click_cell(&pane, 2, 3);
        assert!(
            pane.inner.pending_nav.get().is_none(),
            "forwarded TUI clicks must not arm local navigation"
        );
        assert!(pane.inner.smear.borrow().is_none());

        let text = pump_visible(&pane, "TUI:1b5b3c303b343b334d1b5b3c303b343b336d");
        assert!(
            text.contains("TUI:1b5b3c303b343b334d1b5b3c303b343b336d"),
            "TUI must receive press and release SGR reports, got:\n{text}"
        );
        assert!(!text.contains("1b5b43") && !text.contains("1b5b44"));
        assert!(pane.inner.pending_nav.get().is_none());
        assert!(pane.inner.smear.borrow().is_none());

        drop(win);
        let _ = std::fs::remove_file(theme_path);
        let _ = std::fs::remove_file(script);
    }

    #[gtk::test]
    fn live_bash_multiline_prompt_navigation_click_and_word_jump() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let body = "#!/bin/sh
export PS1='delima-user@host:~/Projects/Desktop-Projects/delima
$ '
export TERM=xterm-256color
exec /bin/bash --norc --noprofile -i
";
        let Some(script) = fixture_script("bash-multiline", body) else {
            return;
        };
        let theme_path = temp_theme_path("bash-multiline");
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(
            &app,
            &theme,
            script.to_str().unwrap_or("/bin/sh"),
        );
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");

        pump_visible(&pane, "delima-user@host");
        pump_visible(&pane, "$");
        assert!(pump_until_cursor_column(&pane, 2, Duration::from_secs(1)));

        // Type a long editable prompt: twenty 'a's, a space, and five more.
        for _ in 0..20 {
            assert_eq!(
                pane.on_key(gdk::Key::a, gdk::ModifierType::empty()),
                glib::Propagation::Stop
            );
        }
        assert_eq!(
            pane.on_key(gdk::Key::space, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        for _ in 0..5 {
            assert_eq!(
                pane.on_key(gdk::Key::a, gdk::ModifierType::empty()),
                glib::Propagation::Stop
            );
        }
        assert!(pump_until_cursor_column(
            &pane,
            28,
            Duration::from_secs(3)
        ));
        assert!(
            pane.inner.smear.borrow().is_none(),
            "typing must stay trail-free"
        );
        let prompt_row = pane.inner.session.borrow().cursor().row;

        // Arrow tap: one cell, restrained lifetime.
        assert_eq!(
            pane.on_key(gdk::Key::Left, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        assert!(pump_until_cursor_column(
            &pane,
            27,
            Duration::from_secs(3)
        ));
        assert_eq!(pane.inner.session.borrow().cursor().column, 27);
        assert_eq!(
            pane.inner.smear.borrow().as_ref().expect("tap smear").duration(),
            Smear::MIN_DURATION
        );

        // Held arrows: four rapid Left taps coalesce into a larger confirmed
        // move while keeping the smear alive.
        for _ in 0..4 {
            assert_eq!(
                pane.on_key(gdk::Key::Left, gdk::ModifierType::empty()),
                glib::Propagation::Stop
            );
        }
        assert!(pump_until_cursor_column(
            &pane,
            23,
            Duration::from_secs(3)
        ));
        assert_eq!(pane.inner.session.borrow().cursor().column, 23);
        let held_duration = pane
            .inner
            .smear
            .borrow()
            .as_ref()
            .expect("held-arrow smear")
            .duration();
        assert!(held_duration > Smear::MIN_DURATION);

        // End returns to the end of the line, then Alt+B jumps one word.
        assert_eq!(
            pane.on_key(gdk::Key::End, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        assert!(pump_until_cursor_column(
            &pane,
            28,
            Duration::from_secs(3)
        ));
        assert_eq!(
            pane.on_key(gdk::Key::b, gdk::ModifierType::ALT_MASK),
            glib::Propagation::Stop
        );
        assert!(pump_until_cursor_column(
            &pane,
            23,
            Duration::from_secs(3)
        ));
        assert_eq!(pane.inner.session.borrow().cursor().column, 23);
        let word_duration = pane
            .inner
            .smear
            .borrow()
            .as_ref()
            .expect("word-jump smear")
            .duration();
        assert!(word_duration > Smear::MIN_DURATION);

        // Click eight cells left on the multiline prompt's editable line.
        let origin = pane.cursor_rect().expect("visible cursor");
        let prior_duration = pane
            .inner
            .smear
            .borrow()
            .as_ref()
            .expect("word-jump smear")
            .duration();
        click_cell(&pane, prompt_row, 15);
        assert!(pane.inner.pending_nav.get().is_some());
        assert_eq!(
            pane.inner
                .smear
                .borrow()
                .as_ref()
                .map(Smear::duration),
            Some(prior_duration),
            "click alone must not retarget the existing trail before PTY confirmation"
        );
        assert!(pump_until_cursor_column(
            &pane,
            15,
            Duration::from_secs(3)
        ));
        let cursor = pane.inner.session.borrow().cursor();
        assert_eq!(
            (cursor.row, cursor.column),
            (prompt_row, 15),
            "click must move the actual shell caret to the clicked cell"
        );
        let click_smear = pane.inner.smear.borrow();
        let click_smear = click_smear.as_ref().expect("click smear");
        assert!(click_smear.duration() > Smear::MIN_DURATION);
        assert_eq!(
            click_smear.duration(),
            Smear::duration_for(origin, pane.cursor_rect().expect("cursor"))
        );

        drop(win);
        let _ = std::fs::remove_file(theme_path);
        let _ = std::fs::remove_file(script);
    }

    #[gtk::test]
    fn alternate_screen_hides_scrollbar_and_restores_primary_viewport() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let mut lines = String::new();
        for n in 1..=40 {
            lines.push_str(&format!("line {n}\r\n"));
        }
        let theme_path = std::env::temp_dir().join(format!(
            "delima-term-alt-scroll-{}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");
        pane.inner.session.borrow_mut().feed(lines.as_bytes());
        pane.inner.session.borrow_mut().scroll(3);
        pane.sync_scrollbar();
        let scrollbar = pane.scrollbar();
        assert!(
            scrollbar.get_visible(),
            "primary history must show scrollbar"
        );
        let offset = pane.inner.session.borrow().display_offset();
        assert!(offset > 0);
        let value = pane.inner.adjustment.value();

        pane.inner
            .session
            .borrow_mut()
            .feed(b"\x1b[?1049h\x1b[?1007l\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[2J\x1b[Hfullscreen");
        pane.sync_scrollbar();
        assert!(
            !scrollbar.get_visible(),
            "fullscreen alternate grid has no local history"
        );
        assert_eq!(
            pane.inner.adjustment.upper(),
            pane.inner.session.borrow().rows() as f64
        );

        pane.inner.session.borrow_mut().feed(b"\x1b[?1049l");
        pane.sync_scrollbar();
        assert!(
            scrollbar.get_visible(),
            "primary history must restore the scrollbar on exit"
        );
        assert_eq!(pane.inner.session.borrow().display_offset(), offset);
        assert_eq!(pane.inner.adjustment.value(), value);
        let _ = std::fs::remove_file(theme_path);
    }

    #[gtk::test]
    fn typing_scrolls_back_to_bottom() {
        let _lock = crate::gtk_test_lock::lock();
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let mut pane_lines = String::new();
        for n in 1..=30 {
            pane_lines.push_str(&format!("line {n}\r\n"));
        }
        let theme_path = std::env::temp_dir().join(format!(
            "delima-term-type-scroll-{}.conf",
            std::process::id()
        ));
        let theme = ThemeManager::install_with_path(theme_path.clone());
        let app = crate::gtk_test_lock::application();
        let win = crate::window::TerminalWindow::new_with_shell_for_test(&app, &theme, "/bin/sh");
        let id = win.pane_ids_for_test()[0];
        let pane = win.pane_for_test(id).expect("pane exists");
        pane.inner.session.borrow_mut().feed(pane_lines.as_bytes());
        assert_eq!(pane.on_scroll(-4.0), glib::Propagation::Stop);
        assert!(pane.inner.session.borrow().display_offset() > 0);

        assert_eq!(
            pane.on_key(gdk::Key::a, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        assert_eq!(
            pane.inner.session.borrow().display_offset(),
            0,
            "typing while scrolled up must return to the live bottom"
        );
        let _ = std::fs::remove_file(theme_path);
    }

    #[test]
    fn dim_named_colors_are_dimmed_ansi_colors() {
        let palette = palette();
        assert_eq!(
            resolve_color(&palette, Color::Named(NamedColor::DimRed)),
            palette.ansi_color(1).mix(palette.background, 0.42)
        );
        assert_eq!(
            resolve_color(&palette, Color::Named(NamedColor::DimWhite)),
            palette.ansi_color(7).mix(palette.background, 0.42)
        );
        assert_eq!(
            resolve_color(&palette, Color::Named(NamedColor::DimForeground)),
            palette.foreground.mix(palette.background, 0.42)
        );
    }

    fn test_metrics() -> Metrics {
        Metrics {
            cell_width: 10.0,
            cell_height: 20.0,
            baseline: 15.0,
            font: gtk::pango::FontDescription::new(),
        }
    }

    #[test]
    fn cell_and_side_handles_halves_and_padding() {
        let metrics = test_metrics();
        let padding = crate::render::PADDING;
        assert_eq!(
            cell_and_side_at(&metrics, padding - 3.0, padding + 25.0, 10, 4),
            (1, 0, Side::Left)
        );
        assert_eq!(
            cell_and_side_at(&metrics, padding + 10.0 * 2.0 + 2.0, padding + 5.0, 10, 4),
            (0, 2, Side::Left)
        );
        assert_eq!(
            cell_and_side_at(&metrics, padding + 10.0 * 2.0 + 8.0, padding + 5.0, 10, 4),
            (0, 2, Side::Right)
        );
        assert_eq!(
            cell_and_side_at(&metrics, padding + 10.0 * 10.0 + 40.0, padding + 5.0, 10, 4),
            (0, 9, Side::Right)
        );
    }

    #[test]
    fn blink_alpha_curve_is_smooth_and_resets_to_solid() {
        let mut phase = BlinkPhase::default();
        // Solid hold starts at full opacity.
        assert_eq!(phase.alpha(), 1.0);
        assert!(!phase.fading());
        phase.advance(499.0);
        assert_eq!(phase.alpha(), 1.0);
        phase.advance(1.0);
        assert!(phase.fading());
        let start = phase.alpha();
        phase.advance(BLINK_FADE_MS / 2.0);
        let mid = phase.alpha();
        assert!(mid < start && mid > 0.0);
        assert!((mid - 0.5).abs() < 1e-6, "expected smooth midpoint: {mid}");
        phase.advance(BLINK_FADE_MS / 2.0);
        assert!(phase.alpha() <= 1e-9);
        assert_eq!(phase.stage(), BlinkStage::Off);
        assert!(!phase.fading());
        phase.advance(BLINK_OFF_MS);
        assert!(phase.fading());
        phase.advance(BLINK_FADE_MS / 2.0);
        assert!((phase.alpha() - 0.5).abs() < 1e-6);
        phase.advance(BLINK_FADE_MS / 2.0);
        assert!((phase.alpha() - 1.0).abs() < 1e-9);

        // Activity resets the cycle to a full solid hold, including the 500 ms
        // hold, without leaving a fade in progress.
        phase.advance(650.0);
        assert!(phase.alpha() < 1.0);
        phase.reset();
        assert_eq!(phase.alpha(), 1.0);
        assert!(!phase.fading());
        phase.advance(400.0);
        assert_eq!(phase.alpha(), 1.0);
    }
}

impl From<Modifiers> for mouse::Modifiers {
    fn from(value: Modifiers) -> Self {
        Self {
            shift: value.shift,
            alt: value.alt,
            ctrl: value.ctrl,
        }
    }
}

impl Modifiers {
    /// Converts to the mouse report modifier set.
    #[must_use]
    fn into_mouse(self) -> mouse::Modifiers {
        self.into()
    }
}
