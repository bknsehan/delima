//! Linux telemetry collection and the snapshot model consumed by the UI.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::Instant;

use gtk::gio::prelude::FileExt;

use crate::procfs::{
    CpuInfo, CpuStat, CpuUsage, DiskCounters, NetCounters, ProcessInfo, cpu_usage, disk_rates,
    net_rates, parse_cmdline, parse_cpu_stat, parse_cpuinfo, parse_diskstats, parse_loadavg,
    parse_meminfo, parse_mounts, parse_net_dev, parse_passwd, parse_proc_stat, parse_proc_statm,
    parse_proc_status_uid, parse_uptime,
};
use crate::sysfs::{
    GpuReading, Temperature, cpu_temperature, gpu_temperature, read_drm_gpus, read_hwmon,
};

/// CPU statistics for one snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuSnapshot {
    pub usage_percent: f64,
    pub per_core: Vec<f64>,
    pub model: String,
    pub logical_cores: usize,
    pub clock_mhz: Option<f64>,
    pub load: [f64; 3],
    pub uptime_secs: f64,
    pub temperature_c: Option<f64>,
}

/// Memory and swap figures in bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub total: u64,
    pub used: u64,
    pub available: u64,
    pub cached_buffers: u64,
    pub swap_total: u64,
    pub swap_used: u64,
}

impl MemorySnapshot {
    pub fn used_percent(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.used as f64 / self.total as f64 * 100.0).clamp(0.0, 100.0)
        }
    }

    pub fn swap_percent(&self) -> f64 {
        if self.swap_total == 0 {
            0.0
        } else {
            (self.swap_used as f64 / self.swap_total as f64 * 100.0).clamp(0.0, 100.0)
        }
    }

    pub fn cached_percent(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.cached_buffers as f64 / self.total as f64 * 100.0).clamp(0.0, 100.0)
        }
    }

    pub fn available_percent(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.available as f64 / self.total as f64 * 100.0).clamp(0.0, 100.0)
        }
    }
}

/// Network throughput for one snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NetworkSnapshot {
    pub rx_per_sec: f64,
    pub tx_per_sec: f64,
    pub total_rx: u64,
    pub total_tx: u64,
}

/// Disk throughput for one snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DiskSnapshot {
    pub read_per_sec: f64,
    pub write_per_sec: f64,
    pub total_read: u64,
    pub total_write: u64,
}

/// GPU telemetry when `/sys/class/drm` exposes it.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuSnapshot {
    pub name: String,
    pub driver: String,
    pub busy_percent: Option<f64>,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
    pub temperature_c: Option<f64>,
}

impl GpuSnapshot {
    pub fn vram_percent(&self) -> Option<f64> {
        match (self.vram_used, self.vram_total) {
            (Some(used), Some(total)) if total > 0 => {
                Some((used as f64 / total as f64 * 100.0).clamp(0.0, 100.0))
            }
            _ => None,
        }
    }
}

/// One mounted filesystem with usage queried through GIO.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilesystemSnapshot {
    pub device: String,
    pub mount_point: PathBuf,
    pub filesystem: String,
    pub total: u64,
    pub used: u64,
    pub free: u64,
}

impl FilesystemSnapshot {
    pub fn usage_percent(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.used as f64 / self.total as f64 * 100.0).clamp(0.0, 100.0)
        }
    }
}

/// A complete telemetry frame.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub cpu: CpuSnapshot,
    pub memory: MemorySnapshot,
    pub network: NetworkSnapshot,
    pub disk: DiskSnapshot,
    pub gpu: Option<GpuSnapshot>,
    pub temperatures: Vec<Temperature>,
    pub processes: Vec<ProcessInfo>,
    pub filesystems: Vec<FilesystemSnapshot>,
}

fn read_text(root: &Path, relative: &str) -> Option<String> {
    fs::read_to_string(root.join(relative)).ok()
}

fn gpu_priority(reading: &GpuReading) -> u8 {
    let mut score = 0;
    if reading.busy_percent.is_some() {
        score += 2;
    }
    if reading.vram_total.is_some() {
        score += 2;
    }
    score
}

