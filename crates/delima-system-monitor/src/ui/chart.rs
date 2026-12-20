//! Rolling 60-point time-series charts drawn with Cairo.
//!
//! Charts color themselves from the widget's CSS `color` (`@cr_accent`), so a
//! light/dark or accent change is picked up on the next repaint without any
//! hard-coded palette values. Axis labels, timeline hints and the hover
//! readout pill use the same theme tokens (`@cr_surface` / `@cr_text`) with
//! accent fallbacks so they stay legible on every surface.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use gtk::DrawingArea;
use gtk::cairo;
use gtk::prelude::*;

use crate::telemetry::format_rate;

/// Number of samples kept per series.
pub const HISTORY_POINTS: usize = 60;

const FONT_FAMILY: &str = "Sans";
const AXIS_FONT_SIZE: f64 = 9.0;
const HINT_FONT_SIZE: f64 = 8.5;
const READOUT_FONT_SIZE: f64 = 9.0;
const PAD_TOP: f64 = 6.0;
const PAD_RIGHT: f64 = 2.0;
const PAD_BOTTOM: f64 = 14.0;
const AXIS_GAP: f64 = 5.0;

/// Fixed-capacity ring buffer of `f64` samples.
#[derive(Clone, Debug)]
pub struct SeriesHistory {
    points: VecDeque<f64>,
    capacity: usize,
}

impl SeriesHistory {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            points: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<f64> {
        self.points.get(index).copied()
    }

    pub fn push(&mut self, value: f64) {
        let value = if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        };
        if self.points.len() == self.capacity {
            self.points.pop_front();
        }
        self.points.push_back(value);
    }

    pub fn iter(&self) -> impl Iterator<Item = f64> + '_ {
        self.points.iter().copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChartUnit {
    Percent,
    Rate,
}

#[derive(Clone, Debug)]
struct ChartData {
    primary: SeriesHistory,
    secondary: Option<SeriesHistory>,
    fixed_max: Option<f64>,
    primary_label: Option<String>,
    secondary_label: Option<String>,
}

impl ChartData {
    fn new(fixed_max: Option<f64>, secondary: bool) -> Self {
        Self {
            primary: SeriesHistory::new(HISTORY_POINTS),
            secondary: secondary.then(|| SeriesHistory::new(HISTORY_POINTS)),
            fixed_max,
            primary_label: None,
            secondary_label: None,
        }
    }

    fn push(&mut self, primary: f64, secondary: Option<f64>) {
        self.primary.push(primary);
        if let Some(series) = self.secondary.as_mut() {
            series.push(secondary.unwrap_or(0.0));
        }
    }

    fn peak(&self) -> f64 {
        let primary = self.primary.iter().fold(0.0f64, f64::max);
        let secondary = self
            .secondary
            .as_ref()
            .map(|series| series.iter().fold(0.0f64, f64::max))
            .unwrap_or(0.0);
        primary.max(secondary)
    }

    fn unit(&self) -> ChartUnit {
        if self.fixed_max.is_some() {
            ChartUnit::Percent
        } else {
            ChartUnit::Rate
        }
    }

    fn scale_max(&self) -> f64 {
        resolve_scale_max(self.fixed_max, self.peak())
    }
}

/// A live chart widget with a primary series and an optional secondary one.
#[derive(Clone)]
pub struct SparklineChart {
    area: DrawingArea,
    data: Rc<RefCell<ChartData>>,
}

