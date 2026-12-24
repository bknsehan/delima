//! Grid painting: cell metrics, cached per-row shaping and the cursor.
//!
//! A row is shaped once and reused until its content or attributes change, so a
//! frame repaints background rectangles and blits cached layouts instead of
//! re-shaping text. A row is split into runs at wide characters: narrow runs
//! keep Pango's own shaping (ligatures included), while every CJK/emoji glyph
//! gets its own layout pinned to its two cells, because a fallback face's
//! advance is never exactly twice the monospace cell.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gtk::cairo;
use gtk::pango;
use pangocairo::functions::show_layout;

use crate::color::{Palette, Rgb};
use crate::search::Match;
use crate::session::{CursorInfo, RenderCell, Underline};

/// Inset between the pane edge and the first cell, in logical pixels.
///
/// Text flush against the window border reads as clipped, and a caret in
/// column 0 would be half cut off; a small inset fixes both without eating
/// columns.
pub const PADDING: f64 = 6.0;

/// Cell metrics for one font size.
#[derive(Clone, Debug)]
pub struct Metrics {
    /// Width of one cell.
    pub cell_width: f64,
    /// Height of one cell.
    pub cell_height: f64,
    /// Distance from the top of a cell to the text baseline.
    pub baseline: f64,
    /// Font description used for shaping.
    pub font: pango::FontDescription,
}

impl Metrics {
    /// Measures the font against `context`.
    ///
    /// The cell width is the average advance of a ten-character sample, kept
    /// fractional: rounding it would make a long line drift out of the grid.
    #[must_use]
    pub fn measure(context: &pango::Context, family: &str, size: f64) -> Self {
        let mut font = pango::FontDescription::new();
        font.set_family(family);
        font.set_absolute_size(size * pango::SCALE as f64);

        let metrics = context.metrics(Some(&font), None);
        let ascent = f64::from(metrics.ascent()) / f64::from(pango::SCALE);

        let layout = layout_for(context, &font);
        layout.set_text("MMMMMMMMMM");
        let (sample_width, _) = layout.pixel_size();
        let cell_width = (f64::from(sample_width) / 10.0).max(1.0);

        // Measure a real shaped line: a font's line box is often taller than
        // ascent + descent, and glyphs must never bleed into the next row.
        layout.set_text("Mg");
        let (_, sample_height) = layout.pixel_size();
        let cell_height = f64::from(sample_height).max(1.0);

        Self {
            cell_width,
            cell_height,
            baseline: ascent.round() + 1.0,
            font,
        }
    }

    /// Columns and rows that fit inside the padded pane.
    ///
    /// A pixel of slack is subtracted from the height so the last row is never
    /// half-visible, which would make the shell's bottom line unreadable.
    #[must_use]
    pub fn grid(&self, width: f64, height: f64) -> crate::session::GridSize {
        let inner_width = (width - 2.0 * PADDING).max(1.0);
        let inner_height = (height - 2.0 * PADDING - 1.0).max(1.0);
        crate::session::GridSize::new(
            (inner_width / self.cell_width).floor().max(1.0) as usize,
            (inner_height / self.cell_height).floor().max(1.0) as usize,
        )
    }

    /// Left edge of `column`.
    #[must_use]
    pub fn column_x(&self, column: usize) -> f64 {
        column as f64 * self.cell_width
    }

    /// Top edge of `row`.
    #[must_use]
    pub fn row_y(&self, row: usize) -> f64 {
        row as f64 * self.cell_height
    }
}

/// Pixel x-range for a hovered link underline, clamped to the grid.
///
/// Returns `None` for an empty or out-of-grid span so callers never stroke a
/// zero-length path or one that starts left of the first column.
fn hovered_link_bounds(
    metrics: &Metrics,
    start: usize,
    end: usize,
    columns: usize,
) -> Option<(f64, f64)> {
    let end = end.min(columns);
    if start >= end {
        return None;
    }
    Some((metrics.column_x(start), metrics.column_x(end)))
}

/// Pixel-snapped horizontal edges of columns `start..end`.
///
/// Both edges come from the same fractional grid, so adjacent cells share an
/// exact boundary instead of blending separately against the backdrop.
fn column_edges(metrics: &Metrics, start: usize, end: usize) -> (f64, f64) {
    (
        (start as f64 * metrics.cell_width).round(),
        (end as f64 * metrics.cell_width).round(),
    )
}

/// Pixel-snapped vertical edges of rows `start..end`.
fn row_edges(metrics: &Metrics, start: usize, end: usize) -> (f64, f64) {
    (
        (start as f64 * metrics.cell_height).round(),
        (end as f64 * metrics.cell_height).round(),
    )
}

/// Cell-aligned rectangle `(x, y, width, height)` with shared snapped edges.
fn cell_rect(
    metrics: &Metrics,
    column: usize,
    columns: usize,
    row: usize,
    rows: usize,
) -> (f64, f64, f64, f64) {
    let (x0, x1) = column_edges(metrics, column, column + columns);
    let (y0, y1) = row_edges(metrics, row, row + rows);
    (x0, y0, x1 - x0, y1 - y0)
}

fn layout_for(context: &pango::Context, font: &pango::FontDescription) -> pango::Layout {
    let layout = pango::Layout::new(context);
    layout.set_font_description(Some(font));
    layout.set_width(-1);
    layout
}

