//! The terminal engine: PTY plumbing plus one `alacritty_terminal` grid.
//!
//! Everything GTK-free lives here. The UI thread owns a [`Session`], feeds it
//! PTY bytes and asks it for the cells to paint. The reader thread only moves
//! bytes through a recycled buffer pool, so a busy grid can never block the
//! reader and a steady stream of output does not allocate per chunk.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use alacritty_terminal::event::{EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{ClipboardType, Config, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::{ClearMode, Color, CursorShape, Handler as _, Processor};

use crate::color::Rgb;
use crate::osc::{OscEvent, OscScanner, PromptMark, PromptTracker};

/// Rows of scrollback kept per pane.
pub const SCROLLBACK_LINES: usize = 10_000;

/// Size of the reader's chunk buffer.
const READ_CHUNK: usize = 64 * 1024;

/// One grid cell as the renderer needs it.
#[derive(Clone, Copy, Debug)]
pub struct RenderCell {
    /// Column index.
    pub column: usize,
    /// Visible line index (`0` is the top row).
    pub row: usize,
    /// Character, or a space for an empty cell.
    pub character: char,
    /// Resolved foreground.
    pub foreground: Rgb,
    /// Resolved background.
    pub background: Rgb,
    /// Bold.
    pub bold: bool,
    /// Italic.
    pub italic: bool,
    /// Underline decoration.
    pub underline: Underline,
    /// Strikethrough.
    pub strikeout: bool,
    /// The cell is a wide-character continuation and paints no glyph.
    pub spacer: bool,
}

/// Underline style requested by the application.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Underline {
    /// No underline.
    #[default]
    None,
    /// A single line.
    Single,
    /// Two lines.
    Double,
    /// A curly line.
    Curly,
    /// Dotted line.
    Dotted,
    /// Dashed line.
    Dashed,
}

impl Underline {
    /// Maps the engine flags.
    #[must_use]
    pub fn from_flags(flags: Flags) -> Self {
        if flags.contains(Flags::DOUBLE_UNDERLINE) {
            Self::Double
        } else if flags.contains(Flags::UNDERCURL) {
            Self::Curly
        } else if flags.contains(Flags::DOTTED_UNDERLINE) {
            Self::Dotted
        } else if flags.contains(Flags::DASHED_UNDERLINE) {
            Self::Dashed
        } else if flags.contains(Flags::UNDERLINE) {
            Self::Single
        } else {
            Self::None
        }
    }
}

fn cell_is_blank(cell: &Cell) -> bool {
    cell.c == '\0' || cell.c.is_whitespace()
}

/// Cursor description for the renderer.
#[derive(Clone, Copy, Debug)]
pub struct CursorInfo {
    /// Cursor column.
    pub column: usize,
    /// Cursor row inside the viewport.
    pub row: usize,
    /// Shape requested by the application.
    pub shape: CursorShape,
}

/// Events the engine hands to the UI.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    /// The application set a window title (`OSC 0`/`OSC 2`).
    Title(String),
    /// Clipboard store requested by the application, with its CLIPBOARD/PRIMARY target.
    ClipboardStore(ClipboardType, String),
    /// The child process ended.
    Exited,
    /// Bell.
    Bell,
}

/// Engine → UI channel sender, handed to the `alacritty_terminal` proxy.
#[derive(Clone, Debug)]
pub struct EventSink {
    sender: async_channel::Sender<SessionEvent>,
    /// PTY master, cloned for writing device-attribute replies.
    ///
    /// `Event::PtyWrite` carries terminal replies (`DA1`, `DSR`, …) that the
    /// engine produces while parsing. They are not UI events: without them
    /// `fish` waits ten seconds for the Primary Device Attributes answer to
    /// `\x1b[c` and then prints a timeout warning.
    writer: Option<Arc<std::fs::File>>,
    /// Serialises writes from the listener with the UI thread's own writes.
    write_lock: Arc<Mutex<()>>,
}

impl EventSink {
    fn new(
        sender: async_channel::Sender<SessionEvent>,
        writer: Option<Arc<std::fs::File>>,
        write_lock: Arc<Mutex<()>>,
    ) -> Self {
        Self {
            sender,
            writer,
            write_lock,
        }
    }
}

impl EventListener for EventSink {
    fn send_event(&self, event: alacritty_terminal::event::Event) {
        use alacritty_terminal::event::Event;
        let mapped = match event {
            Event::PtyWrite(text) => {
                if let Some(writer) = &self.writer {
                    let _guard = self.write_lock.lock();
                    write_pty(writer, text.as_bytes());
                }
                return;
            }
            Event::Title(title) => SessionEvent::Title(title),
            Event::ResetTitle => SessionEvent::Title(String::new()),
            Event::ClipboardStore(kind, text) => SessionEvent::ClipboardStore(kind, text),
            Event::Bell => SessionEvent::Bell,
            Event::Exit | Event::ChildExit(_) => SessionEvent::Exited,
            // `Wakeup` is covered by the reader thread's own data channel, so
            // it never has to cross this one.
            _ => return,
        };
        let _ = self.sender.try_send(mapped);
    }
}

/// Fixed grid dimensions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridSize {
    /// Columns.
    pub columns: usize,
    /// Visible rows.
    pub rows: usize,
}

impl GridSize {
    /// A reasonable starting grid used before the widget is measured.
    pub const DEFAULT: Self = Self {
        columns: 80,
        rows: 24,
    };