impl SparklineChart {
    /// Builds a chart `height` pixels tall. `fixed_max` pins the Y scale (100
    /// for percentage charts); `None` auto-scales to the observed peak.
    pub fn new(height: i32, fixed_max: Option<f64>, secondary: bool) -> Self {
        let area = DrawingArea::new();
        area.set_height_request(height);
        area.set_hexpand(true);
        area.add_css_class("sysmon-chart");
        let data = Rc::new(RefCell::new(ChartData::new(fixed_max, secondary)));
        let hover: Rc<Cell<Option<(f64, f64)>>> = Rc::new(Cell::new(None));
        {
            let draw_data = Rc::clone(&data);
            let draw_hover = Rc::clone(&hover);
            area.set_draw_func(move |area, cr, width, height| {
                let data = draw_data.borrow();
                let pointer = draw_hover.get();
                draw_chart(
                    area,
                    cr,
                    f64::from(width),
                    f64::from(height),
                    &data,
                    pointer,
                );
            });
        }
        {
            let motion = gtk::EventControllerMotion::new();
            let motion_hover = Rc::clone(&hover);
            let motion_area = area.downgrade();
            motion.connect_motion(move |_, x, y| {
                motion_hover.set(Some((x, y)));
                if let Some(area) = motion_area.upgrade() {
                    area.queue_draw();
                }
            });
            let leave_hover = Rc::clone(&hover);
            let leave_area = area.downgrade();
            motion.connect_leave(move |_| {
                leave_hover.set(None);
                if let Some(area) = leave_area.upgrade() {
                    area.queue_draw();
                }
            });
            area.add_controller(motion);
        }
        Self { area, data }
    }

    /// Names the series shown in the hover readout (`RX` / `TX`, `Read` /
    /// `Write`, ...).
    pub fn set_series_labels(&self, primary: &str, secondary: Option<&str>) {
        {
            let mut data = self.data.borrow_mut();
            data.primary_label = Some(primary.to_string());
            data.secondary_label = secondary.map(str::to_string);
        }
        self.area.queue_draw();
    }

    /// Appends one sample and schedules a repaint.
    pub fn push(&self, primary: f64, secondary: Option<f64>) {
        self.data.borrow_mut().push(primary, secondary);
        self.area.queue_draw();
    }

    pub fn widget(&self) -> &DrawingArea {
        &self.area
    }

    pub fn redraw(&self) {
        self.area.queue_draw();
    }
}

fn resolve_scale_max(fixed_max: Option<f64>, peak: f64) -> f64 {
    match fixed_max {
        Some(max) => max.max(1e-9),
        None => {
            if peak.is_finite() && peak > 0.0 {
                peak * 1.15
            } else {
                1024.0
            }
        }
    }
}

fn format_axis_percent(value: f64) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{value:.0}%")
    } else {
        format!("{value:.1}%")
    }
}

fn axis_labels(unit: ChartUnit, scale_max: f64) -> [String; 3] {
    match unit {
        ChartUnit::Percent => [
            format_axis_percent(scale_max),
            format_axis_percent(scale_max / 2.0),
            format_axis_percent(0.0),
        ],
        ChartUnit::Rate => [
            format_rate(scale_max),
            format_rate(scale_max / 2.0),
            "0 B/s".to_string(),
        ],
    }
}

fn format_readout(unit: ChartUnit, value: f64) -> String {
    match unit {
        ChartUnit::Percent => format!("{:.1}%", value.max(0.0)),
        ChartUnit::Rate => format_rate(value),
    }
}

fn format_hover_text(data: &ChartData, primary: f64, secondary: Option<f64>) -> String {
    let mut text = String::new();
    if let Some(label) = data.primary_label.as_deref() {
        text.push_str(label);
        text.push(' ');
    }
    text.push_str(&format_readout(data.unit(), primary));
    if let Some(secondary) = secondary {
        text.push_str("  ·  ");
        if let Some(label) = data.secondary_label.as_deref() {
            text.push_str(label);
            text.push(' ');
        }
        text.push_str(&format_readout(data.unit(), secondary));
    }
    text
}

fn sample_slot_at_x(x: f64, plot_left: f64, plot_width: f64, capacity: usize) -> Option<usize> {
    if capacity <= 1 {
        return None;
    }
    let step = plot_width / (capacity - 1) as f64;
    if step <= 0.0 {
        return None;
    }
    let slot = (x - plot_left) / step;
    if !slot.is_finite() || slot < -0.5 || slot > (capacity - 1) as f64 + 0.5 {
        return None;
    }
    Some(slot.round().clamp(0.0, (capacity - 1) as f64) as usize)
}