/// One shaped run of cells.
struct RowRun {
    layout: pango::Layout,
    text: String,
    /// First column the run covers.
    column: usize,
    /// Columns the run spans.
    columns: usize,
}

impl RowRun {
    fn new(context: &pango::Context, font: &pango::FontDescription) -> Self {
        Self {
            layout: layout_for(context, font),
            text: String::new(),
            column: 0,
            columns: 0,
        }
    }
}

/// Cached runs for one row.
struct RowCache {
    hash: u64,
    runs: Vec<RowRun>,
}

/// Everything needed to paint one frame.
pub struct Frame<'a> {
    /// Palette in effect.
    pub palette: &'a Palette,
    /// Cells of the viewport, row-major.
    pub cells: &'a [RenderCell],
    /// Columns in the grid.
    pub columns: usize,
    /// Rows in the grid.
    pub rows: usize,
    /// Cursor, when visible.
    pub cursor: Option<CursorInfo>,
    /// Cursor smear polygon in logical pixels, when animating.
    pub smear: Option<[crate::smear::Point; 4]>,
    /// Search matches in the viewport.
    pub search: &'a [Match],
    /// Index of the highlighted search match.
    pub search_current: Option<usize>,
    /// Whether the pane has keyboard focus.
    pub focused: bool,
    /// Cursor opacity in `0.0..=1.0` (blink animation; `1.0` when solid).
    pub cursor_alpha: f64,
    /// Link span under the pointer, when hovering a real link.
    pub hovered_link: Option<(usize, usize, usize)>,
}

/// Cached row layouts for one pane.
pub struct Renderer {
    metrics: Metrics,
    rows: Vec<RowCache>,
}

impl Renderer {
    /// Builds a renderer with no cached rows.
    #[must_use]
    pub fn new(context: &pango::Context, family: &str, size: f64) -> Self {
        Self {
            metrics: Metrics::measure(context, family, size),
            rows: Vec::new(),
        }
    }

    /// Current metrics.
    #[must_use]
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// Re-measures after a font change, dropping every cached layout.
    pub fn set_font(&mut self, context: &pango::Context, family: &str, size: f64) {
        self.metrics = Metrics::measure(context, family, size);
        self.rows.clear();
    }

    /// Drops cached layouts, e.g. after a theme change.
    pub fn invalidate(&mut self) {
        self.rows.clear();
    }

    /// Paints one frame.
    pub fn paint(&mut self, cr: &cairo::Context, context: &pango::Context, frame: &Frame<'_>) {
        let palette = frame.palette;
        let (br, bg, bb) = palette.background.components();
        cr.set_source_rgba(br, bg, bb, palette.background_alpha);
        cr.paint().ok();

        if frame.rows == 0 || frame.columns == 0 {
            return;
        }

        if self.rows.len() != frame.rows {
            self.rows = (0..frame.rows)
                .map(|_| RowCache {
                    hash: 0,
                    runs: vec![RowRun::new(context, &self.metrics.font)],
                })
                .collect();
        }

        // Everything below is in grid space; the inset is applied once.
        cr.save().ok();
        cr.translate(PADDING, PADDING);

        self.paint_backgrounds(cr, frame);
        self.paint_search(cr, frame);

        for row in 0..frame.rows {
            let start = row * frame.columns;
            let Some(cells) = frame.cells.get(start..start + frame.columns) else {
                break;
            };
            let hash = row_hash(cells);
            let cache = &mut self.rows[row];
            if cache.hash != hash {
                cache.hash = hash;
                shape_row(cache, cells, context, &self.metrics.font);
            }
            let y = self.metrics.row_y(row);
            let band_width = self.metrics.cell_width * frame.columns as f64;

            cr.save().ok();
            // Clip to the row band so a tall glyph cannot bleed into the next
            // line. The width is left unclipped because the fractional advance
            // can put the last glyph a pixel past `columns * cell_width`.
            cr.rectangle(
                -PADDING,
                y,
                band_width + 2.0 * PADDING,
                self.metrics.cell_height,
            );
            cr.clip();
            for run in &cache.runs {
                if run.text.is_empty() {
                    continue;
                }
                cr.move_to(self.metrics.column_x(run.column), y);
                show_layout(cr, &run.layout);
            }
            cr.restore().ok();

            self.paint_decorations(cr, cells, y);
        }

        // Cursor smear, under the cursor so the head stays crisp. The tail
        // fades into the background and the geometry is clipped to the grid so
        // a fast diagonal jump can never paint over the pane chrome.
        if let Some(quad) = frame.smear {
            cr.save().ok();
            cr.rectangle(
                -PADDING,
                -PADDING,
                self.metrics.cell_width * frame.columns as f64 + 2.0 * PADDING,
                self.metrics.cell_height * frame.rows as f64 + 2.0 * PADDING,
            );
            cr.clip();
            let (r, g, b) = palette.cursor.components();
            let tail_x = (quad[0].x + quad[1].x) * 0.5 - PADDING;
            let tail_y = (quad[0].y + quad[1].y) * 0.5 - PADDING;
            let head_x = (quad[2].x + quad[3].x) * 0.5 - PADDING;
            let head_y = (quad[2].y + quad[3].y) * 0.5 - PADDING;
            let gradient = cairo::LinearGradient::new(tail_x, tail_y, head_x, head_y);
            gradient.add_color_stop_rgba(0.0, r, g, b, 0.02);
            gradient.add_color_stop_rgba(0.55, r, g, b, 0.24);
            gradient.add_color_stop_rgba(1.0, r, g, b, 0.5);
            cr.set_source(&gradient).ok();
            cr.move_to(quad[0].x - PADDING, quad[0].y - PADDING);
            for point in &quad[1..] {
                cr.line_to(point.x - PADDING, point.y - PADDING);
            }
            cr.close_path();
            cr.fill().ok();
            cr.restore().ok();
        }

        if let Some(cursor) = frame.cursor {
            self.paint_cursor(cr, palette, cursor, frame.focused, frame.cursor_alpha);
            if frame.focused
                && cursor.shape == alacritty_terminal::vte::ansi::CursorShape::Block
                && frame.cursor_alpha > 0.0
            {
                cr.push_group();
                self.paint_cursor_glyph(cr, context, frame, cursor);
                if let Ok(group) = cr.pop_group() {
                    cr.set_source(&group).ok();
                    cr.paint_with_alpha(frame.cursor_alpha.clamp(0.0, 1.0)).ok();
                }
            }
        }

        if let Some((row, start, end)) = frame.hovered_link
            && row < frame.rows
            && let Some((x0, x1)) = hovered_link_bounds(&self.metrics, start, end, frame.columns)
        {
            let y = self.metrics.row_y(row) + self.metrics.baseline + 1.5;
            let (r, g, b) = palette.accent.components();
            cr.new_path();
            cr.set_source_rgba(r, g, b, 0.9);
            cr.set_line_width(1.0);
            cr.move_to(x0, y);
            cr.line_to(x1, y);
            cr.stroke().ok();
        }

        cr.restore().ok();
    }