/// Picks the single GPU snapshot from ranked DRM readings.
///
/// `read_drm_gpus` already orders boot-VGA/active cards first; this stable
/// sort only ensures active telemetry wins even if a caller supplies an
/// arbitrary order, while preserving the sysfs ranking on ties.
fn select_primary_gpu(mut gpus: Vec<GpuReading>) -> Option<GpuReading> {
    gpus.sort_by(|left, right| gpu_priority(right).cmp(&gpu_priority(left)));
    gpus.into_iter().next()
}

fn page_size() -> u64 {
    static PAGE_SIZE: LazyLock<u64> = LazyLock::new(|| {
        Command::new("getconf")
            .arg("PAGESIZE")
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|text| text.trim().parse::<u64>().ok())
            .filter(|size| (1024..=1_048_576).contains(size))
            .unwrap_or(4096)
    });
    *PAGE_SIZE
}

/// Reads average scaling frequency in MHz from cpufreq sysfs.
///
/// Per-CPU `cpuN/cpufreq/scaling_cur_freq` policies are tried first, then the
/// shared `cpufreq/policyN` layout.
fn read_cpufreq_mhz(root: &Path) -> Option<f64> {
    fn average_from(dirs: impl Iterator<Item = PathBuf>) -> Option<f64> {
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for dir in dirs {
            let Ok(text) = fs::read_to_string(dir.join("scaling_cur_freq")) else {
                continue;
            };
            let Ok(khz) = text.trim().parse::<f64>() else {
                continue;
            };
            if khz.is_finite() && khz > 0.0 {
                sum += khz / 1000.0;
                count += 1;
            }
        }
        (count > 0).then(|| sum / count as f64)
    }

    let base = root.join("sys/devices/system/cpu");
    let entries = fs::read_dir(&base).ok()?;
    let cpu_dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let rest = name.strip_prefix("cpu")?;
            (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
                .then(|| entry.path().join("cpufreq"))
        })
        .collect();
    if let Some(mhz) = average_from(cpu_dirs.into_iter()) {
        return Some(mhz);
    }

    let policies = root.join("sys/devices/system/cpu/cpufreq");
    let entries = fs::read_dir(policies).ok()?;
    let policy_dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("policy"))
        })
        .collect();
    average_from(policy_dirs.into_iter())
}

fn query_filesystem_usage(path: &Path) -> Option<(u64, u64, u64)> {
    let file = gtk::gio::File::for_path(path);
    let info = file
        .query_filesystem_info(
            "filesystem::size,filesystem::free,filesystem::used",
            gtk::gio::Cancellable::NONE,
        )
        .ok()?;
    let total = info.attribute_uint64("filesystem::size");
    if total == 0 {
        return None;
    }
    let free = info.attribute_uint64("filesystem::free").min(total);
    let used = if info.has_attribute("filesystem::used") {
        info.attribute_uint64("filesystem::used").min(total)
    } else {
        total.saturating_sub(free)
    };
    Some((total, used, free))
}

fn collect_filesystems(root: &Path) -> Vec<FilesystemSnapshot> {
    let Some(text) = read_text(root, "proc/mounts").or_else(|| read_text(root, "proc/self/mounts"))
    else {
        return Vec::new();
    };
    let mut filesystems = Vec::new();
    for mount in parse_mounts(&text) {
        let Some((total, used, free)) = query_filesystem_usage(&mount.mount_point) else {
            continue;
        };
        filesystems.push(FilesystemSnapshot {
            device: mount.device,
            mount_point: mount.mount_point,
            filesystem: mount.filesystem,
            total,
            used,
            free,
        });
    }
    filesystems
}

/// Stateful Linux telemetry collector.
///
/// Keeps the previous CPU, network, disk and per-process counters so every
/// frame reports rates over the real monotonic elapsed interval. `root` is `/`
/// in production and a synthetic fixture directory in tests.
pub struct Collector {
    root: PathBuf,
    page_size: u64,
    last_instant: Option<Instant>,
    previous_cpu: Option<CpuStat>,
    previous_net: Option<NetCounters>,
    previous_disk: Option<DiskCounters>,
    /// PID -> (utime + stime ticks, start time) from the previous frame.
    previous_processes: HashMap<u32, (u64, u64)>,
    passwd: Option<HashMap<u32, String>>,
}