fn sample_value(series: &SeriesHistory, slot: usize) -> Option<f64> {
    let offset = series.capacity().saturating_sub(series.len());
    let index = slot.checked_sub(offset)?;
    series.get(index)
}

struct HoverSample {
    x: f64,
    primary: f64,
    secondary: Option<f64>,
}

fn hover_sample(
    data: &ChartData,
    pointer_x: f64,
    plot_left: f64,
    plot_width: f64,
) -> Option<HoverSample> {
    let capacity = data.primary.capacity();
    let slot = sample_slot_at_x(pointer_x, plot_left, plot_width, capacity)?;
    let primary = sample_value(&data.primary, slot)?;
    let secondary = data
        .secondary
        .as_ref()
        .and_then(|series| sample_value(series, slot));
    let step = plot_width / (capacity - 1) as f64;
    let x = plot_left + slot as f64 * step;
    Some(HoverSample {
        x,
        primary,
        secondary,
    })
}

fn series_coords(
    series: &SeriesHistory,
    plot_width: f64,
    plot_height: f64,
    pad_left: f64,
    baseline: f64,
    scale_max: f64,
) -> Vec<(f64, f64)> {
    if series.is_empty() {
        return Vec::new();
    }
    let capacity = series.capacity();
    let step = if capacity > 1 {
        plot_width / (capacity - 1) as f64
    } else {
        0.0
    };
    let offset = capacity.saturating_sub(series.len());
    series
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let x = pad_left + (offset + index) as f64 * step;
            let ratio = (value / scale_max).clamp(0.0, 1.0);
            let y = baseline - ratio * plot_height;
            (x, y)
        })
        .collect()
}

fn trace_smooth(cr: &cairo::Context, coords: &[(f64, f64)], move_to_start: bool) {
    match coords {
        [] => {}
        [(x, y)] => {
            if move_to_start {
                cr.move_to(*x, *y);
            } else {
                cr.line_to(*x, *y);
            }
        }
        [(x0, y0), (x1, y1)] => {
            if move_to_start {
                cr.move_to(*x0, *y0);
            }
            cr.line_to(*x1, *y1);
        }
        points => {
            if move_to_start {
                cr.move_to(points[0].0, points[0].1);
            }
            for index in 0..points.len() - 1 {
                let previous = if index == 0 {
                    points[0]
                } else {
                    points[index - 1]
                };
                let current = points[index];
                let next = points[index + 1];
                let after = if index + 2 < points.len() {
                    points[index + 2]
                } else {
                    next
                };
                let control1 = (
                    current.0 + (next.0 - previous.0) / 6.0,
                    current.1 + (next.1 - previous.1) / 6.0,
                );
                let control2 = (
                    next.0 - (after.0 - current.0) / 6.0,
                    next.1 - (after.1 - current.1) / 6.0,
                );
                cr.curve_to(
                    control1.0, control1.1, control2.0, control2.1, next.0, next.1,
                );
            }
        }
    }
}

fn text_width(cr: &cairo::Context, text: &str) -> f64 {
    cr.text_extents(text)
        .map(|extents| extents.width())
        .unwrap_or(0.0)
}

fn draw_text(cr: &cairo::Context, text: &str, x: f64, y: f64, align_right: bool) {
    let x = if align_right {
        x - text_width(cr, text)
    } else {
        x
    };
    cr.move_to(x, y);
    let _ = cr.show_text(text);
}

fn rounded_rect_path(cr: &cairo::Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let radius = radius.min(width / 2.0).min(height / 2.0);
    let half = std::f64::consts::FRAC_PI_2;
    cr.new_path();
    cr.arc(x + width - radius, y + radius, radius, -half, 0.0);
    cr.arc(x + width - radius, y + height - radius, radius, 0.0, half);
    cr.arc(x + radius, y + height - radius, radius, half, 2.0 * half);
    cr.arc(x + radius, y + radius, radius, 2.0 * half, 3.0 * half);
    cr.close_path();
}