    /// Repaints the single glyph under a focused block cursor in the
    /// palette's cursor contrast color so the character stays readable.
    fn paint_cursor_glyph(
        &self,
        cr: &cairo::Context,
        context: &pango::Context,
        frame: &Frame<'_>,
        cursor: CursorInfo,
    ) {
        if cursor.column >= frame.columns {
            return;
        }
        let Some(index) = cursor
            .row
            .checked_mul(frame.columns)
            .and_then(|base| base.checked_add(cursor.column))
        else {
            return;
        };
        let Some(cell) = frame.cells.get(index) else {
            return;
        };
        if cell.spacer {
            return;
        }
        let mut glyph = [0u8; 4];
        let text = cell.character.encode_utf8(&mut glyph);
        let layout = layout_for(context, &self.metrics.font);
        layout.set_text(text);
        let attrs = pango::AttrList::new();
        push_run(
            &attrs,
            frame.palette.cursor_foreground,
            cell.bold,
            cell.italic,
            0,
            text.len(),
        );
        layout.set_attributes(Some(&attrs));
        let x = self.metrics.column_x(cursor.column);
        let y = self.metrics.row_y(cursor.row);
        cr.save().ok();
        cr.rectangle(x, y, self.metrics.cell_width, self.metrics.cell_height);
        cr.clip();
        cr.move_to(x, y);
        show_layout(cr, &layout);
        cr.restore().ok();
    }

    /// Fills every cell whose background differs from the terminal's default.
    ///
    /// Default cells stay unpainted, which is what lets a translucent backdrop
    /// show through.
    fn paint_backgrounds(&self, cr: &cairo::Context, frame: &Frame<'_>) {
        let palette = frame.palette;
        let metrics = &self.metrics;
        // Fractional advances keep glyphs aligned, but blending each edge
        // separately lets the backdrop bleed through adjoining opaque cells.
        cr.save().ok();
        cr.set_antialias(cairo::Antialias::None);
        for cell in frame.cells.iter().take(frame.columns * frame.rows) {
            if cell.background == palette.background {
                continue;
            }
            let (r, g, b) = cell.background.components();
            cr.set_source_rgba(r, g, b, 1.0);
            let (x, y, width, height) = cell_rect(metrics, cell.column, 1, cell.row, 1);
            cr.rectangle(x, y, width, height);
            cr.fill().ok();
        }
        cr.restore().ok();
    }

    fn paint_search(&self, cr: &cairo::Context, frame: &Frame<'_>) {
        let palette = frame.palette;
        let metrics = &self.metrics;
        cr.save().ok();
        cr.set_antialias(cairo::Antialias::None);
        for (index, highlight) in frame.search.iter().enumerate() {
            if highlight.end <= highlight.start {
                continue;
            }
            let fill = if frame.search_current == Some(index) {
                palette.search_current_background
            } else {
                palette.search_background
            };
            let (r, g, b) = fill.components();
            cr.set_source_rgba(r, g, b, 0.75);
            let (x, y, width, height) = cell_rect(
                metrics,
                highlight.start,
                highlight.end - highlight.start,
                highlight.row,
                1,
            );
            cr.rectangle(x, y, width, height);
            cr.fill().ok();
        }
        cr.restore().ok();
    }