impl Collector {
    /// Creates a collector rooted at `/` (or a fixture directory in tests).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let page_size = page_size();
        Self {
            root,
            page_size,
            last_instant: None,
            previous_cpu: None,
            previous_net: None,
            previous_disk: None,
            previous_processes: HashMap::new(),
            passwd: None,
        }
    }

    /// Creates a collector with an explicit page size (used by tests so the
    /// result does not depend on the host's page size).
    pub fn with_page_size(root: impl Into<PathBuf>, page_size: u64) -> Self {
        let mut collector = Self::new(root);
        collector.page_size = page_size.max(1);
        collector
    }

    /// Collects one snapshot using the current monotonic time.
    pub fn sample(&mut self) -> Snapshot {
        self.sample_at(Instant::now())
    }

    /// Collects one snapshot at `now`; exposed for deterministic tests.
    pub fn sample_at(&mut self, now: Instant) -> Snapshot {
        let root = self.root.clone();
        let elapsed = self
            .last_instant
            .map(|last| now.saturating_duration_since(last).as_secs_f64())
            .unwrap_or(0.0);
        self.last_instant = Some(now);

        // CPU ticks and per-process denominator.
        let mut total_delta = 0u64;
        let mut cpu_stat_cores = 0usize;
        let cpu_usage_value = match read_text(&root, "proc/stat")
            .and_then(|text| parse_cpu_stat(&text))
        {
            Some(current) => {
                let usage: CpuUsage = cpu_usage(self.previous_cpu.as_ref(), &current);
                total_delta = self
                    .previous_cpu
                    .as_ref()
                    .map(|previous| current.total.total().saturating_sub(previous.total.total()))
                    .unwrap_or(0);
                cpu_stat_cores = current.per_core.len();
                self.previous_cpu = Some(current);
                usage
            }
            None => CpuUsage::default(),
        };

        let cpuinfo: CpuInfo = read_text(&root, "proc/cpuinfo")
            .map(|text| parse_cpuinfo(&text))
            .unwrap_or_default();
        let logical_cores = if cpuinfo.logical_cores > 0 {
            cpuinfo.logical_cores
        } else {
            cpu_stat_cores
        };
        let model = if cpuinfo.model.is_empty() {
            "Unknown CPU".to_string()
        } else {
            cpuinfo.model
        };
        let clock_mhz = read_cpufreq_mhz(&root).or(cpuinfo.clock_mhz);
        let load = read_text(&root, "proc/loadavg")
            .map(|text| parse_loadavg(&text))
            .unwrap_or([0.0; 3]);
        let uptime_secs = read_text(&root, "proc/uptime")
            .map(|text| parse_uptime(&text))
            .unwrap_or(0.0);
        let temperatures = read_hwmon(&root);
        let cpu_temperature_c = cpu_temperature(&temperatures).map(|reading| reading.celsius);

        // Memory.
        let memory_info = read_text(&root, "proc/meminfo")
            .map(|text| parse_meminfo(&text))
            .unwrap_or_default();
        let memory = MemorySnapshot {
            total: memory_info.total,
            used: memory_info.used(),
            available: memory_info.available,
            cached_buffers: memory_info.cached_buffers(),
            swap_total: memory_info.swap_total,
            swap_used: memory_info.swap_used(),
        };

        // Network rates.
        let mut network = NetworkSnapshot::default();
        if let Some(text) = read_text(&root, "proc/net/dev") {
            let counters = parse_net_dev(&text);
            let rates = net_rates(self.previous_net, counters, elapsed);
            network = NetworkSnapshot {
                rx_per_sec: rates.rx_per_sec,
                tx_per_sec: rates.tx_per_sec,
                total_rx: counters.rx_bytes,
                total_tx: counters.tx_bytes,
            };
            self.previous_net = Some(counters);
        }

        // Disk rates.
        let mut disk = DiskSnapshot::default();
        if let Some(text) = read_text(&root, "proc/diskstats") {
            let counters = parse_diskstats(&text);
            let rates = disk_rates(self.previous_disk, counters, elapsed);
            disk = DiskSnapshot {
                read_per_sec: rates.read_per_sec,
                write_per_sec: rates.write_per_sec,
                total_read: counters.read_bytes,
                total_write: counters.write_bytes,
            };
            self.previous_disk = Some(counters);
        }

        // GPU and temperatures. `read_drm_gpus` ranks active/primary cards
        // first, and `select_primary_gpu` keeps that ranking stable across
        // cards with equal telemetry scores.
        let gpu = select_primary_gpu(read_drm_gpus(&root))
            .map(|reading| self.gpu_snapshot(reading, &temperatures));

        // Processes.
        let processes = self.collect_processes(logical_cores, total_delta);

        // Filesystems.
        let filesystems = collect_filesystems(&root);

        Snapshot {
            cpu: CpuSnapshot {
                usage_percent: cpu_usage_value.percent,
                per_core: cpu_usage_value.per_core,
                model,
                logical_cores,
                clock_mhz,
                load,
                uptime_secs,
                temperature_c: cpu_temperature_c,
            },
            memory,
            network,
            disk,
            gpu,
            temperatures,
            processes,
            filesystems,
        }
    }

    fn gpu_snapshot(&self, reading: GpuReading, temperatures: &[Temperature]) -> GpuSnapshot {
        GpuSnapshot {
            name: reading.name,
            driver: reading.driver,
            busy_percent: reading.busy_percent,
            vram_used: reading.vram_used,
            vram_total: reading.vram_total,
            temperature_c: gpu_temperature(temperatures).map(|reading| reading.celsius),
        }
    }

    fn collect_processes(&mut self, logical_cores: usize, total_delta: u64) -> Vec<ProcessInfo> {
        let root = self.root.clone();
        if self.passwd.is_none() {
            let users = read_text(&root, "etc/passwd")
                .map(|text| parse_passwd(&text))
                .unwrap_or_default();
            self.passwd = Some(users);
        }
        let passwd = self.passwd.as_ref();
        let page_size = self.page_size;
        let cores = logical_cores.max(1) as f64;
        let mut processes = Vec::new();
        let mut next_samples: HashMap<u32, (u64, u64)> = HashMap::new();

        let proc_dir = root.join("proc");
        let Ok(entries) = fs::read_dir(&proc_dir) else {
            self.previous_processes = next_samples;
            return processes;
        };
        let mut pids: Vec<u32> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .collect();
        pids.sort_unstable();

        for pid in pids {
            let base = proc_dir.join(pid.to_string());
            let Some(stat_text) = fs::read_to_string(base.join("stat")).ok() else {
                continue;
            };
            let Some(stat) = parse_proc_stat(&stat_text) else {
                continue;
            };
            let rss_pages = fs::read_to_string(base.join("statm"))
                .ok()
                .and_then(|text| parse_proc_statm(&text))
                .unwrap_or(stat.rss_pages);
            let memory_bytes = rss_pages.saturating_mul(page_size);
            let uid = fs::read_to_string(base.join("status"))
                .ok()
                .and_then(|text| parse_proc_status_uid(&text))
                .or_else(|| {
                    use std::os::unix::fs::MetadataExt;
                    fs::metadata(base.join("status"))
                        .ok()
                        .map(|meta| meta.uid())
                })
                .unwrap_or(0);
            let user = passwd
                .and_then(|map| map.get(&uid))
                .cloned()
                .unwrap_or_else(|| uid.to_string());
            let command = fs::read(base.join("cmdline"))
                .map(|bytes| parse_cmdline(&bytes))
                .unwrap_or_default();
            let command = if command.is_empty() {
                format!("[{}]", stat.name)
            } else {
                command
            };
            let name = if stat.name.is_empty() {
                fs::read_to_string(base.join("comm"))
                    .map(|name| name.trim().to_string())
                    .ok()
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| format!("pid {pid}"))
            } else {
                stat.name.clone()
            };
            let ticks = stat.utime.saturating_add(stat.stime);
            let cpu_percent = self
                .previous_processes
                .get(&pid)
                .and_then(|&(previous_ticks, previous_start)| {
                    if previous_start != stat.starttime || total_delta == 0 {
                        return None;
                    }
                    let delta = ticks.saturating_sub(previous_ticks);
                    // `total_delta` is the sum across all cores, so scale by
                    // the logical core count to keep 100% = one busy core.
                    let percent = delta as f64 / total_delta as f64 * 100.0 * cores;
                    percent
                        .is_finite()
                        .then(|| percent.clamp(0.0, 100.0 * cores))
                })
                .unwrap_or(0.0);
            next_samples.insert(pid, (ticks, stat.starttime));
            processes.push(ProcessInfo {
                pid: stat.pid,
                name,
                command,
                user,
                uid,
                cpu_percent,
                memory_bytes,
                state: stat.state,
                threads: stat.num_threads,
            });
        }
        self.previous_processes = next_samples;
        processes.sort_by_key(|process| process.pid);
        processes
    }
}