#[allow(deprecated)]
fn theme_rgb(area: &DrawingArea, name: &str) -> Option<(f64, f64, f64)> {
    let color = area.style_context().lookup_color(name)?;
    Some((
        f64::from(color.red()),
        f64::from(color.green()),
        f64::from(color.blue()),
    ))
}

fn value_y(value: f64, scale_max: f64, plot_height: f64, baseline: f64) -> f64 {
    let ratio = (value / scale_max).clamp(0.0, 1.0);
    baseline - ratio * plot_height
}

fn draw_chart(
    area: &DrawingArea,
    cr: &cairo::Context,
    width: f64,
    height: f64,
    data: &ChartData,
    hover: Option<(f64, f64)>,
) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let accent = area.color();
    let (red, green, blue) = (
        f64::from(accent.red()),
        f64::from(accent.green()),
        f64::from(accent.blue()),
    );

    let unit = data.unit();
    let scale_max = data.scale_max();
    let labels = axis_labels(unit, scale_max);

    cr.select_font_face(
        FONT_FAMILY,
        cairo::FontSlant::Normal,
        cairo::FontWeight::Normal,
    );
    cr.set_font_size(AXIS_FONT_SIZE);
    let axis_width = labels
        .iter()
        .map(|label| text_width(cr, label))
        .fold(0.0f64, f64::max);
    let plot_left = (axis_width + AXIS_GAP + 1.0)
        .min((width - PAD_RIGHT - 1.0).max(1.0))
        .max(1.0);
    let plot_right = (width - PAD_RIGHT).max(plot_left + 1.0);
    let plot_width = (plot_right - plot_left).max(1.0);
    let baseline = (height - PAD_BOTTOM).max(PAD_TOP + 1.0);
    let plot_height = (baseline - PAD_TOP).max(1.0);

    // Subtle horizontal grid lines.
    cr.set_line_width(1.0);
    for ratio in [0.25, 0.5, 0.75] {
        let y = PAD_TOP + plot_height * ratio;
        let alpha = if (ratio - 0.5).abs() < 0.01 {
            0.14
        } else {
            0.08
        };
        cr.set_source_rgba(red, green, blue, alpha);
        cr.move_to(plot_left, y);
        cr.line_to(plot_left + plot_width, y);
        let _ = cr.stroke();
    }
    cr.set_source_rgba(red, green, blue, 0.18);
    cr.move_to(plot_left, baseline);
    cr.line_to(plot_left + plot_width, baseline);
    let _ = cr.stroke();

    // Y-axis scale labels in the left gutter.
    cr.set_font_size(AXIS_FONT_SIZE);
    let label_positions = [PAD_TOP, PAD_TOP + plot_height * 0.5, baseline];
    for (label, y) in labels.iter().zip(label_positions) {
        cr.set_source_rgba(red, green, blue, 0.55);
        draw_text(
            cr,
            label,
            plot_left - AXIS_GAP,
            y + AXIS_FONT_SIZE * 0.35,
            true,
        );
    }

    let primary = series_coords(
        &data.primary,
        plot_width,
        plot_height,
        plot_left,
        baseline,
        scale_max,
    );

    // Secondary series: a quieter stroke in the same accent hue.
    if let Some(secondary) = data.secondary.as_ref() {
        let coords = series_coords(
            secondary,
            plot_width,
            plot_height,
            plot_left,
            baseline,
            scale_max,
        );
        draw_series(
            cr, &coords, red, green, blue, 0.55, 1.4, false, baseline, PAD_TOP,
        );
    }

    draw_series(
        cr, &primary, red, green, blue, 1.0, 1.8, true, baseline, PAD_TOP,
    );

    // Timeline hints in the bottom corners.
    cr.select_font_face(
        FONT_FAMILY,
        cairo::FontSlant::Normal,
        cairo::FontWeight::Normal,
    );
    cr.set_font_size(HINT_FONT_SIZE);
    cr.set_source_rgba(red, green, blue, 0.45);
    let hint_y = (height - 2.0).max(baseline + HINT_FONT_SIZE);
    draw_text(cr, "60s", 0.0, hint_y, false);
    draw_text(cr, "Now", width - PAD_RIGHT, hint_y, true);

    // Interactive hover crosshair and readout pill.
    if let Some((pointer_x, _pointer_y)) = hover
        && let Some(sample) = hover_sample(data, pointer_x, plot_left, plot_width)
    {
        cr.set_source_rgba(red, green, blue, 0.35);
        cr.set_line_width(1.0);
        cr.move_to(sample.x, PAD_TOP);
        cr.line_to(sample.x, baseline);
        let _ = cr.stroke();

        if let Some(secondary) = sample.secondary {
            let y = value_y(secondary, scale_max, plot_height, baseline);
            cr.arc(sample.x, y, 2.6, 0.0, std::f64::consts::TAU);
            cr.set_source_rgba(red, green, blue, 0.65);
            let _ = cr.fill();
        }
        let y = value_y(sample.primary, scale_max, plot_height, baseline);
        cr.arc(sample.x, y, 2.8, 0.0, std::f64::consts::TAU);
        cr.set_source_rgba(red, green, blue, 1.0);
        let _ = cr.fill();

        let text = format_hover_text(data, sample.primary, sample.secondary);
        cr.select_font_face(
            FONT_FAMILY,
            cairo::FontSlant::Normal,
            cairo::FontWeight::Normal,
        );
        cr.set_font_size(READOUT_FONT_SIZE);
        let pill_h = 15.0;
        let pill_w = text_width(cr, &text) + 10.0;
        let max_x = (plot_right - pill_w).max(plot_left);
        let pill_x = (sample.x + 6.0).clamp(plot_left, max_x);
        let pill_y = PAD_TOP + 1.0;

        let (sr, sg, sb) = theme_rgb(area, "cr_surface").unwrap_or((red, green, blue));
        rounded_rect_path(cr, pill_x, pill_y, pill_w, pill_h, 3.0);
        cr.set_source_rgba(sr, sg, sb, 0.94);
        let _ = cr.fill_preserve();
        cr.set_source_rgba(red, green, blue, 0.50);
        cr.set_line_width(1.0);
        let _ = cr.stroke();

        let (tr, tg, tb) = theme_rgb(area, "cr_text").unwrap_or((red, green, blue));
        cr.set_source_rgba(tr, tg, tb, 0.95);
        draw_text(cr, &text, pill_x + 5.0, pill_y + 11.0, false);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_series(
    cr: &cairo::Context,
    coords: &[(f64, f64)],
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
    line_width: f64,
    fill: bool,
    baseline: f64,
    pad_top: f64,
) {
    if coords.is_empty() {
        return;
    }
    if fill && coords.len() >= 2 {
        cr.move_to(coords[0].0, baseline);
        cr.line_to(coords[0].0, coords[0].1);
        trace_smooth(cr, coords, false);
        cr.line_to(coords[coords.len() - 1].0, baseline);
        cr.close_path();
        let gradient = cairo::LinearGradient::new(0.0, pad_top, 0.0, baseline);
        gradient.add_color_stop_rgba(0.0, red, green, blue, 0.30 * alpha);
        gradient.add_color_stop_rgba(1.0, red, green, blue, 0.0);
        let _ = cr.set_source(&gradient);
        let _ = cr.fill();
    }
    if coords.len() == 1 {
        let (x, y) = coords[0];
        cr.arc(x, y, 2.4, 0.0, std::f64::consts::TAU);
        cr.set_source_rgba(red, green, blue, alpha);
        let _ = cr.fill();
        return;
    }
    cr.set_line_width(line_width);
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    cr.set_source_rgba(red, green, blue, alpha);
    trace_smooth(cr, coords, true);
    let _ = cr.stroke();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_the_latest_sixty_points() {
        let mut history = SeriesHistory::new(HISTORY_POINTS);
        assert!(history.is_empty());
        for value in 0..100 {
            history.push(value as f64);
        }
        assert_eq!(history.len(), HISTORY_POINTS);
        let points: Vec<f64> = history.iter().collect();
        assert_eq!(points.first().copied(), Some(40.0));
        assert_eq!(points.last().copied(), Some(99.0));
    }

    #[test]
    fn history_rejects_non_finite_and_negative_samples() {
        let mut history = SeriesHistory::new(3);
        history.push(f64::NAN);
        history.push(-5.0);
        history.push(f64::INFINITY);
        assert_eq!(history.iter().collect::<Vec<_>>(), vec![0.0, 0.0, 0.0]);
        history.push(7.0);
        assert_eq!(history.iter().collect::<Vec<_>>(), vec![0.0, 0.0, 7.0]);
        history.push(8.0);
        assert_eq!(history.iter().collect::<Vec<_>>(), vec![0.0, 7.0, 8.0]);
    }

    #[test]
    fn axis_labels_cover_percentage_and_rate_scales() {
        let percent_max = resolve_scale_max(Some(100.0), 0.0);
        assert_eq!(
            axis_labels(ChartUnit::Percent, percent_max),
            ["100%", "50%", "0%"]
        );

        let rate_max = 2.0 * 1024.0 * 1024.0;
        assert_eq!(
            axis_labels(ChartUnit::Rate, rate_max),
            ["2.0 MiB/s", "1.0 MiB/s", "0 B/s"]
        );
        assert!(resolve_scale_max(None, rate_max) > rate_max);
        assert_eq!(
            axis_labels(ChartUnit::Rate, 1024.0 * 1024.0),
            ["1.0 MiB/s", "512.0 KiB/s", "0 B/s"]
        );
        assert!(resolve_scale_max(None, 0.0) >= 1024.0);
    }

    #[test]
    fn hover_lookup_returns_the_sample_under_the_pointer() {
        let mut data = ChartData::new(Some(100.0), true);
        for value in [10.0, 20.0, 30.0] {
            data.push(value, Some(value / 2.0));
        }
        let plot_left = 10.0;
        let plot_width = 590.0;
        let step = plot_width / (HISTORY_POINTS - 1) as f64;

        let sample = hover_sample(&data, plot_left + 59.0 * step, plot_left, plot_width)
            .expect("slot 59 holds the newest sample");
        assert_eq!(sample.primary, 30.0);
        assert_eq!(sample.secondary, Some(15.0));
        assert!((sample.x - (plot_left + 59.0 * step)).abs() < 1e-9);

        assert!(hover_sample(&data, plot_left + 55.0 * step, plot_left, plot_width).is_none());
        assert!(hover_sample(&data, plot_left - step, plot_left, plot_width).is_none());
        assert_eq!(
            sample_slot_at_x(
                plot_left + 59.0 * step,
                plot_left,
                plot_width,
                HISTORY_POINTS
            ),
            Some(59)
        );
    }

    #[test]
    fn hover_readout_uses_series_labels_and_units() {
        let mut data = ChartData::new(Some(100.0), false);
        data.primary_label = Some("CPU".to_string());
        assert_eq!(format_hover_text(&data, 37.53, None), "CPU 37.5%");

        let mut rate = ChartData::new(None, true);
        rate.primary_label = Some("RX".to_string());
        rate.secondary_label = Some("TX".to_string());
        assert_eq!(
            format_hover_text(&rate, 2048.0, Some(512.0)),
            "RX 2.0 KiB/s  ·  TX 512 B/s"
        );
        assert_eq!(
            format_hover_text(&rate, 0.0, Some(0.0)),
            "RX 0 B/s  ·  TX 0 B/s"
        );
    }
}