    /// Builds a size, clamping to at least one cell.
    #[must_use]
    pub fn new(columns: usize, rows: usize) -> Self {
        Self {
            columns: columns.max(1),
            rows: rows.max(1),
        }
    }
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// A running terminal: one grid and one PTY.
pub struct Session {
    term: Term<EventSink>,
    processor: Processor,
    size: GridSize,
    osc: OscScanner,
    prompts: PromptTracker,
    events: async_channel::Receiver<SessionEvent>,
    data: async_channel::Receiver<Vec<u8>>,
    recycle: async_channel::Sender<Vec<u8>>,
    cwd: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    wake: Option<rustix::fd::OwnedFd>,
    /// Owns the master fd and the child: dropping it hangs up the shell.
    pty: Option<alacritty_terminal::tty::Pty>,
    reader: Option<JoinHandle<()>>,
    /// Serialises UI writes with `Event::PtyWrite` replies.
    write_lock: Arc<Mutex<()>>,
    exited: bool,
    /// User preference overriding the engine's requested cursor shape.
    cursor_shape_override: Option<CursorShape>,
}

impl Session {
    /// Starts a shell in a new PTY.
    ///
    /// `cwd` seeds the child's working directory, `shell` overrides `$SHELL`.
    pub fn spawn(
        size: GridSize,
        cwd: Option<PathBuf>,
        shell: Option<OsString>,
    ) -> io::Result<Self> {
        Self::spawn_with(size, cwd, shell, SCROLLBACK_LINES)
    }

    /// Starts a shell with an explicit scrollback size.
    pub fn spawn_with(
        size: GridSize,
        cwd: Option<PathBuf>,
        shell: Option<OsString>,
        scrollback: usize,
    ) -> io::Result<Self> {
        let program = shell_program(shell);
        let options = alacritty_terminal::tty::Options {
            shell: Some(alacritty_terminal::tty::Shell::new(
                program.to_string_lossy().into_owned(),
                Vec::new(),
            )),
            working_directory: cwd,
            drain_on_exit: false,
            env: environment(),
            ..alacritty_terminal::tty::Options::default()
        };

        let window_size = WindowSize {
            num_lines: u16::try_from(size.rows).unwrap_or(u16::MAX),
            num_cols: u16::try_from(size.columns).unwrap_or(u16::MAX),
            cell_width: 8,
            cell_height: 16,
        };
        let pty = alacritty_terminal::tty::new(&options, window_size, 0)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let mut reader = pty
            .file()
            .try_clone()
            .map_err(|error| io::Error::other(error.to_string()))?;
        // A second descriptor on the same master, owned by the event sink, so
        // engine replies reach the shell even though the UI thread owns the
        // `Pty` itself.
        let writer = Arc::new(
            pty.file()
                .try_clone()
                .map_err(|error| io::Error::other(error.to_string()))?,
        );
        let write_lock = Arc::new(Mutex::new(()));

        let (sender, events) = async_channel::unbounded();
        let sink = EventSink::new(
            sender.clone(),
            Some(Arc::clone(&writer)),
            Arc::clone(&write_lock),
        );

        let config = Config {
            scrolling_history: scrollback,
            // OSC 52 may copy (never query/paste) into CLIPBOARD or PRIMARY.
            osc52: Osc52::OnlyCopy,
            ..Config::default()
        };
        let term = Term::new(config, &size, sink);

        let (wake_read, wake_write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
            .map_err(|error| io::Error::from_raw_os_error(error.raw_os_error()))?;
        let (data_tx, data) = async_channel::unbounded();
        let (recycle, recycle_rx) = async_channel::bounded::<Vec<u8>>(8);

        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let reader_events = sender.clone();
        let thread = std::thread::Builder::new()
            .name("delima-terminal-pty".into())
            .spawn(move || {
                read_loop(
                    &mut reader,
                    &wake_read,
                    &reader_stop,
                    &data_tx,
                    &recycle_rx,
                    &reader_events,
                );
            })?;

        Ok(Self {
            term,
            processor: Processor::new(),
            size,
            osc: OscScanner::new(),
            prompts: PromptTracker::new(),
            events,
            data,
            recycle,
            cwd: None,
            stop,
            wake: Some(wake_write),
            pty: Some(pty),
            reader: Some(thread),
            write_lock,
            exited: false,
            cursor_shape_override: None,
        })
    }

    /// Engine event stream (titles, clipboard, exit).
    pub fn events(&self) -> async_channel::Receiver<SessionEvent> {
        self.events.clone()
    }

    /// Stream of PTY output chunks.
    ///
    /// The UI awaits this on the main loop and feeds every chunk into the grid;
    /// the reader thread never touches the engine.
    pub fn data_receiver(&self) -> async_channel::Receiver<Vec<u8>> {
        self.data.clone()
    }

    /// Sink that returns consumed chunk buffers to the reader.
    pub fn recycle_sender(&self) -> async_channel::Sender<Vec<u8>> {
        self.recycle.clone()
    }

    /// Feeds PTY bytes into the engine and records `OSC 7`/`OSC 133` marks.
    ///
    /// The chunk is advanced up to each mark in turn rather than in one go: a
    /// prompt mark names the cursor position it arrived at, and by the end of a
    /// chunk holding a command's whole output that position is long gone.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.osc.scan(bytes);
        let mut consumed = 0usize;
        for (offset, event) in self.osc.drain() {
            if offset + 1 > consumed {
                self.processor
                    .advance(&mut self.term, &bytes[consumed..=offset]);
                consumed = offset + 1;
            }
            match event {
                OscEvent::Cwd(path) => self.cwd = Some(path),
                OscEvent::Prompt(mark) => self.record_prompt(mark),
            }
        }
        if consumed < bytes.len() {
            self.processor.advance(&mut self.term, &bytes[consumed..]);
        }
    }

    /// Records an `OSC 133` mark against the current cursor line.
    pub fn record_prompt(&mut self, mark: PromptMark) {
        let grid = self.term.grid();
        self.prompts
            .record(mark, grid.cursor.point.line.0, grid.history_size());
        self.prompts.trim(grid.history_size(), grid.screen_lines());
    }

