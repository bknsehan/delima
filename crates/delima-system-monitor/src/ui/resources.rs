//! Resources tab: CPU, memory, GPU, disk/network and thermal cards.

use std::cell::RefCell;
use std::rc::Rc;

use tupai::TupaiCard;
use gtk::cairo;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, DrawingArea, Expander, FlowBox, Label, Orientation, ProgressBar,
    SelectionMode,
};

use crate::telemetry::{Snapshot, format_bytes, format_rate, format_uptime};
use crate::ui::chart::SparklineChart;

#[derive(Clone)]
struct MemoryBar {
    area: DrawingArea,
    fractions: Rc<RefCell<(f64, f64)>>,
}

impl MemoryBar {
    fn new() -> Self {
        let area = DrawingArea::new();
        area.set_height_request(14);
        area.set_hexpand(true);
        area.add_css_class("sysmon-memory-bar");
        let fractions = Rc::new(RefCell::new((0.0, 0.0)));
        let draw_fractions = Rc::clone(&fractions);
        area.set_draw_func(move |area, cr, width, height| {
            let (used, cached) = *draw_fractions.borrow();
            draw_memory_bar(area, cr, f64::from(width), f64::from(height), used, cached);
        });
        Self { area, fractions }
    }

    fn widget(&self) -> &DrawingArea {
        &self.area
    }

    fn set(&self, used_percent: f64, cached_percent: f64) {
        *self.fractions.borrow_mut() = (
            (used_percent / 100.0).clamp(0.0, 1.0),
            (cached_percent / 100.0).clamp(0.0, 1.0),
        );
        self.area.queue_draw();
    }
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

fn draw_memory_bar(
    area: &DrawingArea,
    cr: &cairo::Context,
    width: f64,
    height: f64,
    used: f64,
    cached: f64,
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
    rounded_rect_path(cr, 0.0, 0.0, width, height, height / 2.0);
    cr.set_source_rgba(red, green, blue, 0.14);
    let _ = cr.fill();

    let _ = cr.save();
    rounded_rect_path(cr, 0.0, 0.0, width, height, height / 2.0);
    cr.clip();
    let used_width = width * used;
    let cached_width = width * cached;
    if used_width > 0.0 {
        cr.rectangle(0.0, 0.0, used_width, height);
        cr.set_source_rgba(red, green, blue, 0.95);
        let _ = cr.fill();
    }
    if cached_width > 0.0 {
        let start = used_width.min(width);
        let remaining = (width - start).max(0.0);
        cr.rectangle(start, 0.0, cached_width.min(remaining), height);
        cr.set_source_rgba(red, green, blue, 0.45);
        let _ = cr.fill();
    }
    let _ = cr.restore();
}

fn metric_column(caption: &str, value: &Label) -> GtkBox {
    let cell = GtkBox::new(Orientation::Vertical, 1);
    cell.add_css_class("sysmon-metric");
    let caption = Label::new(Some(caption));
    caption.add_css_class("tupai-caption");
    caption.set_halign(Align::Start);
    value.add_css_class("sysmon-metric-value");
    value.set_halign(Align::Start);
    cell.append(&caption);
    cell.append(value);
    cell
}

fn legend_dot(alpha: f64) -> DrawingArea {
    let dot = DrawingArea::new();
    dot.set_size_request(10, 10);
    dot.set_valign(Align::Center);
    dot.add_css_class("sysmon-legend-swatch");
    dot.set_draw_func(move |area, cr, width, height| {
        let accent = area.color();
        let (red, green, blue) = (
            f64::from(accent.red()),
            f64::from(accent.green()),
            f64::from(accent.blue()),
        );
        cr.arc(
            f64::from(width) / 2.0,
            f64::from(height) / 2.0,
            4.0,
            0.0,
            std::f64::consts::TAU,
        );
        cr.set_source_rgba(red, green, blue, alpha);
        let _ = cr.fill();
    });
    dot
}

fn legend_item(caption: &str, alpha: f64) -> GtkBox {
    let item = GtkBox::new(Orientation::Horizontal, 4);
    item.add_css_class("sysmon-legend-item");
    item.append(&legend_dot(alpha));
    let label = Label::new(Some(caption));
    label.add_css_class("sysmon-legend-label");
    item.append(&label);
    item
}

fn legend_row(entries: &[(&str, f64)]) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 12);
    row.add_css_class("sysmon-legend-row");
    row.set_halign(Align::Start);
    for (caption, alpha) in entries {
        row.append(&legend_item(caption, *alpha));
    }
    row
}