    /// Paints underline and strikethrough runs for one row.
    ///
    /// Runs are merged so a fully underlined line is one stroke, not one per
    /// cell, and the decoration color follows the glyph color.
    fn paint_decorations(&self, cr: &cairo::Context, cells: &[RenderCell], y: f64) {
        let baseline = y + self.metrics.baseline;
        let thickness = (self.metrics.cell_height / 16.0).max(1.0);
        let strike_y = y + self.metrics.cell_height * 0.58;

        let mut run: Option<(Underline, bool, Rgb, usize, usize)> = None;
        for cell in cells {
            let style = (cell.underline, cell.strikeout, cell.foreground);
            match run {
                Some((underline, strikeout, color, start, _))
                    if (underline, strikeout, color) == style =>
                {
                    run = Some((underline, strikeout, color, start, cell.column + 1));
                }
                Some((underline, strikeout, color, start, end)) => {
                    self.paint_decoration_run(
                        cr, underline, strikeout, color, start, end, baseline, strike_y, thickness,
                    );
                    run = Some((style.0, style.1, style.2, cell.column, cell.column + 1));
                }
                None => run = Some((style.0, style.1, style.2, cell.column, cell.column + 1)),
            }
        }
        if let Some((underline, strikeout, color, start, end)) = run {
            self.paint_decoration_run(
                cr, underline, strikeout, color, start, end, baseline, strike_y, thickness,
            );
        }
    }

    /// Paints one decoration run covering cells `start..end`.
    #[allow(clippy::too_many_arguments)]
    fn paint_decoration_run(
        &self,
        cr: &cairo::Context,
        underline: Underline,
        strikeout: bool,
        color: Rgb,
        start: usize,
        end: usize,
        baseline: f64,
        strike_y: f64,
        thickness: f64,
    ) {
        if end <= start {
            return;
        }
        let x0 = self.metrics.column_x(start);
        let x1 = self.metrics.column_x(end);
        if x1 <= x0 {
            return;
        }
        cr.new_path();
        let (r, g, b) = color.components();
        cr.set_source_rgba(r, g, b, 1.0);
        cr.set_line_width(thickness);

        let line = |y: f64, from: f64, to: f64| {
            cr.new_path();
            cr.move_to(from, y);
            cr.line_to(to, y);
            cr.stroke().ok();
        };
        // Glyph bottoms sit a pixel above the baseline, so the rule hangs just
        // below it and never touches the descenders of the row above.
        let rule = baseline + thickness * 0.5;

        match underline {
            Underline::None => {}
            Underline::Single => line(rule, x0, x1),
            Underline::Double => {
                line(baseline - thickness, x0, x1);
                line(rule + thickness * 2.0, x0, x1);
            }
            Underline::Curly => {
                let amplitude = thickness;
                let period = thickness * 4.0;
                let mut x = x0;
                let mut up = true;
                cr.new_path();
                cr.move_to(x, rule);
                while x < x1 {
                    x += period / 2.0;
                    let y = rule + if up { -amplitude } else { amplitude };
                    cr.line_to(x.min(x1), y);
                    up = !up;
                }
                cr.stroke().ok();
            }
            Underline::Dotted => {
                let mut x = x0;
                cr.new_path();
                while x < x1 {
                    cr.move_to(x, rule);
                    cr.line_to((x + thickness).min(x1), rule);
                    x += thickness * 2.0;
                }
                cr.stroke().ok();
            }
            Underline::Dashed => {
                let mut x = x0;
                cr.new_path();
                while x < x1 {
                    cr.move_to(x, rule);
                    cr.line_to((x + thickness * 3.0).min(x1), rule);
                    x += thickness * 5.0;
                }
                cr.stroke().ok();
            }
        }
        if strikeout {
            line(strike_y, x0, x1);
        }
        cr.new_path();
    }

    fn paint_cursor(
        &self,
        cr: &cairo::Context,
        palette: &Palette,
        cursor: CursorInfo,
        focused: bool,
        cursor_alpha: f64,
    ) {
        use alacritty_terminal::vte::ansi::CursorShape;

        let metrics = &self.metrics;
        let (x, y, width, height) = cell_rect(metrics, cursor.column, 1, cursor.row, 1);
        let (r, g, b) = palette.cursor.components();
        // An unfocused pane dims its caret instead of hiding it, so the user
        // still sees where typing would land after a click. A focused pane
        // follows the smooth blink opacity.
        let alpha = if focused {
            cursor_alpha.clamp(0.0, 1.0)
        } else {
            0.45
        };
        cr.save().ok();
        cr.set_antialias(cairo::Antialias::None);
        cr.set_source_rgba(r, g, b, alpha);

        match cursor.shape {
            CursorShape::Hidden => {}
            CursorShape::Beam => {
                cr.rectangle(x, y, 2.0f64.min(width), height);
                cr.fill().ok();
            }
            CursorShape::Underline => {
                cr.rectangle(x, y + height - 2.0, width, 2.0);
                cr.fill().ok();
            }
            CursorShape::HollowBlock => {
                cr.set_line_width(1.5);
                cr.rectangle(x + 0.75, y + 0.75, width - 1.5, height - 1.5);
                cr.stroke().ok();
            }
            CursorShape::Block => {
                // A focused block is opaque so the cursor reads as a solid
                // caret; its glyph is repainted in `cursor_foreground` after
                // this pass. Unfocused panes keep a translucent block.
                cr.set_source_rgba(r, g, b, if focused { alpha } else { 0.28 });
                cr.rectangle(x, y, width, height);
                cr.fill().ok();
            }
        }
        cr.restore().ok();
    }
}

/// Stable hash of one row's visible state.
fn row_hash(cells: &[RenderCell]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for cell in cells {
        cell.character.hash(&mut hasher);
        cell.foreground.hash(&mut hasher);
        cell.background.hash(&mut hasher);
        cell.bold.hash(&mut hasher);
        cell.italic.hash(&mut hasher);
        cell.spacer.hash(&mut hasher);
    }
    hasher.finish()
}