    /// Prompt marks seen so far.
    pub fn prompts(&self) -> &PromptTracker {
        &self.prompts
    }

    /// Directory last reported by the shell (`OSC 7`).
    pub fn cwd(&self) -> Option<&std::path::Path> {
        self.cwd.as_deref()
    }

    /// Writes bytes to the shell.
    pub fn write(&mut self, bytes: &[u8]) {
        let Some(pty) = self.pty.as_ref() else {
            return;
        };
        let _guard = self.write_lock.lock();
        write_pty(pty.file(), bytes);
    }

    /// Resizes the grid and the PTY window together.
    ///
    /// The grid is resized first so the next paint already matches the new
    /// dimensions; the kernel then signals `SIGWINCH` to the child, which
    /// redraws into the space that exists.
    pub fn resize(&mut self, size: GridSize) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.term.resize(size);
        if let Some(pty) = self.pty.as_ref() {
            let window_size = rustix::termios::Winsize {
                ws_row: u16::try_from(size.rows).unwrap_or(u16::MAX),
                ws_col: u16::try_from(size.columns).unwrap_or(u16::MAX),
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let _ = rustix::termios::tcsetwinsize(pty.file(), window_size);
        }
    }

    /// Scrolls the viewport by `delta` lines (positive scrolls up).
    pub fn scroll(&mut self, delta: i32) {
        self.term.scroll_display(Scroll::Delta(delta));
    }

    /// Publishes the configured cursor shape to the engine view.
    pub fn set_cursor_shape_override(&mut self, shape: Option<CursorShape>) {
        self.cursor_shape_override = shape;
    }

    /// Clears the visible screen and all scrollback history.
    ///
    /// Mirrors `CSI 2 J` followed by `CSI 3 J`: the viewport is emptied and the
    /// history buffer is dropped, while the shell and its cursor stay alive.
    pub fn clear_scrollback(&mut self) {
        self.term.clear_screen(ClearMode::All);
        self.term.clear_screen(ClearMode::Saved);
        self.prompts.clear_stamps();
    }

    /// Scrollback size in lines.
    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    /// Current display offset (lines scrolled up from the bottom).
    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// Active terminal modes.
    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    /// Whether the application is currently asking for mouse reports.
    pub fn mouse_reporting(&self) -> bool {
        self.term.mode().intersects(
            TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG,
        )
    }

    /// Cursor position and shape.
    ///
    /// `row` is the viewport row: the grid line shifted by the display offset,
    /// so a cursor parked below a scrolled-back viewport reports a row past the
    /// last visible one and the renderer skips it.
    pub fn cursor(&self) -> CursorInfo {
        let grid = self.term.grid();
        let point = grid.cursor.point;
        let shape = if self.term.mode().contains(TermMode::SHOW_CURSOR) {
            self.cursor_shape_override
                .unwrap_or_else(|| self.term.cursor_style().shape)
        } else {
            CursorShape::Hidden
        };
        let row = point.line.0 + grid.display_offset() as i32;
        CursorInfo {
            column: point.column.0,
            row: row.max(0) as usize,
            shape,
        }
    }

    /// Cursor position as a grid point, including history lines.
    pub fn cursor_point(&self) -> Point {
        self.term.grid().cursor.point
    }

    /// Whether the child process has ended.
    pub fn exited(&self) -> bool {
        self.exited
    }

    /// Marks the child as gone, after an `Exited` event.
    pub fn mark_exited(&mut self) {
        self.exited = true;
    }

    /// Visible rows.
    pub fn rows(&self) -> usize {
        self.size.rows
    }

    /// Visible columns.
    pub fn columns(&self) -> usize {
        self.size.columns
    }

    /// Copies the viewport into `out`, resolving colors through `resolve`.
    pub fn collect_cells<F>(&self, out: &mut Vec<RenderCell>, resolve: F, selection_fill: Rgb)
    where
        F: Fn(Color) -> Rgb,
    {
        out.clear();
        let grid = self.term.grid();
        let columns = grid.columns();
        let rows = grid.screen_lines();
        let offset = grid.display_offset();
        let selection = self
            .term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(&self.term));
        let hidden = CursorShape::Hidden;