/// Formats a byte count with binary units.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut index = 0usize;
    while value >= 1024.0 && index < UNITS.len() - 1 {
        value /= 1024.0;
        index += 1;
    }
    format!("{value:.1} {}", UNITS[index])
}

/// Formats a throughput rate in bytes per second.
pub fn format_rate(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes(bytes_per_sec as u64))
}

/// Formats system uptime in seconds as `Nd Nh Nm`.
pub fn format_uptime(uptime_secs: f64) -> String {
    let seconds = if uptime_secs.is_finite() && uptime_secs > 0.0 {
        uptime_secs as u64
    } else {
        0
    };
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procfs::{ProcessSortKey, ProcessState, SortDirection, filter_and_sort_processes};
    use std::time::Duration;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "delima-sysmon-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn formatting_helpers_are_stable() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GiB");
        assert_eq!(format_rate(0.0), "0 B/s");
        assert_eq!(format_rate(1024.0), "1.0 KiB/s");
        assert_eq!(format_uptime(0.0), "0m");
        assert_eq!(format_uptime(125.0), "2m");
        assert_eq!(format_uptime(3_661.0), "1h 1m");
        assert_eq!(format_uptime(90_061.0), "1d 1h 1m");
    }

    #[test]
    fn collector_computes_deltas_rates_and_process_rows() {
        let root = temp_root("collector");
        let proc = root.join("proc");
        let pid_dir = proc.join("1234");
        fs::create_dir_all(&pid_dir).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("proc/net")).unwrap();
        fs::write(
            root.join("etc/passwd"),
            "root:x:0:0::/root:/bin/sh\nbob:x:1000:1000::/home/bob:/bin/sh\n",
        )
        .unwrap();
        fs::write(root.join("proc/cpuinfo"), "processor\t: 0\nmodel name\t: Test CPU\ncpu MHz\t\t: 2000.000\n\nprocessor\t: 1\nmodel name\t: Test CPU\ncpu MHz\t\t: 2000.000\n").unwrap();
        fs::write(root.join("proc/loadavg"), "0.50 0.25 0.10 1/10 99\n").unwrap();
        fs::write(root.join("proc/uptime"), "1000.0 100.0\n").unwrap();
        fs::write(root.join("proc/meminfo"), "MemTotal: 1000 kB\nMemAvailable: 400 kB\nBuffers: 50 kB\nCached: 100 kB\nSwapTotal: 500 kB\nSwapFree: 300 kB\n").unwrap();
        fs::write(root.join("proc/net/dev"), "Inter-| Receive | Transmit\n face |bytes|\n eth0: 1000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0\n lo: 5000 0 0 0 0 0 0 0 5000 0 0 0 0 0 0 0\n").unwrap();
        fs::write(
            root.join("proc/diskstats"),
            "   8 0 sda 1 0 100 0 1 0 200 0 0 0 0\n   8 1 sda1 1 0 100 0 1 0 200 0 0 0 0\n",
        )
        .unwrap();
        fs::write(root.join("proc/mounts"), "").unwrap();

        fs::write(
            proc.join("stat"),
            "cpu 100 0 0 100 0 0 0 0\ncpu0 50 0 0 50 0 0 0 0\ncpu1 50 0 0 50 0 0 0 0\n",
        )
        .unwrap();
        fs::write(
            pid_dir.join("stat"),
            "1234 (Web Content) S 1 1234 1234 0 -1 0 0 0 0 0 10 5 0 0 20 0 4 0 111 1000000 50 0\n",
        )
        .unwrap();
        fs::write(pid_dir.join("statm"), "100 50 0 0 0 0 0\n").unwrap();
        fs::write(
            pid_dir.join("status"),
            "Name:\tWeb Content\nUid:\t1000\t1000\t1000\t1000\n",
        )
        .unwrap();
        fs::write(pid_dir.join("cmdline"), b"/usr/bin/app\0--flag\0").unwrap();
        fs::write(pid_dir.join("comm"), "Web Content\n").unwrap();

        let mut collector = Collector::with_page_size(&root, 4096);
        let start = Instant::now();
        let first = collector.sample_at(start);
        assert_eq!(first.processes.len(), 1);
        assert_eq!(first.processes[0].pid, 1234);
        assert_eq!(first.processes[0].name, "Web Content");
        assert_eq!(first.processes[0].user, "bob");
        assert_eq!(first.processes[0].memory_bytes, 50 * 4096);
        assert_eq!(first.processes[0].state, ProcessState::Sleeping);
        assert_eq!(first.processes[0].cpu_percent, 0.0);
        assert_eq!(first.network.rx_per_sec, 0.0);
        assert_eq!(first.memory.used, 600 * 1024);
        assert_eq!(first.memory.cached_buffers, 150 * 1024);
        assert_eq!(first.memory.swap_used, 200 * 1024);
        assert_eq!(first.cpu.model, "Test CPU");
        assert_eq!(first.cpu.logical_cores, 2);
        assert_eq!(first.cpu.clock_mhz, Some(2000.0));

        // Advance fixtures by two seconds of monotonic time.
        fs::write(
            proc.join("stat"),
            "cpu 200 0 0 300 0 0 0 0\ncpu0 100 0 0 150 0 0 0 0\ncpu1 100 0 0 150 0 0 0 0\n",
        )
        .unwrap();
        fs::write(
            pid_dir.join("stat"),
            "1234 (Web Content) S 1 1234 1234 0 -1 0 0 0 0 0 40 25 0 0 20 0 6 0 111 1000000 75 0\n",
        )
        .unwrap();
        fs::write(pid_dir.join("statm"), "100 75 0 0 0 0 0\n").unwrap();
        fs::write(root.join("proc/net/dev"), "Inter-| Receive | Transmit\n face |bytes|\n eth0: 5000 0 0 0 0 0 0 0 8000 0 0 0 0 0 0 0\n").unwrap();
        fs::write(
            root.join("proc/diskstats"),
            "   8 0 sda 1 0 300 0 1 0 600 0 0 0 0\n   8 1 sda1 1 0 300 0 1 0 600 0 0 0 0\n",
        )
        .unwrap();

        let second = collector.sample_at(start + Duration::from_secs(2));
        assert!((second.cpu.usage_percent - 100.0 / 3.0).abs() < 1e-9);
        assert_eq!(second.cpu.per_core.len(), 2);
        assert!((second.cpu.per_core[0] - 100.0 / 3.0).abs() < 1e-9);
        assert_eq!(second.network.rx_per_sec, 2000.0);
        assert_eq!(second.network.tx_per_sec, 3000.0);
        assert_eq!(second.disk.read_per_sec, 200.0 * 512.0 / 2.0);
        assert_eq!(second.disk.write_per_sec, 400.0 * 512.0 / 2.0);
        assert!((second.processes[0].cpu_percent - 100.0 / 3.0).abs() < 1e-9);
        assert_eq!(second.processes[0].threads, 6);
        assert_eq!(second.processes[0].memory_bytes, 75 * 4096);

        let sorted = filter_and_sort_processes(
            &second.processes,
            "web",
            ProcessSortKey::Name,
            SortDirection::Ascending,
        );
        assert_eq!(sorted.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collector_tolerates_an_empty_root() {
        let root = temp_root("empty");
        let mut collector = Collector::with_page_size(&root, 4096);
        let snapshot = collector.sample_at(Instant::now());
        assert!(snapshot.processes.is_empty());
        assert!(snapshot.filesystems.is_empty());
        assert!(snapshot.gpu.is_none());
        assert_eq!(snapshot.memory.total, 0);
        assert_eq!(snapshot.cpu.usage_percent, 0.0);
        let _ = fs::remove_dir_all(&root);
    }
}