/// Shapes a row into runs, splitting at wide characters.
fn shape_row(
    cache: &mut RowCache,
    cells: &[RenderCell],
    context: &pango::Context,
    font: &pango::FontDescription,
) {
    cache.runs.clear();
    let mut narrow = Narrow::new();
    let mut column = 0usize;

    for (index, cell) in cells.iter().enumerate() {
        if cell.spacer {
            // The wide character before this cell already covers the advance.
            column += 1;
            continue;
        }
        // A wide character is followed by its own spacer cell.
        let wide = cells
            .get(index + 1)
            .is_some_and(|next| next.spacer && next.column == column + 1);
        if wide {
            narrow.flush(cache, context, font, column);
            let mut run = RowRun::new(context, font);
            run.text.push(cell.character);
            run.layout.set_text(&run.text);
            let attrs = pango::AttrList::new();
            // Pango indices are UTF-8 bytes: a CJK/emoji glyph is 2–4 bytes,
            // so an end index of 1 would drop the color on the wide run.
            push_run(
                &attrs,
                cell.foreground,
                cell.bold,
                cell.italic,
                0,
                run.text.len(),
            );
            run.layout.set_attributes(Some(&attrs));
            run.column = column;
            run.columns = 2;
            cache.runs.push(run);
            // The spacer cell that follows advances the column to the next one.
            column += 1;
            narrow.start = column;
            continue;
        }
        narrow.push(cell, column);
        column += 1;
    }
    narrow.flush(cache, context, font, column);
}

/// Accumulator for the narrow (non-wide) cells of a row.
struct Narrow {
    text: String,
    start: usize,
    attrs: pango::AttrList,
    /// Color, weight, slant and the attribute span being extended.
    style: Option<(Rgb, bool, bool, usize, usize)>,
}

impl Narrow {
    fn new() -> Self {
        Self {
            text: String::new(),
            start: 0,
            attrs: pango::AttrList::new(),
            style: None,
        }
    }

    /// Appends one cell, extending or closing the current attribute run.
    fn push(&mut self, cell: &RenderCell, column: usize) {
        if self.text.is_empty() {
            self.start = column;
        }
        let byte_start = self.text.len();
        self.text.push(cell.character);
        let byte_end = self.text.len();
        let style = (cell.foreground, cell.bold, cell.italic);
        match self.style {
            Some((color, bold, italic, start, _)) if (color, bold, italic) == style => {
                self.style = Some((color, bold, italic, start, byte_end));
            }
            Some((color, bold, italic, start, end)) => {
                push_run(&self.attrs, color, bold, italic, start, end);
                self.style = Some((style.0, style.1, style.2, byte_start, byte_end));
            }
            None => self.style = Some((style.0, style.1, style.2, byte_start, byte_end)),
        }
    }

    /// Emits the accumulated text as one run ending at `column`.
    fn flush(
        &mut self,
        cache: &mut RowCache,
        context: &pango::Context,
        font: &pango::FontDescription,
        column: usize,
    ) {
        if let Some((color, bold, italic, start, end)) = self.style.take() {
            push_run(&self.attrs, color, bold, italic, start, end);
        }
        if !self.text.is_empty() {
            let mut run = RowRun::new(context, font);
            run.layout.set_text(&self.text);
            run.layout.set_attributes(Some(&self.attrs));
            run.text = std::mem::take(&mut self.text);
            run.column = self.start;
            run.columns = column.saturating_sub(self.start);
            cache.runs.push(run);
            self.attrs = pango::AttrList::new();
        }
    }
}