        for row in 0..rows {
            let line = Line(row as i32 - offset as i32);
            for column in 0..columns {
                let cell: &Cell = &grid[line][Column(column)];
                let mut foreground = resolve(cell.fg);
                let mut background = resolve(cell.bg);
                if cell.flags.contains(Flags::DIM) {
                    // SGR 2 fades the glyph, never the cell fill: dimming the
                    // background would punch a dark rectangle into a light
                    // theme and make default-background cells look selected.
                    foreground = foreground.mix(background, 0.42);
                }
                if cell.flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut foreground, &mut background);
                }
                if cell.flags.contains(Flags::HIDDEN) {
                    foreground = background;
                }
                if let Some(range) = selection
                    && range.contains_cell(
                        &alacritty_terminal::grid::Indexed {
                            point: Point::new(line, Column(column)),
                            cell,
                        },
                        Point::new(line, Column(column)),
                        hidden,
                    )
                {
                    background = selection_fill;
                }
                out.push(RenderCell {
                    column,
                    row,
                    // Alacritty keeps a tab marker in the first cell and
                    // already advances to the tab stop. Pango must paint
                    // just one space here or it shifts the rest of the row.
                    character: if cell.c == '\t' { ' ' } else { cell.c },
                    foreground,
                    background,
                    bold: cell.flags.contains(Flags::BOLD),
                    italic: cell.flags.contains(Flags::ITALIC),
                    underline: Underline::from_flags(cell.flags),
                    strikeout: cell.flags.contains(Flags::STRIKEOUT),
                    spacer: cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER),
                });
            }
        }
    }

    /// Extracts the visible text of the viewport, one line per row.
    pub fn visible_lines(&self) -> Vec<String> {
        let grid = self.term.grid();
        let offset = grid.display_offset();
        let mut lines = Vec::with_capacity(grid.screen_lines());
        for row in 0..grid.screen_lines() {
            let line = Line(row as i32 - offset as i32);
            let mut text = String::with_capacity(grid.columns());
            for column in 0..grid.columns() {
                let cell = &grid[line][Column(column)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                text.push(cell.c);
            }
            lines.push(text.trim_end().to_owned());
        }
        lines
    }

    /// Hyperlink URI attached to a viewport cell, when it has one.
    pub fn hyperlink_at(&self, row: usize, column: usize) -> Option<String> {
        self.hyperlink_span_at(row, column)
            .map(|(uri, _, _)| uri)
    }

    /// Hyperlink URI and viewport column span attached to a cell.
    ///
    /// The span is the contiguous run of cells on `row` sharing the same
    /// `OSC 8` hyperlink, never the whole row.
    pub fn hyperlink_span_at(
        &self,
        row: usize,
        column: usize,
    ) -> Option<(String, usize, usize)> {
        let grid = self.term.grid();
        let columns = grid.columns();
        if column >= columns || row >= grid.screen_lines() {
            return None;
        }
        let line = Line(row as i32 - grid.display_offset() as i32);
        // A pointer on the trailing half of a wide glyph resolves through the
        // glyph cell that owns the hyperlink.
        let mut anchor = column;
        let initial = &grid[line][Column(column)];
        let mut wide_tail = None;
        if initial.hyperlink().is_none()
            && initial.flags.contains(Flags::WIDE_CHAR_SPACER)
            && anchor > 0
        {
            anchor -= 1;
            wide_tail = Some(column);
        }
        let hyperlink = grid[line][Column(anchor)].hyperlink()?;
        let uri = hyperlink.uri().trim();
        if uri.is_empty() {
            return None;
        }
        let uri = uri.to_owned();

        let mut start = anchor;
        while start > 0
            && grid[line][Column(start - 1)].hyperlink().as_ref() == Some(&hyperlink)
        {
            start -= 1;
        }
        let mut end = anchor + 1;
        while end < columns && grid[line][Column(end)].hyperlink().as_ref() == Some(&hyperlink) {
            end += 1;
        }
        if wide_tail.is_some_and(|tail| tail == end) && end < columns {
            end += 1;
        }

        // Trim padding cells the application may have hyperlinked along with
        // the visible text. Leading spacers and whitespace are always dropped;
        // a trailing wide-character spacer stays when it continues a visible
        // glyph so the underline covers both cells.
        while start < end {
            let cell = &grid[line][Column(start)];
            if cell.flags.intersects(
                Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER,
            ) || cell_is_blank(cell)
            {
                start += 1;
            } else {
                break;
            }
        }
        while end > start {
            let cell = &grid[line][Column(end - 1)];
            if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                end -= 1;
                continue;
            }
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                let previous = (end - 1 > start)
                    .then(|| &grid[line][Column(end - 2)]);
                if previous.is_some_and(|cell| {
                    !cell.flags.intersects(
                        Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER,
                    ) && !cell_is_blank(cell)
                }) {
                    break;
                }
                end -= 1;
                continue;
            }
            if cell_is_blank(cell) {
                end -= 1;
            } else {
                break;
            }
        }
        if start >= end || column < start || column >= end {
            return None;
        }
        Some((uri, start, end))
    }

    /// Visible text with one character per grid cell, so string indices match
    /// viewport columns.
    ///
    /// Wide-character spacer cells become spaces instead of being skipped;
    /// [`Self::visible_lines`] stays the compact text view. Every returned
    /// line keeps the full grid width so `chars().nth(column)` addresses the
    /// same cell that the pointer resolves to.
    pub fn visible_lines_aligned(&self) -> Vec<String> {
        let grid = self.term.grid();
        let offset = grid.display_offset();
        let mut lines = Vec::with_capacity(grid.screen_lines());
        for row in 0..grid.screen_lines() {
            let line = Line(row as i32 - offset as i32);
            let mut text = String::with_capacity(grid.columns());
            for column in 0..grid.columns() {
                let cell = &grid[line][Column(column)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                    || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                    || cell.c == '\0'
                {
                    text.push(' ');
                } else {
                    text.push(cell.c);
                }
            }
            lines.push(text);
        }
        lines
    }

    /// Selected text, if a selection exists.
    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string()
    }

    /// Starts a character selection at a viewport cell.
    pub fn start_selection(&mut self, row: usize, column: usize, side: Side) {
        let point = self.viewport_point(row, column);
        self.term.selection = Some(Selection::new(SelectionType::Simple, point, side));
    }

    /// Extends the active selection to a viewport cell.
    pub fn extend_selection(&mut self, row: usize, column: usize, side: Side) {
        let point = self.viewport_point(row, column);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side);
        }
    }

    /// Clears any selection.
    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    /// Maps a viewport cell to a grid point, clamped into the buffer.
    pub fn viewport_point(&self, row: usize, column: usize) -> Point {
        let grid = self.term.grid();
        let line = Line(row as i32 - grid.display_offset() as i32).grid_clamp(grid, Boundary::Grid);
        Point::new(line, Column(column.min(grid.columns().saturating_sub(1))))
    }

    /// Whether viewport row `row` is soft-wrapped into the row below it.
    pub fn wraps_to_next(&self, row: usize) -> bool {
        let grid = self.term.grid();
        if row >= grid.screen_lines() {
            return false;
        }
        let columns = grid.columns();
        if columns == 0 {
            return false;
        }
        let line = Line(row as i32 - grid.display_offset() as i32);
        grid[line][Column(columns - 1)]
            .flags
            .contains(Flags::WRAPLINE)
    }

    /// Whether two viewport rows belong to the same soft-wrapped logical line.
    pub fn same_wrapped_line(&self, row_a: usize, row_b: usize) -> bool {
        if row_a == row_b {
            return true;
        }
        let (top, bottom) = (row_a.min(row_b), row_a.max(row_b));
        if bottom >= self.term.grid().screen_lines() {
            return false;
        }
        (top..bottom).all(|row| self.wraps_to_next(row))
    }

    /// Viewport row of the newest `OSC 133` prompt start, when known.
    pub fn prompt_start_line(&self) -> Option<i32> {
        let stamp = *self.prompts.stamps().last()?;
        let grid = self.term.grid();
        let viewport_row = stamp - grid.history_size() as i64 + grid.display_offset() as i64;
        i32::try_from(viewport_row).ok()
    }

    /// Scroll delta for the next (`forward`) or previous prompt jump.
    ///
    /// `None` when the jump would not move the view.
    pub fn prompt_scroll_delta(&self, forward: bool) -> Option<i32> {
        let grid = self.term.grid();
        let history = grid.history_size();
        let offset = grid.display_offset();
        let rows = grid.screen_lines() as i64;
        let top = history as i64 - offset as i64;
        let bottom = top + rows - 1;
        let jump =
            crate::osc::plan_prompt_jump(self.prompts.stamps(), top, bottom, offset, forward);
        let delta = match jump {
            crate::osc::PromptJump::Stamp(stamp) => {
                crate::osc::scroll_delta_to_stamp(stamp, history, offset)
            }
            crate::osc::PromptJump::Bottom => -(offset as i32),
            crate::osc::PromptJump::Stay => return None,
        };
        (delta != 0).then_some(delta)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(wake) = self.wake.take() {
            let _ = rustix::io::write(&wake, &[1u8]);
        }
        if let Some(thread) = self.reader.take() {
            let _ = thread.join();
        }
        // An interactive shell can catch the SIGHUP that `Pty::drop` sends
        // during its startup window and keep running, while `Pty::drop` waits
        // for the child with the master fd still open. Queue EOF repeatedly
        // until `Pty::drop` finishes so the shell's input loop also exits.
        let done = Arc::new(AtomicBool::new(false));
        let closer = self
            .pty
            .as_ref()
            .and_then(|pty| pty.file().try_clone().ok())
            .map(|mut master| {
                let done = Arc::clone(&done);
                std::thread::spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        let _ = master.write(&[0x04]);
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                })
            });
        // Dropping the PTY sends SIGHUP and reaps the child.
        drop(self.pty.take());
        done.store(true, Ordering::Relaxed);
        if let Some(closer) = closer {
            let _ = closer.join();
        }
    }
}