/// The Resources tab widget and the handles needed to update it in place.
#[derive(Clone)]
pub struct ResourcesView {
    root: GtkBox,
    cpu_big: Label,
    cpu_model: Label,
    cpu_chart: SparklineChart,
    cpu_stats: Label,
    cpu_temp: Label,
    cpu_expander: Expander,
    core_flow: FlowBox,
    core_bars: Rc<RefCell<Vec<ProgressBar>>>,
    core_values: Rc<RefCell<Vec<Label>>>,
    memory_big: Label,
    memory_chart: SparklineChart,
    memory_bar: MemoryBar,
    memory_used: Label,
    memory_cached: Label,
    memory_available: Label,
    memory_total: Label,
    swap_bar: ProgressBar,
    swap_label: Label,
    gpu_card: TupaiCard,
    gpu_name: Label,
    gpu_busy: Label,
    gpu_chart: SparklineChart,
    gpu_vram_bar: ProgressBar,
    gpu_vram_label: Label,
    gpu_temp: Label,
    network_rx: Label,
    network_tx: Label,
    network_chart: SparklineChart,
    disk_read: Label,
    disk_write: Label,
    disk_chart: SparklineChart,
    thermals_card: TupaiCard,
    thermals_flow: FlowBox,
}

impl ResourcesView {
    pub fn new() -> Self {
        let root = GtkBox::new(Orientation::Vertical, 12);
        root.add_css_class("sysmon-resources");

        // ------------------------------------------------------------- CPU
        let cpu_card = TupaiCard::new();
        cpu_card.widget().add_css_class("sysmon-card");
        let cpu_title = Label::new(Some("CPU"));
        cpu_title.add_css_class("tupai-card-title");
        cpu_title.set_hexpand(true);
        cpu_title.set_halign(Align::Start);
        let cpu_big = Label::new(Some("0.0%"));
        cpu_big.add_css_class("sysmon-big-value");
        let cpu_header = GtkBox::new(Orientation::Horizontal, 8);
        cpu_header.append(&cpu_title);
        cpu_header.append(&cpu_big);
        cpu_card.add(&cpu_header);

        let cpu_model = Label::new(Some("Detecting CPU…"));
        cpu_model.add_css_class("tupai-caption");
        cpu_model.set_halign(Align::Start);
        cpu_model.set_ellipsize(gtk::pango::EllipsizeMode::End);
        cpu_card.add(&cpu_model);

        let cpu_chart = SparklineChart::new(112, Some(100.0), false);
        cpu_chart.set_series_labels("CPU", None);
        cpu_card.add(cpu_chart.widget());

        let cpu_stats = Label::new(Some("Load — · Uptime —"));
        cpu_stats.add_css_class("tupai-caption");
        cpu_stats.set_halign(Align::Start);
        cpu_stats.set_hexpand(true);
        cpu_stats.set_wrap(true);
        cpu_stats.set_xalign(0.0);
        let cpu_temp = Label::new(None);
        cpu_temp.add_css_class("sysmon-temp");
        cpu_temp.set_halign(Align::End);
        cpu_temp.set_valign(Align::Start);
        cpu_temp.set_visible(false);
        let stats_row = GtkBox::new(Orientation::Horizontal, 8);
        stats_row.append(&cpu_stats);
        stats_row.append(&cpu_temp);
        cpu_card.add(&stats_row);

        let cpu_expander = Expander::new(Some("Per-core utilization"));
        cpu_expander.set_expanded(true);
        cpu_expander.add_css_class("sysmon-core-expander");
        let core_flow = FlowBox::new();
        core_flow.set_selection_mode(SelectionMode::None);
        core_flow.set_column_spacing(12);
        core_flow.set_row_spacing(6);
        core_flow.set_max_children_per_line(4);
        core_flow.set_homogeneous(true);
        core_flow.add_css_class("sysmon-core-flow");
        cpu_expander.set_child(Some(&core_flow));
        cpu_card.add(&cpu_expander);
        let core_bars = Rc::new(RefCell::new(Vec::new()));
        let core_values = Rc::new(RefCell::new(Vec::new()));

        // ---------------------------------------------------------- Memory
        let memory_card = TupaiCard::new();
        memory_card.widget().add_css_class("sysmon-card");
        let memory_title = Label::new(Some("Memory & Swap"));
        memory_title.add_css_class("tupai-card-title");
        memory_title.set_hexpand(true);
        memory_title.set_halign(Align::Start);
        let memory_big = Label::new(Some("0.0%"));
        memory_big.add_css_class("sysmon-big-value");
        let memory_header = GtkBox::new(Orientation::Horizontal, 8);
        memory_header.append(&memory_title);
        memory_header.append(&memory_big);
        memory_card.add(&memory_header);

        let memory_chart = SparklineChart::new(96, Some(100.0), false);
        memory_chart.set_series_labels("Used", None);
        memory_card.add(memory_chart.widget());
        memory_card.add(&legend_row(&[("Used", 0.95), ("Cached", 0.45)]));
        let memory_bar = MemoryBar::new();
        memory_card.add(memory_bar.widget());

        let memory_used = Label::new(Some("—"));
        let memory_cached = Label::new(Some("—"));
        let memory_available = Label::new(Some("—"));
        let memory_total = Label::new(Some("—"));
        let metrics = GtkBox::new(Orientation::Horizontal, 8);
        metrics.set_homogeneous(true);
        metrics.add_css_class("sysmon-metrics");
        metrics.append(&metric_column("Used", &memory_used));
        metrics.append(&metric_column("Cached", &memory_cached));
        metrics.append(&metric_column("Available", &memory_available));
        metrics.append(&metric_column("Total", &memory_total));
        memory_card.add(&metrics);

        let swap_caption = Label::new(Some("Swap"));
        swap_caption.add_css_class("tupai-caption");
        swap_caption.set_halign(Align::Start);
        swap_caption.set_hexpand(true);
        let swap_label = Label::new(Some("No swap"));
        swap_label.add_css_class("tupai-caption");
        swap_label.set_halign(Align::End);
        let swap_row = GtkBox::new(Orientation::Horizontal, 8);
        swap_row.append(&swap_caption);
        swap_row.append(&swap_label);
        memory_card.add(&swap_row);
        let swap_bar = ProgressBar::new();
        swap_bar.set_show_text(false);
        swap_bar.add_css_class("sysmon-swap-bar");
        memory_card.add(&swap_bar);

        // -------------------------------------------------------------- GPU
        let gpu_card = TupaiCard::new();
        gpu_card.widget().add_css_class("sysmon-card");
        gpu_card.widget().set_visible(false);
        let gpu_title = Label::new(Some("GPU"));
        gpu_title.add_css_class("tupai-card-title");
        gpu_title.set_hexpand(true);
        gpu_title.set_halign(Align::Start);
        let gpu_busy = Label::new(Some("N/A"));
        gpu_busy.add_css_class("sysmon-big-value");
        let gpu_header = GtkBox::new(Orientation::Horizontal, 8);
        gpu_header.append(&gpu_title);
        gpu_header.append(&gpu_busy);
        gpu_card.add(&gpu_header);
        let gpu_name = Label::new(Some("GPU"));
        gpu_name.add_css_class("tupai-caption");
        gpu_name.set_halign(Align::Start);
        gpu_name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        gpu_card.add(&gpu_name);
        let gpu_chart = SparklineChart::new(88, Some(100.0), false);
        gpu_chart.set_series_labels("GPU", None);
        gpu_card.add(gpu_chart.widget());
        let gpu_vram_caption = Label::new(Some("VRAM"));
        gpu_vram_caption.add_css_class("tupai-caption");
        gpu_vram_caption.set_halign(Align::Start);
        gpu_vram_caption.set_hexpand(true);
        let gpu_vram_label = Label::new(Some("N/A"));
        gpu_vram_label.add_css_class("tupai-caption");
        gpu_vram_label.set_halign(Align::End);
        let gpu_vram_row = GtkBox::new(Orientation::Horizontal, 8);
        gpu_vram_row.append(&gpu_vram_caption);
        gpu_vram_row.append(&gpu_vram_label);
        gpu_card.add(&gpu_vram_row);
        let gpu_vram_bar = ProgressBar::new();
        gpu_vram_bar.set_show_text(false);
        gpu_vram_bar.add_css_class("sysmon-vram-bar");
        gpu_card.add(&gpu_vram_bar);
        let gpu_temp = Label::new(Some("Temp: N/A"));
        gpu_temp.add_css_class("tupai-caption");
        gpu_temp.set_halign(Align::Start);
        gpu_card.add(&gpu_temp);

        // ------------------------------------------------ Disk & network
        let io_card = TupaiCard::new();
        io_card.widget().add_css_class("sysmon-card");
        let io_title = Label::new(Some("Disk I/O & Network"));
        io_title.add_css_class("tupai-card-title");
        io_title.set_halign(Align::Start);
        io_card.add(&io_title);

        let net_title = Label::new(Some("Network"));
        net_title.add_css_class("sysmon-section-title");
        net_title.set_halign(Align::Start);
        net_title.set_hexpand(true);
        let network_rx = Label::new(Some("↓ 0 B/s"));
        network_rx.add_css_class("tupai-caption");
        network_rx.add_css_class("sysmon-rate-primary");
        let network_tx = Label::new(Some("↑ 0 B/s"));
        network_tx.add_css_class("tupai-caption");
        network_tx.add_css_class("sysmon-rate-secondary");
        let net_header = GtkBox::new(Orientation::Horizontal, 10);
        net_header.append(&net_title);
        net_header.append(&network_rx);
        net_header.append(&network_tx);
        io_card.add(&net_header);
        let network_chart = SparklineChart::new(72, None, true);
        network_chart.set_series_labels("RX", Some("TX"));
        io_card.add(&legend_row(&[("RX", 1.0), ("TX", 0.55)]));
        io_card.add(network_chart.widget());

        let disk_title = Label::new(Some("Disk I/O"));
        disk_title.add_css_class("sysmon-section-title");
        disk_title.set_halign(Align::Start);
        disk_title.set_hexpand(true);
        let disk_read = Label::new(Some("Read 0 B/s"));
        disk_read.add_css_class("tupai-caption");
        disk_read.add_css_class("sysmon-rate-primary");
        let disk_write = Label::new(Some("Write 0 B/s"));
        disk_write.add_css_class("tupai-caption");
        disk_write.add_css_class("sysmon-rate-secondary");
        let disk_header = GtkBox::new(Orientation::Horizontal, 10);
        disk_header.append(&disk_title);
        disk_header.append(&disk_read);
        disk_header.append(&disk_write);
        io_card.add(&disk_header);
        let disk_chart = SparklineChart::new(72, None, true);
        disk_chart.set_series_labels("Read", Some("Write"));
        io_card.add(&legend_row(&[("Read", 1.0), ("Write", 0.55)]));
        io_card.add(disk_chart.widget());

        // -------------------------------------------------------- Thermals
        let thermals_card = TupaiCard::new();
        thermals_card.widget().add_css_class("sysmon-card");
        thermals_card.widget().set_visible(false);
        let thermals_title = Label::new(Some("Temperatures"));
        thermals_title.add_css_class("tupai-card-title");
        thermals_title.set_halign(Align::Start);
        thermals_card.add(&thermals_title);
        let thermals_flow = FlowBox::new();
        thermals_flow.set_selection_mode(SelectionMode::None);
        thermals_flow.set_column_spacing(8);
        thermals_flow.set_row_spacing(6);
        thermals_flow.set_max_children_per_line(6);
        thermals_flow.add_css_class("sysmon-thermal-flow");
        thermals_card.add(&thermals_flow);

        root.append(cpu_card.widget());
        root.append(memory_card.widget());
        root.append(gpu_card.widget());
        root.append(io_card.widget());
        root.append(thermals_card.widget());

        Self {
            root,
            cpu_big,
            cpu_model,
            cpu_chart,
            cpu_stats,
            cpu_temp,
            cpu_expander,
            core_flow,
            core_bars,
            core_values,
            memory_big,
            memory_chart,
            memory_bar,
            memory_used,
            memory_cached,
            memory_available,
            memory_total,
            swap_bar,
            swap_label,
            gpu_card,
            gpu_name,
            gpu_busy,
            gpu_chart,
            gpu_vram_bar,
            gpu_vram_label,
            gpu_temp,
            network_rx,
            network_tx,
            network_chart,
            disk_read,
            disk_write,
            disk_chart,
            thermals_card,
            thermals_flow,
        }
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Repaints every chart after a Tupai theme/accent change.
    pub fn redraw(&self) {
        self.cpu_chart.redraw();
        self.memory_chart.redraw();
        self.memory_bar.widget().queue_draw();
        self.gpu_chart.redraw();
        self.network_chart.redraw();
        self.disk_chart.redraw();
        let mut child = self.core_flow.first_child();
        while let Some(widget) = child {
            if let Some(bar) = find_progress_bar(&widget) {
                bar.queue_draw();
            }
            child = widget.next_sibling();
        }
    }

    /// Updates all cards from one telemetry frame.
    pub fn apply(&self, snapshot: &Snapshot) {
        let cpu = &snapshot.cpu;
        self.cpu_big
            .set_label(&format!("{:.1}%", cpu.usage_percent.clamp(0.0, 100.0)));
        self.cpu_chart.push(cpu.usage_percent, None);
        let cores = if cpu.logical_cores > 0 {
            cpu.logical_cores
        } else {
            cpu.per_core.len()
        };
        self.cpu_model
            .set_label(&format!("{} · {} logical cores", cpu.model, cores));
        let mut parts = vec![
            format!(
                "Load {:.2} · {:.2} · {:.2}",
                cpu.load[0], cpu.load[1], cpu.load[2]
            ),
            format!("Uptime {}", format_uptime(cpu.uptime_secs)),
        ];
        if let Some(mhz) = cpu.clock_mhz {
            parts.push(format!("{:.2} GHz", mhz / 1000.0));
        }
        self.cpu_stats.set_label(&parts.join("  ·  "));
        if let Some(temperature) = cpu.temperature_c {
            self.cpu_temp
                .set_label(&format!("CPU {:.1}°C", temperature));
            self.cpu_temp.set_visible(true);
        } else {
            self.cpu_temp.set_visible(false);
        }
        self.cpu_expander.set_label(Some(&format!(
            "Per-core utilization ({})",
            cpu.per_core.len()
        )));
        self.cpu_expander.set_visible(!cpu.per_core.is_empty());
        let mut bars = self.core_bars.borrow_mut();
        let mut values = self.core_values.borrow_mut();
        if bars.len() != cpu.per_core.len() || values.len() != cpu.per_core.len() {
            self.core_flow.remove_all();
            bars.clear();
            values.clear();
            for index in 0..cpu.per_core.len() {
                let cell = GtkBox::new(Orientation::Horizontal, 6);
                cell.add_css_class("sysmon-core-cell");
                cell.set_size_request(190, -1);
                let label = Label::new(Some(&format!("CPU {index}")));
                label.add_css_class("tupai-caption");
                label.set_width_chars(6);
                label.set_xalign(0.0);
                let bar = ProgressBar::new();
                bar.set_hexpand(true);
                bar.set_valign(Align::Center);
                bar.set_show_text(false);
                bar.add_css_class("sysmon-core-bar");
                let percent = Label::new(Some("0%"));
                percent.add_css_class("tupai-caption");
                percent.add_css_class("sysmon-core-percent");
                percent.set_width_chars(4);
                percent.set_xalign(1.0);
                cell.append(&label);
                cell.append(&bar);
                cell.append(&percent);
                self.core_flow.append(&cell);
                bars.push(bar);
                values.push(percent);
            }
        }
        for (index, bar) in bars.iter().enumerate() {
            let percent = cpu.per_core.get(index).copied().unwrap_or(0.0);
            bar.set_fraction((percent / 100.0).clamp(0.0, 1.0));
            values[index].set_label(&format!("{:.0}%", percent.clamp(0.0, 100.0)));
        }
        drop(values);
        drop(bars);

        let memory = &snapshot.memory;
        self.memory_big
            .set_label(&format!("{:.1}%", memory.used_percent()));
        self.memory_chart.push(memory.used_percent(), None);
        self.memory_bar
            .set(memory.used_percent(), memory.cached_percent());
        self.memory_used.set_label(&format_bytes(memory.used));
        self.memory_cached
            .set_label(&format_bytes(memory.cached_buffers));
        self.memory_available
            .set_label(&format_bytes(memory.available));
        self.memory_total.set_label(&format_bytes(memory.total));
        if memory.swap_total > 0 {
            self.swap_bar.set_fraction(memory.swap_percent() / 100.0);
            self.swap_label.set_label(&format!(
                "{} / {} · {:.1}%",
                format_bytes(memory.swap_used),
                format_bytes(memory.swap_total),
                memory.swap_percent()
            ));
        } else {
            self.swap_bar.set_fraction(0.0);
            self.swap_label.set_label("No swap configured");
        }

        if let Some(gpu) = &snapshot.gpu {
            self.gpu_card.widget().set_visible(true);
            self.gpu_name.set_label(&gpu.name);
            if let Some(busy) = gpu.busy_percent {
                self.gpu_busy.set_label(&format!("{busy:.1}%"));
                self.gpu_chart.push(busy, None);
            } else {
                self.gpu_busy.set_label("N/A");
                self.gpu_chart.push(0.0, None);
            }
            match (gpu.vram_used, gpu.vram_total) {
                (Some(used), Some(total)) if total > 0 => {
                    self.gpu_vram_bar
                        .set_fraction((used as f64 / total as f64).clamp(0.0, 1.0));
                    self.gpu_vram_label.set_label(&format!(
                        "{} / {}",
                        format_bytes(used),
                        format_bytes(total)
                    ));
                }
                _ => {
                    self.gpu_vram_bar.set_fraction(0.0);
                    self.gpu_vram_label.set_label("N/A");
                }
            }
            self.gpu_temp.set_label(&match gpu.temperature_c {
                Some(temperature) => format!("GPU {temperature:.1}°C"),
                None => "GPU temp: N/A".to_string(),
            });
        } else {
            self.gpu_card.widget().set_visible(false);
        }

        let network = &snapshot.network;
        self.network_rx
            .set_label(&format!("↓ {}", format_rate(network.rx_per_sec)));
        self.network_tx
            .set_label(&format!("↑ {}", format_rate(network.tx_per_sec)));
        self.network_chart
            .push(network.rx_per_sec, Some(network.tx_per_sec));
        let disk = &snapshot.disk;
        self.disk_read
            .set_label(&format!("Read {}", format_rate(disk.read_per_sec)));
        self.disk_write
            .set_label(&format!("Write {}", format_rate(disk.write_per_sec)));
        self.disk_chart
            .push(disk.read_per_sec, Some(disk.write_per_sec));

        if snapshot.temperatures.is_empty() {
            self.thermals_card.widget().set_visible(false);
        } else {
            self.thermals_card.widget().set_visible(true);
            self.thermals_flow.remove_all();
            for reading in &snapshot.temperatures {
                let chip = Label::new(Some(&format!(
                    "{} · {:.1}°C",
                    reading.label, reading.celsius
                )));
                chip.add_css_class("sysmon-temp-chip");
                chip.set_tooltip_text(Some(&reading.source));
                self.thermals_flow.append(&chip);
            }
        }
    }
}

fn find_progress_bar(widget: &gtk::Widget) -> Option<ProgressBar> {
    if let Ok(bar) = widget.clone().downcast::<ProgressBar>() {
        return Some(bar);
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(found) = find_progress_bar(&current) {
            return Some(found);
        }
        child = current.next_sibling();
    }
    None
}