fn push_run(
    attributes: &pango::AttrList,
    color: Rgb,
    bold: bool,
    italic: bool,
    start: usize,
    end: usize,
) {
    let span = |attribute: pango::Attribute| {
        let mut attribute = attribute;
        attribute.set_start_index(u32::try_from(start).unwrap_or(0));
        attribute.set_end_index(u32::try_from(end).unwrap_or(0));
        attributes.insert(attribute);
    };
    span(
        pango::AttrColor::new_foreground(
            u16::from(color.r) * 257,
            u16::from(color.g) * 257,
            u16::from(color.b) * 257,
        )
        .into(),
    );
    if bold {
        span(pango::AttrInt::new_weight(pango::Weight::Bold).into());
    }
    if italic {
        span(pango::AttrInt::new_style(pango::Style::Italic).into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(character: char, foreground: Rgb, bold: bool) -> RenderCell {
        RenderCell {
            column: 0,
            row: 0,
            character,
            foreground,
            background: Rgb::new(0, 0, 0),
            bold,
            italic: false,
            underline: Underline::None,
            strikeout: false,
            spacer: false,
        }
    }

    /// Renders one row of cells and counts the ink pixels.
    fn render_ink(cells: &[RenderCell], columns: usize, rows: usize) -> usize {
        let width = (columns as f64 * 10.0) as i32 + 40;
        let height = (rows as f64 * 24.0) as i32 + 40;
        let mut surface =
            cairo::ImageSurface::create(cairo::Format::ARgb32, width, height).unwrap();
        {
            let cr = cairo::Context::new(&surface).unwrap();
            let context = pangocairo::functions::create_context(&cr);
            let mut renderer = Renderer::new(&context, "Monospace", 14.0);
            let palette = Palette::for_theme(
                true,
                tupai::AccentColor::OCEAN,
                false,
                tupai::SurfaceMode::Solid,
                100,
            );
            let frame = Frame {
                palette: &palette,
                cells,
                columns,
                rows,
                cursor: None,
                smear: None,
                search: &[],
                search_current: None,
                focused: false,
                cursor_alpha: 1.0,
                hovered_link: None,
            };
            renderer.paint(&cr, &context, &frame);
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        let mut ink = 0;
        for y in 0..height {
            for x in 0..width {
                let index = y as usize * stride + x as usize * 4;
                // The frame background is dark; anything brighter is ink.
                if data[index] > 96 || data[index + 1] > 96 || data[index + 2] > 96 {
                    ink += 1;
                }
            }
        }
        ink
    }

    fn text_cells(text: &str) -> Vec<RenderCell> {
        text.chars()
            .enumerate()
            .map(|(index, character)| RenderCell {
                column: index,
                row: 0,
                character,
                foreground: Rgb::new(240, 240, 240),
                background: Rgb::new(16, 18, 23),
                bold: false,
                italic: false,
                underline: Underline::None,
                strikeout: false,
                spacer: false,
            })
            .collect()
    }

    #[test]
    fn row_hash_tracks_every_visible_attribute() {
        let base = [cell('a', Rgb::new(1, 2, 3), false)];
        let same = [cell('a', Rgb::new(1, 2, 3), false)];
        let other_color = [cell('a', Rgb::new(1, 2, 4), false)];
        let other_weight = [cell('a', Rgb::new(1, 2, 3), true)];
        assert_eq!(row_hash(&base), row_hash(&same));
        assert_ne!(row_hash(&base), row_hash(&other_color));
        assert_ne!(row_hash(&base), row_hash(&other_weight));
    }

    #[test]
    fn hovered_link_bounds_stay_right_of_column_zero_and_clamp() {
        let metrics = Metrics {
            cell_width: 8.0,
            cell_height: 17.0,
            baseline: 13.0,
            font: pango::FontDescription::new(),
        };
        let (x0, x1) = hovered_link_bounds(&metrics, 2, 5, 10).expect("non-column-0 span");
        assert_eq!((x0, x1), (16.0, 40.0));
        assert!(x0 > 0.0);
        assert!(x0 + PADDING > PADDING);
        assert_eq!(hovered_link_bounds(&metrics, 5, 99, 10), Some((40.0, 80.0)));
        assert_eq!(hovered_link_bounds(&metrics, 5, 5, 10), None);
        assert_eq!(hovered_link_bounds(&metrics, 10, 12, 10), None);
    }

    #[test]
    fn underline_and_strikeout_paint_extra_ink() {
        let plain = text_cells("nnnnnn");
        let mut underlined = plain.clone();
        for cell in &mut underlined {
            cell.underline = Underline::Single;
        }
        let mut struck = plain.clone();
        for cell in &mut struck {
            cell.strikeout = true;
        }
        let plain_ink = render_ink(&plain, 6, 1);
        let underline_ink = render_ink(&underlined, 6, 1);
        let strike_ink = render_ink(&struck, 6, 1);
        assert!(
            underline_ink > plain_ink,
            "underline added no ink: plain={plain_ink} underlined={underline_ink}"
        );
        assert!(
            strike_ink > plain_ink,
            "strikeout added no ink: plain={plain_ink} struck={strike_ink}"
        );
    }

    #[test]
    fn every_underline_style_paints() {
        let plain = text_cells("nnnn");
        let plain_ink = render_ink(&plain, 4, 1);
        for style in [
            Underline::Single,
            Underline::Double,
            Underline::Curly,
            Underline::Dotted,
            Underline::Dashed,
        ] {
            let mut cells = plain.clone();
            for cell in &mut cells {
                cell.underline = style;
            }
            assert!(
                render_ink(&cells, 4, 1) > plain_ink,
                "{style:?} painted nothing"
            );
        }
    }

    #[test]
    fn wide_glyphs_get_their_own_run_pinned_to_two_cells() {
        let mut cells = text_cells("a你");
        // `你` covers columns 1 and 2; `b` follows at column 3.
        cells[1].column = 1;
        cells.push(RenderCell {
            column: 2,
            row: 0,
            character: ' ',
            foreground: Rgb::new(240, 240, 240),
            background: Rgb::new(16, 18, 23),
            bold: false,
            italic: false,
            underline: Underline::None,
            strikeout: false,
            spacer: true,
        });
        cells.push(RenderCell {
            column: 3,
            row: 0,
            character: 'b',
            foreground: Rgb::new(240, 240, 240),
            background: Rgb::new(16, 18, 23),
            bold: false,
            italic: false,
            underline: Underline::None,
            strikeout: false,
            spacer: false,
        });

        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 120, 60).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let context = pangocairo::functions::create_context(&cr);
        let renderer = Renderer::new(&context, "Monospace", 14.0);
        let mut cache = RowCache {
            hash: 0,
            runs: vec![RowRun::new(&context, &renderer.metrics().font)],
        };
        shape_row(&mut cache, &cells, &context, &renderer.metrics().font);
        let runs: Vec<(usize, usize, String)> = cache
            .runs
            .iter()
            .map(|run| (run.column, run.columns, run.text.clone()))
            .collect();
        assert_eq!(
            runs,
            vec![
                (0, 1, "a".to_owned()),
                (1, 2, "你".to_owned()),
                (3, 1, "b".to_owned()),
            ]
        );
    }

    #[test]
    fn pango_color_offsets_follow_utf8_bytes_not_char_counts() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 120, 60).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let context = pangocairo::functions::create_context(&cr);
        let renderer = Renderer::new(&context, "Monospace", 14.0);
        let mut cache = RowCache {
            hash: 0,
            runs: vec![RowRun::new(&context, &renderer.metrics().font)],
        };
        let mut cells = text_cells("é→red");
        for cell in &mut cells[2..] {
            cell.foreground = Rgb::new(255, 0, 0);
        }
        shape_row(&mut cache, &cells, &context, &renderer.metrics().font);
        let attrs = cache.runs[0].layout.attributes().expect("attrs");
        let mut colors = Vec::new();
        for attr in attrs.attributes() {
            if attr.type_() == pango::AttrType::Foreground
                && let Some(color) = attr.downcast_ref::<pango::AttrColor>()
            {
                colors.push((
                    attr.start_index(),
                    attr.end_index(),
                    color.color().to_str().to_string(),
                ));
            }
        }
        // "é→" is 5 UTF-8 bytes; the red run starts at byte 5, not char 2.
        let expected_start = "é→".len() as u32;
        let expected_end = "é→red".len() as u32;
        assert!(
            colors
                .iter()
                .any(|(start, end, color)| *start == expected_start
                    && *end == expected_end
                    && color == "#ffff00000000"),
            "foreground attributes were not byte-indexed: {colors:?}"
        );
    }

    fn test_palette() -> Palette {
        Palette::for_theme(
            true,
            tupai::AccentColor::OCEAN,
            false,
            tupai::SurfaceMode::Solid,
            100,
        )
    }

    fn white_block(columns: usize, rows: usize) -> Vec<RenderCell> {
        let white = Rgb::new(255, 255, 255);
        (0..columns * rows)
            .map(|i| RenderCell {
                column: i % columns,
                row: i / columns,
                background: white,
                ..cell(' ', white, false)
            })
            .collect()
    }

    /// Renders a block of opaque white cells and counts non-saturated pixels
    /// inside the block's pixel-snapped bounding rectangle.
    fn unsaturated_block_pixels(
        renderer: &mut Renderer,
        columns: usize,
        rows: usize,
    ) -> (usize, usize) {
        let palette = test_palette();
        let cells = white_block(columns, rows);
        let inner_w = (columns as f64 * renderer.metrics.cell_width).round() as i32;
        let inner_h = (rows as f64 * renderer.metrics.cell_height).round() as i32;
        let mut surface =
            cairo::ImageSurface::create(cairo::Format::ARgb32, inner_w + 4, inner_h + 4).unwrap();
        {
            let cr = cairo::Context::new(&surface).unwrap();
            cr.set_operator(cairo::Operator::Source);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            cr.paint().ok();
            cr.set_operator(cairo::Operator::Over);
            cr.set_antialias(cairo::Antialias::Best);
            let frame = Frame {
                palette: &palette,
                cells: &cells,
                columns,
                rows,
                cursor: None,
                smear: None,
                search: &[],
                search_current: None,
                focused: false,
                cursor_alpha: 1.0,
                hovered_link: None,
            };
            renderer.paint_backgrounds(&cr, &frame);
            assert_eq!(
                cr.antialias(),
                cairo::Antialias::Best,
                "paint_backgrounds changed the antialias mode"
            );
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        let mut bad = 0;
        let mut total = 0;
        for y in 0..inner_h {
            for x in 0..inner_w {
                total += 1;
                let index = y as usize * stride + x as usize * 4;
                if data[index] != 255
                    || data[index + 1] != 255
                    || data[index + 2] != 255
                    || data[index + 3] != 255
                {
                    bad += 1;
                }
            }
        }
        (bad, total)
    }

    #[test]
    fn fractional_cell_backgrounds_leave_no_seams() {
        let probe = cairo::ImageSurface::create(cairo::Format::ARgb32, 8, 4).unwrap();
        let probe_cr = cairo::Context::new(&probe).unwrap();
        let context = pangocairo::functions::create_context(&probe_cr);
        for cell_width in [8.3, 9.6, 10.0, 11.7] {
            for cell_height in [20.5, 21.0] {
                let mut renderer = Renderer::new(&context, "Monospace", 14.0);
                renderer.metrics.cell_width = cell_width;
                renderer.metrics.cell_height = cell_height;
                let (bad, total) = unsaturated_block_pixels(&mut renderer, 12, 2);
                assert_eq!(
                    bad, 0,
                    "cell {cell_width}x{cell_height}: {bad}/{total} seam pixels"
                );
            }
        }
    }

    #[test]
    fn measured_font_sizes_leave_no_seams() {
        let probe = cairo::ImageSurface::create(cairo::Format::ARgb32, 8, 4).unwrap();
        let probe_cr = cairo::Context::new(&probe).unwrap();
        let context = pangocairo::functions::create_context(&probe_cr);
        // GTK's widget context does not round glyph positions; keeping the
        // advance fractional is what exposes the seam at 18 and 23 pt.
        context.set_round_glyph_positions(false);
        for size in [18.0, 20.0, 23.0] {
            let mut renderer = Renderer::new(&context, crate::config::DEFAULT_FONT_FAMILY, size);
            let cell_width = renderer.metrics.cell_width;
            let cell_height = renderer.metrics.cell_height;
            println!("{size}pt: cell_width={cell_width}, cell_height={cell_height}");
            let (bad, total) = unsaturated_block_pixels(&mut renderer, 12, 2);
            assert_eq!(
                bad, 0,
                "{size}pt cell {cell_width}x{cell_height}: {bad}/{total} seam pixels"
            );
        }
    }

    #[test]
    fn background_equal_to_palette_is_skipped() {
        let palette = test_palette();
        let (columns, rows) = (8usize, 2usize);
        let cells: Vec<_> = (0..columns * rows)
            .map(|i| RenderCell {
                column: i % columns,
                row: i / columns,
                background: palette.background,
                ..cell(' ', palette.background, false)
            })
            .collect();
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 120, 50).unwrap();
        {
            let cr = cairo::Context::new(&surface).unwrap();
            cr.set_operator(cairo::Operator::Source);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            cr.paint().ok();
            let context = pangocairo::functions::create_context(&cr);
            let renderer = Renderer::new(&context, "Monospace", 14.0);
            let frame = Frame {
                palette: &palette,
                cells: &cells,
                columns,
                rows,
                cursor: None,
                smear: None,
                search: &[],
                search_current: None,
                focused: false,
                cursor_alpha: 1.0,
                hovered_link: None,
            };
            renderer.paint_backgrounds(&cr, &frame);
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        let painted = (0..50).any(|y| {
            (0..120).any(|x| {
                let index = y * stride + x * 4;
                data[index..index + 4].iter().any(|byte| *byte != 0)
            })
        });
        assert!(!painted, "palette-background cells were painted");
    }

    #[test]
    fn search_highlights_leave_no_seams_and_restore_antialias() {
        let palette = test_palette();
        let probe = cairo::ImageSurface::create(cairo::Format::ARgb32, 8, 4).unwrap();
        let probe_cr = cairo::Context::new(&probe).unwrap();
        let context = pangocairo::functions::create_context(&probe_cr);
        let mut renderer = Renderer::new(&context, "Monospace", 14.0);
        renderer.metrics.cell_width = 9.6;
        renderer.metrics.cell_height = 20.5;
        let search = [
            Match {
                row: 0,
                start: 0,
                end: 4,
            },
            Match {
                row: 0,
                start: 4,
                end: 8,
            },
        ];
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 90, 50).unwrap();
        {
            let cr = cairo::Context::new(&surface).unwrap();
            cr.set_operator(cairo::Operator::Source);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            cr.paint().ok();
            cr.set_operator(cairo::Operator::Over);
            cr.set_antialias(cairo::Antialias::Best);
            let frame = Frame {
                palette: &palette,
                cells: &[],
                columns: 8,
                rows: 2,
                cursor: None,
                smear: None,
                search: &search,
                search_current: None,
                focused: false,
                cursor_alpha: 1.0,
                hovered_link: None,
            };
            renderer.paint_search(&cr, &frame);
            assert_eq!(
                cr.antialias(),
                cairo::Antialias::Best,
                "paint_search changed the antialias mode"
            );
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        let inner_w = (8.0 * 9.6f64).round() as usize;
        let reference = [data[0], data[1], data[2], data[3]];
        assert!(reference[3] > 0, "search highlight painted nothing");
        for y in 0..21usize {
            for x in 0..inner_w {
                let index = y * stride + x * 4;
                assert_eq!(
                    &data[index..index + 4],
                    &reference,
                    "search seam at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn paint_cursor_restores_antialias() {
        let palette = test_palette();
        let probe = cairo::ImageSurface::create(cairo::Format::ARgb32, 8, 4).unwrap();
        let probe_cr = cairo::Context::new(&probe).unwrap();
        let context = pangocairo::functions::create_context(&probe_cr);
        let mut renderer = Renderer::new(&context, "Monospace", 14.0);
        renderer.metrics.cell_width = 9.6;
        renderer.metrics.cell_height = 20.5;
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 40, 30).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        cr.set_antialias(cairo::Antialias::Best);
        renderer.paint_cursor(
            &cr,
            &palette,
            CursorInfo {
                column: 1,
                row: 0,
                shape: alacritty_terminal::vte::ansi::CursorShape::Block,
            },
            true,
            1.0,
        );
        assert_eq!(
            cr.antialias(),
            cairo::Antialias::Best,
            "paint_cursor changed the antialias mode"
        );
    }

    #[test]
    fn glyph_ink_is_unchanged() {
        // Measured on v1.2.0 before snapping cell rectangles; glyph painting
        // must not move by a pixel.
        assert_eq!(render_ink(&text_cells("Hello, world!"), 13, 1), 298);
    }

    #[test]
    fn grid_and_offsets_follow_the_cell_size() {
        let metrics = Metrics {
            cell_width: 8.0,
            cell_height: 17.0,
            baseline: 13.0,
            font: pango::FontDescription::new(),
        };
        let size = metrics.grid(800.0, 510.0);
        assert_eq!(size.columns, 98);
        assert_eq!(size.rows, 29);
        // A sliver smaller than one cell still yields a usable grid.
        let tiny = metrics.grid(4.0, 4.0);
        assert_eq!((tiny.columns, tiny.rows), (1, 1));
        assert!((metrics.column_x(3) - 24.0).abs() < 1e-9);
        assert!((metrics.row_y(2) - 34.0).abs() < 1e-9);
    }
}