/// Program to exec: the explicit override, then `$SHELL`, then `/bin/sh`.
fn shell_program(shell: Option<OsString>) -> PathBuf {
    if let Some(shell) = shell
        && !shell.is_empty()
    {
        return PathBuf::from(shell);
    }
    if let Some(shell) = std::env::var_os("SHELL")
        && !shell.is_empty()
    {
        return PathBuf::from(shell);
    }
    PathBuf::from("/bin/sh")
}

/// Environment additions the shell needs to render correctly.
fn environment() -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert("TERM".to_owned(), "xterm-256color".to_owned());
    env.insert("COLORTERM".to_owned(), "truecolor".to_owned());
    env.insert("TERM_PROGRAM".to_owned(), "delima-terminal".to_owned());
    env
}

/// Writes every byte, waiting out a full PTY buffer instead of dropping input.
///
/// The master fd is non-blocking, so a short write is retried only after
/// `poll` says the descriptor accepts more.
fn write_pty(file: &std::fs::File, bytes: &[u8]) {
    // `Write` is implemented for `&File`, so the shared handle writes without
    // owning or duplicating the descriptor.
    let mut handle = file;
    let mut remaining = bytes;
    let mut waits = 0;
    while !remaining.is_empty() {
        match handle.write(remaining) {
            Ok(0) => return,
            Ok(written) => remaining = &remaining[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                waits += 1;
                if waits > 32 || !wait_writable(file) {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

fn wait_writable(file: &std::fs::File) -> bool {
    let mut fds = [rustix::event::PollFd::new(
        file,
        rustix::event::PollFlags::OUT,
    )];
    rustix::event::poll(&mut fds, 100).is_ok_and(|ready| ready > 0)
}

/// Blocking reader: waits for the PTY or the wake pipe, never busy-loops.
fn read_loop(
    reader: &mut std::fs::File,
    wake: &rustix::fd::OwnedFd,
    stop: &AtomicBool,
    data: &async_channel::Sender<Vec<u8>>,
    recycle: &async_channel::Receiver<Vec<u8>>,
    events: &async_channel::Sender<SessionEvent>,
) {
    loop {
        let mut fds = [
            rustix::event::PollFd::new(&*reader, rustix::event::PollFlags::IN),
            rustix::event::PollFd::new(wake, rustix::event::PollFlags::IN),
        ];
        match rustix::event::poll(&mut fds, -1) {
            Ok(ready) if ready > 0 => {}
            Ok(_) => break,
            Err(error) if error == rustix::io::Errno::INTR => continue,
            Err(_) => break,
        }
        if stop.load(Ordering::Relaxed) || fds[1].revents().contains(rustix::event::PollFlags::IN) {
            break;
        }
        if !fds[0]
            .revents()
            .intersects(rustix::event::PollFlags::IN | rustix::event::PollFlags::HUP)
        {
            continue;
        }

        let mut buffer = recycle.try_recv().unwrap_or_default();
        buffer.resize(READ_CHUNK, 0);
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                buffer.truncate(count);
                // A full data channel means the UI stopped draining (a closed
                // window); the shell's output is no longer wanted.
                if data.try_send(buffer).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
    let _ = events.try_send(SessionEvent::Exited);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn underline_maps_every_engine_flag() {
        assert_eq!(Underline::from_flags(Flags::empty()), Underline::None);
        assert_eq!(Underline::from_flags(Flags::UNDERLINE), Underline::Single);
        assert_eq!(
            Underline::from_flags(Flags::DOUBLE_UNDERLINE),
            Underline::Double
        );
        assert_eq!(Underline::from_flags(Flags::UNDERCURL), Underline::Curly);
        assert_eq!(
            Underline::from_flags(Flags::DOTTED_UNDERLINE),
            Underline::Dotted
        );
        assert_eq!(
            Underline::from_flags(Flags::DASHED_UNDERLINE),
            Underline::Dashed
        );
    }

    #[test]
    fn grid_size_clamps_to_one_cell() {
        let size = GridSize::new(0, 0);
        assert_eq!(size.columns, 1);
        assert_eq!(size.rows, 1);
        assert_eq!(size.screen_lines(), 1);
    }

    #[test]
    fn explicit_shell_wins_over_the_environment() {
        assert_eq!(
            shell_program(Some(OsString::from("/usr/bin/fish"))),
            PathBuf::from("/usr/bin/fish")
        );
        let fallback = shell_program(None);
        assert!(fallback.is_absolute());
    }

    #[test]
    fn environment_advertises_truecolor() {
        let env = environment();
        assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"));
        assert_eq!(env.get("COLORTERM").map(String::as_str), Some("truecolor"));
    }

    #[test]
    fn pty_write_events_are_forwarded_to_the_writer() {
        use alacritty_terminal::event::Event;

        let (read_end, write_end) = rustix::pipe::pipe().expect("pipe");
        let writer = Arc::new(std::fs::File::from(write_end));
        let (sender, _events) = async_channel::unbounded();
        let sink = EventSink::new(sender, Some(writer), Arc::new(Mutex::new(())));
        sink.send_event(Event::PtyWrite("\x1b[?1;2c".to_owned()));

        let mut buffer = [0u8; 16];
        let count = rustix::io::read(&read_end, &mut buffer).expect("read reply");
        assert_eq!(&buffer[..count], b"\x1b[?1;2c");
    }

    /// End to end: a shell that asks for Primary Device Attributes gets the
    /// engine's reply on its stdin.
    ///
    /// This is the `fish` ten-second startup stall: the engine answered DA1
    /// into `Event::PtyWrite`, nothing forwarded it to the PTY, and the shell
    /// waited out its timeout before printing a warning.
    #[test]
    fn device_attribute_replies_reach_the_shell() {
        let Ok(mut session) =
            Session::spawn(GridSize::DEFAULT, None, Some(OsString::from("/bin/sh")))
        else {
            // No PTY available in this environment.
            return;
        };
        // Non-canonical input so `head` gets the five reply bytes without
        // waiting for a newline; `printf` emits DA1 and `od` prints the reply.
        session.write(b"stty -icanon min 5 time 30; printf '\\033[c'; head -c 5 | od -An -tx1\n");

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut text = String::new();
        while Instant::now() < deadline {
            while let Ok(chunk) = session.data_receiver().try_recv() {
                session.feed(&chunk);
            }
            text = session.visible_lines().join("\n");
            if text.contains("1b 5b") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            text.contains("1b 5b 3f 36 63"),
            "the DA1 reply never reached the shell:\n{text}"
        );
    }

    #[test]
    fn pty_write_without_a_writer_is_harmless() {
        use alacritty_terminal::event::Event;

        let (sender, _events) = async_channel::unbounded();
        let sink = EventSink::new(sender, None, Arc::new(Mutex::new(())));
        sink.send_event(Event::PtyWrite("\x1b[c".to_owned()));
    }

    #[test]
    fn clipboard_store_keeps_the_requested_target() {
        use alacritty_terminal::event::Event;

        let (sender, events) = async_channel::unbounded();
        let sink = EventSink::new(sender, None, Arc::new(Mutex::new(())));
        sink.send_event(Event::ClipboardStore(
            ClipboardType::Clipboard,
            "system".to_owned(),
        ));
        sink.send_event(Event::ClipboardStore(
            ClipboardType::Selection,
            "primary".to_owned(),
        ));

        match events.try_recv().expect("clipboard event") {
            SessionEvent::ClipboardStore(ClipboardType::Clipboard, text) => {
                assert_eq!(text, "system");
            }
            other => panic!("unexpected clipboard event: {other:?}"),
        }
        match events.try_recv().expect("primary event") {
            SessionEvent::ClipboardStore(ClipboardType::Selection, text) => {
                assert_eq!(text, "primary");
            }
            other => panic!("unexpected primary event: {other:?}"),
        }
    }

    #[test]
    fn upward_left_selection_includes_the_first_cell() {
        let Ok(mut session) =
            Session::spawn(GridSize::new(20, 4), None, Some(OsString::from("/bin/sh")))
        else {
            // No PTY available in this environment.
            return;
        };
        session.feed(b"first line\r\nsecond line");
        // A drag that starts on line 1 and moves up-left to the very start of
        // line 0 must keep column 0 selected.
        session.start_selection(1, 5, Side::Left);
        session.extend_selection(0, 0, Side::Left);
        let text = session.selection_text().expect("selection text");
        assert!(
            text.starts_with("first line"),
            "cell (0, 0) was dropped from the upward selection: {text:?}"
        );
    }

    #[test]
    fn prompt_start_and_wrapped_rows_are_reported_in_viewport_coordinates() {
        let Ok(mut session) =
            Session::spawn(GridSize::new(10, 5), None, Some(OsString::from("/bin/sh")))
        else {
            // No PTY available in this environment.
            return;
        };
        session.feed(b"\x1b]133;A\x07$ ");
        assert_eq!(session.prompt_start_line(), Some(0));
        // "0123456789" fills row 1 and soft-wraps into row 2.
        session.feed(b"\x1b[2;1H0123456789abc");
        assert!(session.wraps_to_next(1));
        assert!(!session.wraps_to_next(2));
        assert!(session.same_wrapped_line(1, 2));
        assert!(!session.same_wrapped_line(0, 2));
    }

    #[test]
    fn alternate_screen_keeps_primary_history_and_viewport() {
        let Ok(mut session) =
            Session::spawn(GridSize::new(20, 4), None, Some(OsString::from("/bin/sh")))
        else {
            return;
        };
        let mut output = String::new();
        for line in 0..40 {
            output.push_str(&format!("primary {line}\r\n"));
        }
        session.feed(output.as_bytes());
        let history = session.history_size();
        assert!(history > 0, "expected primary scrollback history");
        session.scroll(3);
        assert_eq!(session.display_offset(), 3);
        let visible_before = session.visible_lines();

        // Enter the alternate screen, enable mouse reporting, and paint a
        // fullscreen transcript. The alternate grid has its own (zero) history.
        session.feed(b"\x1b[?1049h\x1b[?1007l\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[2J\x1b[Halt transcript");
        assert!(session.mode().contains(TermMode::ALT_SCREEN));
        assert!(!session.mode().contains(TermMode::ALTERNATE_SCROLL));
        // Mouse protocols are mutually exclusive; enabling 1000, 1002, then
        // 1003 leaves all-motion reporting active.
        assert!(session.mode().contains(TermMode::MOUSE_MOTION));
        assert!(session.mode().contains(TermMode::SGR_MOUSE));
        assert!(session.mouse_reporting());
        assert_eq!(session.history_size(), 0);
        assert_eq!(session.display_offset(), 0);
        for _ in 0..20 {
            session.feed(b"alt output\r\n");
        }
        assert_eq!(
            session.history_size(),
            0,
            "alternate grid must not grow terminal scrollback"
        );

        // Leave the TUI: the primary grid, its history, and the user's
        // scrollback viewport are restored unchanged.
        session.feed(b"\x1b[?1049l");
        assert!(!session.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(session.history_size(), history);
        assert_eq!(session.display_offset(), 3);
        assert_eq!(session.visible_lines(), visible_before);
    }

    #[test]
    fn nested_pty_fixture_swaps_screen_and_toggles_mouse_reporting() {
        use std::os::unix::fs::PermissionsExt;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let script = std::env::temp_dir().join(format!(
            "delima-alt-fixture-{}-{stamp}.sh",
            std::process::id()
        ));
        let body = r#"#!/bin/sh
stty -echo
i=1
while [ "$i" -le 40 ]; do
    printf 'primary %d\r\n' "$i"
    i=$((i + 1))
done
printf 'FIXTURE_PRIMARY'
IFS= read -r line
printf '\033[?1049h\033[?1007l\033[?1000h\033[?1002h\033[?1003h\033[?1006h\033[2J\033[H'
printf 'FIXTURE_ALT'
IFS= read -r line
printf '\033[?1003l\033[?1000l\033[?1006l\033[?1049l'
printf 'FIXTURE_BACK'
IFS= read -r line
"#;
        if let Err(error) = std::fs::write(&script, body) {
            panic!("failed to write fixture: {error}");
        }
        if let Err(error) = std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)) {
            let _ = std::fs::remove_file(&script);
            panic!("failed to chmod fixture: {error}");
        }
        let mut session =
            match Session::spawn(GridSize::new(40, 10), None, Some(script.clone().into_os_string()))
            {
                Ok(session) => session,
                Err(error) => {
                    let _ = std::fs::remove_file(&script);
                    panic!("failed to spawn fixture: {error}");
                }
            };

        let wait_for = |session: &mut Session, marker: &str| {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut text = String::new();
            while Instant::now() < deadline {
                while let Ok(chunk) = session.data_receiver().try_recv() {
                    session.feed(&chunk);
                }
                text = session.visible_lines().join("\n");
                if text.contains(marker) {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("fixture marker {marker:?} never arrived:\n{text}");
        };

        wait_for(&mut session, "FIXTURE_PRIMARY");
        assert!(!session.mode().contains(TermMode::ALT_SCREEN));
        assert!(!session.mouse_reporting());
        let primary_history = session.history_size();
        assert!(
            primary_history > 0,
            "primary fixture output must create scrollback"
        );

        session.write(b"\n");
        wait_for(&mut session, "FIXTURE_ALT");
        assert!(session.mode().contains(TermMode::ALT_SCREEN));
        assert!(!session.mode().contains(TermMode::ALTERNATE_SCROLL));
        // Mouse protocols are mutually exclusive; enabling 1000, 1002, then
        // 1003 leaves all-motion reporting active.
        assert!(session.mode().contains(TermMode::MOUSE_MOTION));
        assert!(session.mode().contains(TermMode::SGR_MOUSE));
        assert!(session.mouse_reporting());
        assert_eq!(session.history_size(), 0);
        assert_eq!(session.display_offset(), 0);

        session.write(b"\n");
        wait_for(&mut session, "FIXTURE_BACK");
        assert!(!session.mode().contains(TermMode::ALT_SCREEN));
        assert!(!session.mouse_reporting());
        assert!(
            session.history_size() >= primary_history,
            "primary scrollback was lost on alternate-screen exit"
        );
        let _ = session.write(b"\n");
        drop(session);
        let _ = std::fs::remove_file(script);
    }

    #[test]
    fn clear_scrollback_empties_screen_and_history() {
        let Ok(mut session) =
            Session::spawn(GridSize::new(20, 4), None, Some(OsString::from("/bin/sh")))
        else {
            return;
        };
        let mut output = String::new();
        for line in 0..30 {
            output.push_str(&format!("line {line}\r\n"));
        }
        session.feed(output.as_bytes());
        assert!(session.history_size() > 0);
        session.clear_scrollback();
        assert_eq!(session.history_size(), 0);
        assert_eq!(session.display_offset(), 0);
        let visible = session.visible_lines().join("\n");
        assert!(!visible.contains("line"), "screen still shows {visible:?}");
    }

    #[test]
    fn tab_before_path_advances_only_once_in_the_rendered_row() {
        let mut session =
            Session::spawn(GridSize::new(40, 2), None, Some(OsString::from("/bin/sh")))
                .expect("test PTY");
        session.feed(b"Diubah\tdi /tmp/test.rs");
        let lines = session.visible_lines_aligned();
        let span = crate::links::find_links(&lines, None).remove(0);
        assert_eq!((span.start, span.end), (11, 23));
        let mut cells = Vec::new();
        let black = Rgb::new(0, 0, 0);
        session.collect_cells(&mut cells, |_| black, black);
        let rendered: String = cells[..span.end].iter().map(|cell| cell.character).collect();
        assert_eq!(rendered, "Diubah  di /tmp/test.rs");
        assert_eq!(session.term.grid()[Line(0)][Column(6)].c, '\t');
    }

    #[test]
    fn aligned_lines_keep_one_character_per_column_for_wide_glyphs() {
        let Ok(mut session) =
            Session::spawn(GridSize::new(8, 3), None, Some(OsString::from("/bin/sh")))
        else {
            // No PTY available in this environment.
            return;
        };
        session.feed("\x1b[2J\x1b[H你a".as_bytes());
        let lines = session.visible_lines_aligned();
        let chars: Vec<char> = lines[0].chars().collect();
        assert_eq!(chars.len(), session.columns());
        assert_eq!(chars[0], '你');
        assert_eq!(chars[1], ' ');
        assert_eq!(chars[2], 'a');

        // A wide glyph that does not fit on the line leaves a leading spacer
        // at the end of the row and wraps to the next row.
        session.feed("\x1b[2J\x1b[Habcdefg你".as_bytes());
        let lines = session.visible_lines_aligned();
        let first: Vec<char> = lines[0].chars().collect();
        let second: Vec<char> = lines[1].chars().collect();
        assert_eq!(first.len(), session.columns());
        assert_eq!(first[7], ' ');
        assert_eq!(second[0], '你');
        assert_eq!(second[1], ' ');
    }

    #[test]
    fn osc8_spans_trim_padding_and_include_wide_spacers() {
        let Ok(mut session) =
            Session::spawn(GridSize::new(24, 3), None, Some(OsString::from("/bin/sh")))
        else {
            // No PTY available in this environment.
            return;
        };
        session.feed(
            b"\x1b[2J\x1b[H\x1b]8;;https://example.com\x1b\\  link  \x1b]8;;\x1b\\",
        );
        assert_eq!(
            session.hyperlink_span_at(0, 3),
            Some(("https://example.com".to_owned(), 2, 6))
        );
        assert_eq!(session.hyperlink_span_at(0, 0), None);
        assert_eq!(session.hyperlink_span_at(0, 6), None);

        session.feed(
            "\x1b[2J\x1b[H\x1b]8;;https://example.com/wide\x1b\\你\x1b]8;;\x1b\\"
                .as_bytes(),
        );
        assert_eq!(
            session.hyperlink_span_at(0, 1),
            Some(("https://example.com/wide".to_owned(), 0, 2))
        );
    }

    #[test]
    fn osc8_hyperlink_span_covers_only_linked_cells() {
        let Ok(mut session) =
            Session::spawn(GridSize::new(30, 3), None, Some(OsString::from("/bin/sh")))
        else {
            // No PTY available in this environment.
            return;
        };
        session.feed(b"prefix \x1b]8;;https://example.com\x1b\\linked\x1b]8;;\x1b\\ suffix");
        let start = session.visible_lines()[0]
            .find("linked")
            .expect("linked text");
        let end = start + "linked".len();
        assert_eq!(
            session.hyperlink_span_at(0, start + 1),
            Some(("https://example.com".to_owned(), start, end))
        );
        assert_eq!(session.hyperlink_span_at(0, start - 1), None);
        assert_eq!(session.hyperlink_span_at(0, end), None);
    }

    #[test]
    fn dim_fades_the_foreground_and_leaves_the_background_alone() {
        let Ok(mut session) =
            Session::spawn(GridSize::new(8, 2), None, Some(OsString::from("/bin/sh")))
        else {
            // No PTY available in this environment.
            return;
        };
        let background = Rgb::new(16, 18, 23);
        let foreground = Rgb::new(220, 225, 234);
        let resolve = |color: Color| match color {
            Color::Named(alacritty_terminal::vte::ansi::NamedColor::Foreground) => foreground,
            Color::Named(alacritty_terminal::vte::ansi::NamedColor::Background) => background,
            _ => Rgb::new(1, 2, 3),
        };

        // SGR 2 (dim) then SGR 0 (reset): one dim cell, one plain cell.
        session.feed(b"\x1b[2mX\x1b[0mY");
        let mut cells = Vec::new();
        session.collect_cells(&mut cells, resolve, Rgb::new(9, 9, 9));
        let dim = cells.iter().find(|cell| cell.character == 'X').unwrap();
        let plain = cells.iter().find(|cell| cell.character == 'Y').unwrap();
        assert_eq!(dim.background, background, "dim must not darken the fill");
        assert_eq!(dim.foreground, foreground.mix(background, 0.42));
        assert_eq!(plain.foreground, foreground);
        assert_eq!(plain.background, background);
    }
}
