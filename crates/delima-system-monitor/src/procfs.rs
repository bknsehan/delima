//! Pure parsers for the Linux `/proc` filesystem and safe process signals.
//!
//! Nothing in this module touches the live system: every function takes the
//! text (or bytes) of a proc file and returns plain data, so the delta math,
//! filtering rules and edge cases can be tested against synthetic fixtures.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// ------------------------------------------------------------------- CPU

/// Raw CPU time counters from one line of `/proc/stat`, in clock ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTimes {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
}

impl CpuTimes {
    /// Total ticks across the eight counters used for utilization.
    pub fn total(self) -> u64 {
        [
            self.user,
            self.nice,
            self.system,
            self.idle,
            self.iowait,
            self.irq,
            self.softirq,
            self.steal,
        ]
        .into_iter()
        .fold(0u64, u64::saturating_add)
    }

    /// Non-idle ticks.
    pub fn busy(self) -> u64 {
        self.total()
            .saturating_sub(self.idle.saturating_add(self.iowait))
    }

    /// Counter-wise difference; counters that move backwards (wrap or reboot)
    /// contribute zero instead of wrapping around.
    pub fn delta_since(self, previous: CpuTimes) -> CpuTimes {
        CpuTimes {
            user: self.user.saturating_sub(previous.user),
            nice: self.nice.saturating_sub(previous.nice),
            system: self.system.saturating_sub(previous.system),
            idle: self.idle.saturating_sub(previous.idle),
            iowait: self.iowait.saturating_sub(previous.iowait),
            irq: self.irq.saturating_sub(previous.irq),
            softirq: self.softirq.saturating_sub(previous.softirq),
            steal: self.steal.saturating_sub(previous.steal),
        }
    }

    /// Utilization percentage over the interval since `previous`, clamped to
    /// `0..=100`.
    pub fn usage_since(self, previous: CpuTimes) -> f64 {
        let delta = self.delta_since(previous);
        let total = delta.total();
        if total == 0 {
            return 0.0;
        }
        (delta.busy() as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
    }

    /// Utilization percentage since boot (used only for the first sample).
    pub fn cumulative_percent(self) -> f64 {
        let total = self.total();
        if total == 0 {
            return 0.0;
        }
        (self.busy() as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
    }
}

/// Aggregate and per-core counters from `/proc/stat`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuStat {
    pub total: CpuTimes,
    pub per_core: Vec<(u32, CpuTimes)>,
}

fn parse_cpu_times<'a>(tokens: impl Iterator<Item = &'a str>) -> CpuTimes {
    let mut values = [0u64; 8];
    for (slot, token) in values.iter_mut().zip(tokens) {
        *slot = token.parse::<u64>().unwrap_or(0);
    }
    CpuTimes {
        user: values[0],
        nice: values[1],
        system: values[2],
        idle: values[3],
        iowait: values[4],
        irq: values[5],
        softirq: values[6],
        steal: values[7],
    }
}

/// Parses `/proc/stat` lines (`cpu`, `cpu0`, `cpu1`, ...).
pub fn parse_cpu_stat(text: &str) -> Option<CpuStat> {
    let mut total = None;
    let mut per_core = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(label) = parts.next() else {
            continue;
        };
        if label == "cpu" {
            total = Some(parse_cpu_times(parts));
        } else if let Some(rest) = label.strip_prefix("cpu")
            && let Ok(id) = rest.parse::<u32>()
        {
            per_core.push((id, parse_cpu_times(parts)));
        }
    }
    per_core.sort_by_key(|(id, _)| *id);
    total.map(|total| CpuStat { total, per_core })
}

/// Utilization derived from two consecutive `/proc/stat` samples.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuUsage {
    pub percent: f64,
    pub per_core: Vec<f64>,
}

/// Computes CPU utilization from consecutive samples.
///
/// A missing previous sample falls back to the cumulative since-boot usage, so
/// the first frame has a sensible value. Per-core usage matches cores by id,
/// so a hot-added core still gets a value.
pub fn cpu_usage(previous: Option<&CpuStat>, current: &CpuStat) -> CpuUsage {
    let percent = match previous {
        Some(previous) => current.total.usage_since(previous.total),
        None => current.total.cumulative_percent(),
    };
    let per_core = current
        .per_core
        .iter()
        .map(|(id, times)| match previous {
            Some(previous) => previous
                .per_core
                .iter()
                .find(|(candidate, _)| candidate == id)
                .map(|(_, previous_times)| times.usage_since(*previous_times))
                .unwrap_or_else(|| times.cumulative_percent()),
            None => times.cumulative_percent(),
        })
        .collect();
    CpuUsage { percent, per_core }
}

/// Static information parsed from `/proc/cpuinfo`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuInfo {
    pub model: String,
    pub logical_cores: usize,
    pub clock_mhz: Option<f64>,
}

/// Parses model name, logical core count and average clock from `/proc/cpuinfo`.
pub fn parse_cpuinfo(text: &str) -> CpuInfo {
    let mut model: Option<String> = None;
    let mut hardware: Option<String> = None;
    let mut processors = 0usize;
    let mut mhz_sum = 0.0f64;
    let mut mhz_count = 0usize;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "model name" => {
                if model.is_none() {
                    model = Some(value.to_string());
                }
            }
            "Hardware" => {
                if hardware.is_none() {
                    hardware = Some(value.to_string());
                }
            }
            "processor" => {
                if value.parse::<u32>().is_ok() {
                    processors += 1;
                }
            }
            "cpu MHz" => {
                if let Ok(mhz) = value.parse::<f64>()
                    && mhz.is_finite()
                    && mhz > 0.0
                {
                    mhz_sum += mhz;
                    mhz_count += 1;
                }
            }
            _ => {}
        }
    }
    let model = model
        .or(hardware)
        .unwrap_or_else(|| "Unknown CPU".to_string());
    let logical_cores = if processors > 0 {
        processors
    } else {
        mhz_count
    };
    let clock_mhz = (mhz_count > 0).then(|| mhz_sum / mhz_count as f64);
    CpuInfo {
        model,
        logical_cores,
        clock_mhz,
    }
}

/// Parses the three load averages from `/proc/loadavg`.
pub fn parse_loadavg(text: &str) -> [f64; 3] {
    let mut load = [0.0f64; 3];
    for (slot, token) in load.iter_mut().zip(text.split_whitespace()) {
        *slot = token
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
    }
    load
}

/// Parses system uptime in seconds from `/proc/uptime`.
pub fn parse_uptime(text: &str) -> f64 {
    text.split_whitespace()
        .next()
        .and_then(|token| token.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(0.0)
}

// ---------------------------------------------------------------- memory

/// Memory figures parsed from `/proc/meminfo`, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryInfo {
    pub total: u64,
    pub available: u64,
    pub free: u64,
    pub buffers: u64,
    pub cached: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

impl MemoryInfo {
    /// `MemTotal - MemAvailable`, the modern Linux used-memory formula.
    pub fn used(self) -> u64 {
        self.total.saturating_sub(self.available)
    }

    /// Reclaimable page cache plus kernel buffers.
    pub fn cached_buffers(self) -> u64 {
        self.cached.saturating_add(self.buffers)
    }

    pub fn swap_used(self) -> u64 {
        self.swap_total.saturating_sub(self.swap_free)
    }
}

/// Parses `/proc/meminfo` (values are kB in the file, converted to bytes).
pub fn parse_meminfo(text: &str) -> MemoryInfo {
    let mut total = None;
    let mut available = None;
    let mut free = 0u64;
    let mut buffers = 0u64;
    let mut cached = 0u64;
    let mut swap_total = 0u64;
    let mut swap_free = 0u64;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value = rest
            .split_whitespace()
            .next()
            .and_then(|token| token.parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_mul(1024);
        match key.trim() {
            "MemTotal" => total = Some(value),
            "MemAvailable" => available = Some(value),
            "MemFree" => free = value,
            "Buffers" => buffers = value,
            "Cached" => cached = value,
            "SwapTotal" => swap_total = value,
            "SwapFree" => swap_free = value,
            _ => {}
        }
    }
    let total = total.unwrap_or(0);
    let available = available.unwrap_or_else(|| {
        free.saturating_add(buffers)
            .saturating_add(cached)
            .min(total)
    });
    MemoryInfo {
        total,
        available,
        free,
        buffers,
        cached,
        swap_total,
        swap_free,
    }
}

// --------------------------------------------------------------- network

/// Aggregate non-loopback byte counters from `/proc/net/dev`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

/// Parses `/proc/net/dev`, summing every interface except `lo`.
pub fn parse_net_dev(text: &str) -> NetCounters {
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in text.lines() {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // Receive bytes is field 1 and transmit bytes field 9; after the colon
        // they sit at indexes 0 and 8.
        if fields.len() < 9 {
            continue;
        }
        let Some(rx_bytes) = fields[0].parse::<u64>().ok() else {
            continue;
        };
        let Some(tx_bytes) = fields[8].parse::<u64>().ok() else {
            continue;
        };
        rx = rx.saturating_add(rx_bytes);
        tx = tx.saturating_add(tx_bytes);
    }
    NetCounters {
        rx_bytes: rx,
        tx_bytes: tx,
    }
}

/// Network transfer rates in bytes per second.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NetRates {
    pub rx_per_sec: f64,
    pub tx_per_sec: f64,
}

fn counter_rate(previous: u64, current: u64, elapsed_secs: f64) -> f64 {
    if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 || current < previous {
        return 0.0;
    }
    let rate = (current - previous) as f64 / elapsed_secs;
    if rate.is_finite() { rate } else { 0.0 }
}

/// Computes RX/TX byte rates from consecutive counters and monotonic elapsed
/// time. Counter resets produce zero rather than a huge bogus spike.
pub fn net_rates(
    previous: Option<NetCounters>,
    current: NetCounters,
    elapsed_secs: f64,
) -> NetRates {
    let Some(previous) = previous else {
        return NetRates::default();
    };
    NetRates {
        rx_per_sec: counter_rate(previous.rx_bytes, current.rx_bytes, elapsed_secs),
        tx_per_sec: counter_rate(previous.tx_bytes, current.tx_bytes, elapsed_secs),
    }
}

// ------------------------------------------------------------------ disk

/// Aggregate physical block-device byte counters from `/proc/diskstats`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskCounters {
    pub read_bytes: u64,
    pub write_bytes: u64,
}

/// Disk transfer rates in bytes per second.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DiskRates {
    pub read_per_sec: f64,
    pub write_per_sec: f64,
}

enum DiskKind {
    Whole,
    Partition(String),
}

/// Classifies a kernel block-device name as a whole disk or a partition of a
/// named whole disk.
fn classify_disk(name: &str) -> Option<DiskKind> {
    if let Some(rest) = name.strip_prefix("nvme") {
        let (namespace, tail) = rest.split_once('n')?;
        if namespace.is_empty() || !namespace.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            return Some(DiskKind::Whole);
        }
        if let Some((disk, partition)) = tail.split_once('p')
            && !disk.is_empty()
            && disk.chars().all(|c| c.is_ascii_digit())
            && !partition.is_empty()
            && partition.chars().all(|c| c.is_ascii_digit())
        {
            return Some(DiskKind::Partition(format!("nvme{namespace}n{disk}")));
        }
        return None;
    }
    if let Some(rest) = name.strip_prefix("mmcblk") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return Some(DiskKind::Whole);
        }
        if let Some((disk, partition)) = rest.split_once('p')
            && !disk.is_empty()
            && disk.chars().all(|c| c.is_ascii_digit())
            && !partition.is_empty()
            && partition.chars().all(|c| c.is_ascii_digit())
        {
            return Some(DiskKind::Partition(format!("mmcblk{disk}")));
        }
        return None;
    }
    for prefix in ["sd", "vd"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if rest.is_empty() {
                return None;
            }
            if rest.chars().all(|c| c.is_ascii_alphabetic()) {
                return Some(DiskKind::Whole);
            }
            let letters: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            let digits = &rest[letters.len()..];
            if !letters.is_empty()
                && !digits.is_empty()
                && digits.chars().all(|c| c.is_ascii_digit())
            {
                return Some(DiskKind::Partition(format!("{prefix}{letters}")));
            }
            return None;
        }
    }
    None
}

/// Parses `/proc/diskstats` and sums whole physical disks.
///
/// Only `nvme*n*`, `sd*`, `vd*` and `mmcblk*` are considered. A partition is
/// skipped when its parent whole disk is present in the same table, so sectors
/// are never counted twice; a partition alone (as seen in some containers) is
/// still included.
pub fn parse_diskstats(text: &str) -> DiskCounters {
    let mut entries: Vec<(DiskKind, u64, u64)> = Vec::new();
    let mut whole_disks: HashSet<String> = HashSet::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        let Some(name) = fields.get(2) else {
            continue;
        };
        let Some(kind) = classify_disk(name) else {
            continue;
        };
        let Some(sectors_read) = fields.get(5).and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        let Some(sectors_written) = fields.get(9).and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        if matches!(kind, DiskKind::Whole) {
            whole_disks.insert((*name).to_string());
        }
        entries.push((kind, sectors_read, sectors_written));
    }
    let mut read_bytes = 0u64;
    let mut write_bytes = 0u64;
    for (kind, sectors_read, sectors_written) in entries {
        match kind {
            DiskKind::Whole => {}
            DiskKind::Partition(parent) if whole_disks.contains(&parent) => continue,
            DiskKind::Partition(_) => {}
        }
        read_bytes = read_bytes.saturating_add(sectors_read.saturating_mul(512));
        write_bytes = write_bytes.saturating_add(sectors_written.saturating_mul(512));
    }
    DiskCounters {
        read_bytes,
        write_bytes,
    }
}

/// Computes read/write byte rates from consecutive counters.
pub fn disk_rates(
    previous: Option<DiskCounters>,
    current: DiskCounters,
    elapsed_secs: f64,
) -> DiskRates {
    let Some(previous) = previous else {
        return DiskRates::default();
    };
    DiskRates {
        read_per_sec: counter_rate(previous.read_bytes, current.read_bytes, elapsed_secs),
        write_per_sec: counter_rate(previous.write_bytes, current.write_bytes, elapsed_secs),
    }
}

// ------------------------------------------------------------- processes

/// Human-readable process state derived from the one-character `/proc` field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    Sleeping,
    DiskSleep,
    Zombie,
    Stopped,
    Idle,
    #[default]
    Other,
}

impl ProcessState {
    pub fn from_char(value: char) -> Self {
        match value {
            'R' => Self::Running,
            'S' => Self::Sleeping,
            'D' => Self::DiskSleep,
            'Z' => Self::Zombie,
            'T' | 't' => Self::Stopped,
            'I' => Self::Idle,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Sleeping => "Sleeping",
            Self::DiskSleep => "Disk sleep",
            Self::Zombie => "Zombie",
            Self::Stopped => "Stopped",
            Self::Idle => "Idle",
            Self::Other => "Unknown",
        }
    }
}

/// The fields we need from `/proc/<pid>/stat`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcStat {
    pub pid: u32,
    pub name: String,
    pub state: ProcessState,
    pub ppid: u32,
    pub utime: u64,
    pub stime: u64,
    pub nice: i32,
    pub num_threads: u32,
    pub starttime: u64,
    pub rss_pages: u64,
}

/// Parses one `/proc/<pid>/stat` line.
///
/// The command name may contain spaces and parentheses, so the closing
/// delimiter is located with `rfind(')')` rather than the first `)`.
pub fn parse_proc_stat(text: &str) -> Option<ProcStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid = text[..open].trim().parse::<u32>().ok()?;
    let name = text[open + 1..close].to_string();
    let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
    if fields.len() < 2 {
        return None;
    }
    let state = fields[0]
        .chars()
        .next()
        .map(ProcessState::from_char)
        .unwrap_or_default();
    let number = |index: usize| -> u64 {
        fields
            .get(index)
            .and_then(|token| token.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let ppid = number(1).min(u64::from(u32::MAX)) as u32;
    let utime = number(11);
    let stime = number(12);
    let nice = fields
        .get(16)
        .and_then(|token| token.parse::<i32>().ok())
        .unwrap_or(0);
    let num_threads = number(17).min(u64::from(u32::MAX)) as u32;
    let starttime = number(19);
    let rss_pages = number(21);
    Some(ProcStat {
        pid,
        name,
        state,
        ppid,
        utime,
        stime,
        nice,
        num_threads,
        starttime,
        rss_pages,
    })
}

/// Resident set size in pages from `/proc/<pid>/statm` (second field).
pub fn parse_proc_statm(text: &str) -> Option<u64> {
    text.split_whitespace().nth(1)?.parse::<u64>().ok()
}

fn status_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        if name.trim() == key {
            return Some(rest);
        }
    }
    None
}

fn status_u64(text: &str, key: &str) -> Option<u64> {
    status_field(text, key)?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()
}

/// First UID from `/proc/<pid>/status`.
pub fn parse_proc_status_uid(text: &str) -> Option<u32> {
    status_field(text, "Uid")?
        .split_whitespace()
        .next()?
        .parse::<u32>()
        .ok()
}

/// The UID of the user running this process (the current desktop session
/// user), used to filter "My Processes".
pub fn current_uid() -> Option<u32> {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| parse_proc_status_uid(&text))
        .or_else(|| fs::metadata("/proc/self").ok().map(|meta| meta.uid()))
}

/// Full detail view for one process, read from `/proc/<pid>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessDetails {
    pub pid: u32,
    pub name: String,
    pub cmdline: String,
    pub exe: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub ppid: u32,
    pub uid: u32,
    pub threads: u32,
    pub nice: i32,
    pub vm_rss_bytes: u64,
    pub rss_shmem_bytes: u64,
    pub rss_file_bytes: u64,
}

fn status_kib_bytes(text: &str, key: &str) -> u64 {
    status_u64(text, key).unwrap_or(0).saturating_mul(1024)
}

/// Reads process details from a procfs root, e.g. `/proc` or a test fixture.
///
/// `cmdline`, `exe`, `cwd`, `status` and `stat` are all optional except the
/// identity fields in `stat`; missing optional files become `None` / zero so
/// kernel threads and short-lived processes still produce a useful dialog.
pub fn read_process_details(proc_root: &Path, pid: u32) -> Option<ProcessDetails> {
    let base = proc_root.join(pid.to_string());
    let stat = fs::read_to_string(base.join("stat"))
        .ok()
        .and_then(|text| parse_proc_stat(&text))?;
    let status = fs::read_to_string(base.join("status")).unwrap_or_default();
    let cmdline_raw = fs::read(base.join("cmdline")).unwrap_or_default();
    let cmdline = parse_cmdline(&cmdline_raw);
    let exe = fs::read_link(base.join("exe")).ok();
    let cwd = fs::read_link(base.join("cwd")).ok();
    let uid = parse_proc_status_uid(&status)
        .or_else(|| {
            fs::metadata(base.join("status"))
                .ok()
                .map(|meta| meta.uid())
        })
        .unwrap_or(0);
    let ppid = status_u64(&status, "PPid")
        .map(|value| value.min(u64::from(u32::MAX)) as u32)
        .unwrap_or(stat.ppid);
    let threads = status_u64(&status, "Threads")
        .map(|value| value.min(u64::from(u32::MAX)) as u32)
        .unwrap_or(stat.num_threads);
    Some(ProcessDetails {
        pid: stat.pid,
        name: stat.name,
        cmdline,
        exe,
        cwd,
        ppid,
        uid,
        threads,
        nice: stat.nice,
        vm_rss_bytes: status_kib_bytes(&status, "VmRSS"),
        rss_shmem_bytes: status_kib_bytes(&status, "RssShmem"),
        rss_file_bytes: status_kib_bytes(&status, "RssFile"),
    })
}

/// Parses `/etc/passwd` into a UID -> username map (first entry wins).
pub fn parse_passwd(text: &str) -> HashMap<u32, String> {
    let mut users = HashMap::new();
    for line in text.lines() {
        let mut fields = line.split(':');
        let Some(name) = fields.next() else {
            continue;
        };
        if fields.next().is_none() {
            continue;
        }
        let Some(uid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        users.entry(uid).or_insert_with(|| name.to_string());
    }
    users
}

/// Formats a NUL-separated `/proc/<pid>/cmdline` as a single display string.
pub fn parse_cmdline(bytes: &[u8]) -> String {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A process row shown in the Processes tab.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub command: String,
    pub user: String,
    pub uid: u32,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    pub state: ProcessState,
    pub threads: u32,
}

/// Columns the Processes list can be sorted by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProcessSortKey {
    Name,
    Pid,
    #[default]
    Cpu,
    Memory,
    State,
}

/// Sort direction for the Processes list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortDirection {
    Ascending,
    #[default]
    Descending,
}

/// Which processes are visible in the Processes tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProcessScope {
    #[default]
    My,
    All,
}

impl ProcessScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::My => "My Processes",
            Self::All => "All Processes",
        }
    }

    pub fn matches(self, process: &ProcessInfo, current_uid: u32) -> bool {
        match self {
            Self::My => process.uid == current_uid,
            Self::All => true,
        }
    }
}

impl SortDirection {
    pub fn toggled(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }
}

/// Whether a process matches the live search text (name, command, or PID).
pub fn process_matches(process: &ProcessInfo, query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let lowered = query.to_ascii_lowercase();
    process.name.to_ascii_lowercase().contains(&lowered)
        || process.command.to_ascii_lowercase().contains(&lowered)
        || process.pid.to_string().contains(query)
}

/// Filters and sorts processes for display.
pub fn filter_and_sort_processes(
    processes: &[ProcessInfo],
    query: &str,
    key: ProcessSortKey,
    direction: SortDirection,
) -> Vec<ProcessInfo> {
    filter_and_sort_processes_in_scope(processes, query, key, direction, ProcessScope::All, 0)
}

/// Filters by query and owner scope, then sorts processes for display.
pub fn filter_and_sort_processes_in_scope(
    processes: &[ProcessInfo],
    query: &str,
    key: ProcessSortKey,
    direction: SortDirection,
    scope: ProcessScope,
    current_uid: u32,
) -> Vec<ProcessInfo> {
    let mut visible: Vec<ProcessInfo> = processes
        .iter()
        .filter(|process| process_matches(process, query) && scope.matches(process, current_uid))
        .cloned()
        .collect();
    visible.sort_by(|left, right| {
        let ordering = match key {
            ProcessSortKey::Name => left
                .name
                .to_ascii_lowercase()
                .cmp(&right.name.to_ascii_lowercase())
                .then_with(|| left.name.cmp(&right.name)),
            ProcessSortKey::Pid => left.pid.cmp(&right.pid),
            ProcessSortKey::Cpu => left.cpu_percent.total_cmp(&right.cpu_percent),
            ProcessSortKey::Memory => left.memory_bytes.cmp(&right.memory_bytes),
            ProcessSortKey::State => left.state.label().cmp(right.state.label()),
        }
        .then_with(|| left.pid.cmp(&right.pid));
        match direction {
            SortDirection::Ascending => ordering,
            SortDirection::Descending => ordering.reverse(),
        }
    });
    visible
}

// ------------------------------------------------------------ filesystems

/// A real mounted filesystem discovered in `/proc/mounts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountEntry {
    pub device: String,
    pub mount_point: PathBuf,
    pub filesystem: String,
}

const REAL_FILESYSTEMS: &[&str] = &[
    "ext2",
    "ext3",
    "ext4",
    "btrfs",
    "xfs",
    "f2fs",
    "zfs",
    "vfat",
    "exfat",
    "ntfs",
    "ntfs3",
    "fuseblk",
    "hfsplus",
    "bcachefs",
    "jfs",
    "reiserfs",
    "cifs",
    "smb3",
    "nfs",
    "nfs4",
    "fuse.sshfs",
    "fuse.rclone",
    "fuse.mergerfs",
];

/// Undoes the octal escapes `/proc/mounts` uses for spaces and tabs.
pub fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = String::with_capacity(field.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && let Ok(code) = u8::from_str_radix(&field[index + 1..index + 4], 8)
            && let Some(character) = char::from_u32(u32::from(code))
        {
            out.push(character);
            index += 4;
            continue;
        }
        let character = field[index..].chars().next().unwrap_or('\u{fffd}');
        out.push(character);
        index += character.len_utf8();
    }
    out
}

fn is_user_visible_mount(filesystem: &str, mount_point: &Path) -> bool {
    if filesystem == "tmpfs" || !REAL_FILESYSTEMS.contains(&filesystem) {
        return false;
    }
    let text = mount_point.to_string_lossy();
    if text.is_empty() || text == "/" {
        return true;
    }
    for prefix in [
        "/proc",
        "/sys",
        "/dev",
        "/run/user",
        "/run/lock",
        "/snap",
        "/var/lib/docker",
        "/boot",
        "/efi",
        "/var/lib/waydroid",
        "/var/lib/containers",
        "/var/lib/lxc",
        "/var/lib/lxd",
        "/var/lib/flatpak",
    ] {
        if text == prefix || text.starts_with(&format!("{prefix}/")) {
            return false;
        }
    }
    true
}

/// Parses `/proc/mounts`, keeping real mounted storage volumes.
pub fn parse_mounts(text: &str) -> Vec<MountEntry> {
    let mut mounts = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let device = unescape_mount_field(fields[0]);
        let mount_point = PathBuf::from(unescape_mount_field(fields[1]));
        let filesystem = fields[2].to_string();
        if !mount_point.is_absolute() || !is_user_visible_mount(&filesystem, &mount_point) {
            continue;
        }
        mounts.push(MountEntry {
            device,
            mount_point,
            filesystem,
        });
    }
    mounts.sort_by(|left, right| left.mount_point.cmp(&right.mount_point));
    mounts
}

// --------------------------------------------------------------- signals

/// Signals exposed in the Processes UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
    Stop,
    Cont,
}

impl Signal {
    pub fn arg(self) -> &'static str {
        match self {
            Self::Term => "TERM",
            Self::Kill => "KILL",
            Self::Stop => "STOP",
            Self::Cont => "CONT",
        }
    }
}

/// Sends a signal through the `kill` utility using only safe Rust.
///
/// PID 0 (the caller's process group) and PID 1 (init) are refused. The child
/// is reaped on a detached helper thread so the UI never blocks.
pub fn send_signal(pid: u32, signal: Signal) -> io::Result<()> {
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal PID 0 or 1",
        ));
    }
    let mut child = Command::new("kill")
        .arg(format!("-{}", signal.arg()))
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_process(
        pid: u32,
        name: &str,
        cpu: f64,
        memory: u64,
        state: ProcessState,
    ) -> ProcessInfo {
        ProcessInfo {
            pid,
            name: name.to_string(),
            command: format!("/usr/bin/{name} --flag"),
            user: "tester".to_string(),
            uid: 1000,
            cpu_percent: cpu,
            memory_bytes: memory,
            state,
            threads: 1,
        }
    }

    #[test]
    fn proc_stat_delta_is_accurate_for_total_and_cores() {
        let before = "\
cpu  100 0 100 100 0 0 0 0 0 0
cpu0 60 0 60 40 0 0 0 0 0 0
cpu1 40 0 40 60 0 0 0 0 0 0
intr 12345
";
        let after = "\
cpu  150 0 150 150 50 0 0 0 0 0
cpu0 90 0 90 60 0 0 0 0 0 0
cpu1 60 0 60 90 50 0 0 0 0 0
intr 12345
";
        let previous = parse_cpu_stat(before).expect("fixture parses");
        let current = parse_cpu_stat(after).expect("fixture parses");
        assert_eq!(previous.per_core.len(), 2);
        assert_eq!(previous.per_core[0].0, 0);
        assert_eq!(previous.per_core[1].0, 1);
        let usage = cpu_usage(Some(&previous), &current);
        // Total delta: busy 100, total 200 => 50%.
        assert!((usage.percent - 50.0).abs() < 1e-9, "{}", usage.percent);
        // Core 0 delta: busy 60, total 80 => 75%. Core 1: busy 40, total 120 => 33.3%.
        assert!((usage.per_core[0] - 75.0).abs() < 1e-9);
        assert!((usage.per_core[1] - 100.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn proc_stat_wrap_and_zero_delta_are_clamped() {
        let before =
            parse_cpu_stat("cpu  100 50 100 100 20 0 0 0 0 0\ncpu0 100 50 100 100 20 0 0 0 0 0\n")
                .unwrap();
        let after =
            parse_cpu_stat("cpu  10 5 10 10 2 0 0 0 0 0\ncpu0 10 5 10 10 2 0 0 0 0 0\n").unwrap();
        let usage = cpu_usage(Some(&before), &after);
        assert_eq!(usage.percent, 0.0);
        assert_eq!(usage.per_core, vec![0.0]);
        // Identical counters have no elapsed ticks and report zero.
        let unchanged = cpu_usage(Some(&after), &after);
        assert_eq!(unchanged.percent, 0.0);
        // A malicious fixture where busy exceeds total cannot exceed 100%.
        let empty = parse_cpu_stat("cpu\n").unwrap();
        assert_eq!(empty.total, CpuTimes::default());
        let none = parse_cpu_stat("intr 1\n");
        assert!(none.is_none());
    }

    #[test]
    fn first_sample_uses_cumulative_usage() {
        let stat =
            parse_cpu_stat("cpu  60 0 40 100 0 0 0 0 0 0\ncpu0 60 0 40 100 0 0 0 0 0 0\n").unwrap();
        let usage = cpu_usage(None, &stat);
        assert!((usage.percent - 50.0).abs() < 1e-9);
        assert!((usage.per_core[0] - 50.0).abs() < 1e-9);
    }

    #[test]
    fn cpuinfo_loadavg_and_uptime_parse() {
        let cpuinfo = "\
processor\t: 0
model name\t: AMD Ryzen 7 7840U w/ Radeon 780M Graphics
cpu MHz\t\t: 1600.000

processor\t: 1
model name\t: AMD Ryzen 7 7840U w/ Radeon 780M Graphics
cpu MHz\t\t: 2400.000
";
        let info = parse_cpuinfo(cpuinfo);
        assert!(info.model.contains("Ryzen 7"));
        assert_eq!(info.logical_cores, 2);
        assert_eq!(info.clock_mhz, Some(2000.0));

        assert_eq!(
            parse_loadavg("0.42 0.31 0.25 2/560 12345"),
            [0.42, 0.31, 0.25]
        );
        assert_eq!(parse_loadavg("garbage"), [0.0, 0.0, 0.0]);
        assert_eq!(parse_uptime("12345.67 45678.90"), 12345.67);
        assert_eq!(parse_uptime(""), 0.0);
    }

    #[test]
    fn meminfo_uses_mem_available_and_swap_delta() {
        let text = "\
MemTotal:       16384000 kB
MemFree:         4096000 kB
MemAvailable:    8192000 kB
Buffers:          512000 kB
Cached:          3072000 kB
SwapCached:            0 kB
SwapTotal:       4096000 kB
SwapFree:        2048000 kB
";
        let memory = parse_meminfo(text);
        assert_eq!(memory.total, 16_384_000 * 1024);
        assert_eq!(memory.available, 8_192_000 * 1024);
        assert_eq!(memory.used(), (16_384_000 - 8_192_000) * 1024);
        assert_eq!(memory.cached_buffers(), (3_072_000 + 512_000) * 1024);
        assert_eq!(memory.swap_used(), (4_096_000 - 2_048_000) * 1024);

        // Older kernels without MemAvailable fall back to free + buffers + cached.
        let fallback =
            parse_meminfo("MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 100 kB\nCached: 200 kB\n");
        assert_eq!(fallback.available, 400 * 1024);
    }

    #[test]
    fn net_dev_sums_non_loopback_and_computes_rates() {
        let text = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 999999999 0 0 0 0 0 0 0 999999999 0 0 0 0 0 0 0
  eth0: 1000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0
 wlan0:  500 0 0 0 0 0 0 0  750 0 0 0 0 0 0 0
";
        let before = parse_net_dev(text);
        assert_eq!(
            before,
            NetCounters {
                rx_bytes: 1500,
                tx_bytes: 2750
            }
        );
        let after = NetCounters {
            rx_bytes: 3500,
            tx_bytes: 4750,
        };
        let rates = net_rates(Some(before), after, 2.0);
        assert_eq!(rates.rx_per_sec, 1000.0);
        assert_eq!(rates.tx_per_sec, 1000.0);
        // Counter reset produces zero, not a negative or huge value.
        let reset = net_rates(Some(after), NetCounters::default(), 1.0);
        assert_eq!(reset.rx_per_sec, 0.0);
        assert_eq!(reset.tx_per_sec, 0.0);
        assert_eq!(net_rates(None, after, 1.0), NetRates::default());
    }

    #[test]
    fn diskstats_deduplicates_partitions_when_whole_disk_exists() {
        // Columns: major minor name reads merged sectors_read ms writes merged sectors_written ms ...
        let text = "\
   8       0 sda 10 0 100 0 20 0 200 0 0 0 0
   8       1 sda1 10 0 100 0 20 0 200 0 0 0 0
 259       0 nvme0n1 1 0 400 0 2 0 800 0 0 0 0
 259       1 nvme0n1p1 1 0 400 0 2 0 800 0 0 0 0
 253       0 vda 5 0 50 0 5 0 60 0 0 0 0
 253       1 vda1 5 0 50 0 5 0 60 0 0 0 0
 179       0 mmcblk0 3 0 30 0 3 0 40 0 0 0 0
 179       1 mmcblk0p1 3 0 30 0 3 0 40 0 0 0 0
   7       0 loop0 9 0 999 0 9 0 999 0 0 0 0
";
        let counters = parse_diskstats(text);
        // Whole disks: (100 + 400 + 50 + 30) * 512 read, (200 + 800 + 60 + 40) * 512 write.
        assert_eq!(counters.read_bytes, (100 + 400 + 50 + 30) * 512);
        assert_eq!(counters.write_bytes, (200 + 800 + 60 + 40) * 512);

        // A partition without its whole disk in the table is still counted.
        let partition_only = "   8       1 sda1 10 0 100 0 20 0 200 0 0 0 0\n";
        let counters = parse_diskstats(partition_only);
        assert_eq!(counters.read_bytes, 100 * 512);
        assert_eq!(counters.write_bytes, 200 * 512);

        let rates = disk_rates(
            Some(counters),
            DiskCounters {
                read_bytes: 100 * 512 + 2048,
                write_bytes: 200 * 512 + 4096,
            },
            2.0,
        );
        assert_eq!(rates.read_per_sec, 1024.0);
        assert_eq!(rates.write_per_sec, 2048.0);
    }

    #[test]
    fn proc_stat_handles_spaces_and_parentheses_in_comm() {
        let line = "4242 (Web Content) S 1 4242 4242 0 -1 4194560 100 0 0 0 10 5 0 0 20 0 4 0 12345 1000000 50 0";
        let stat = parse_proc_stat(line).expect("Web Content parses");
        assert_eq!(stat.pid, 4242);
        assert_eq!(stat.name, "Web Content");
        assert_eq!(stat.state, ProcessState::Sleeping);
        assert_eq!(stat.ppid, 1);
        assert_eq!(stat.utime, 10);
        assert_eq!(stat.stime, 5);
        assert_eq!(stat.num_threads, 4);
        assert_eq!(stat.starttime, 12345);
        assert_eq!(stat.rss_pages, 50);

        let line =
            "777 (osu! (1)) R 10 777 777 0 -1 0 0 0 0 0 100 50 0 0 20 0 8 0 999 2000000 75 0";
        let stat = parse_proc_stat(line).expect("nested parens parse");
        assert_eq!(stat.pid, 777);
        assert_eq!(stat.name, "osu! (1)");
        assert_eq!(stat.state, ProcessState::Running);
        assert_eq!(stat.utime, 100);
        assert_eq!(stat.stime, 50);
        assert_eq!(stat.nice, 0);
        assert_eq!(stat.num_threads, 8);
        assert_eq!(stat.rss_pages, 75);

        assert!(parse_proc_stat("garbage").is_none());
        assert!(parse_proc_stat("1 ()").is_none());
    }

    #[test]
    fn process_details_reads_cmdline_links_status_and_stat() {
        let root = std::env::temp_dir().join(format!(
            "delima-procfs-details-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let pid = 4242;
        let base = root.join(pid.to_string());
        fs::create_dir_all(&base).unwrap();
        let target = root.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(root.join("exe-target"), "").unwrap();
        std::os::unix::fs::symlink(root.join("exe-target"), base.join("exe")).unwrap();
        std::os::unix::fs::symlink(&target, base.join("cwd")).unwrap();
        fs::write(base.join("cmdline"), b"/usr/bin/worker\0--jobs\0").unwrap();
        fs::write(
            base.join("status"),
            "\
Name:\tworker
State:\tS (sleeping)
Pid:\t4242
PPid:\t17
Uid:\t1000\t1000\t1000\t1000
Threads:\t7
VmRSS:\t2048 kB
RssShmem:\t256 kB
RssFile:\t1024 kB
",
        )
        .unwrap();
        fs::write(
            base.join("stat"),
            "4242 (worker) S 17 4242 4242 0 -1 0 0 0 0 0 10 5 0 0 20 5 4 0 111 1000000 50 0",
        )
        .unwrap();
        let details = read_process_details(&root, pid).expect("details parse");
        assert_eq!(details.pid, 4242);
        assert_eq!(details.name, "worker");
        assert_eq!(details.cmdline, "/usr/bin/worker --jobs");
        assert_eq!(details.exe, Some(root.join("exe-target")));
        assert_eq!(details.cwd, Some(target));
        assert_eq!(details.ppid, 17);
        assert_eq!(details.uid, 1000);
        assert_eq!(details.threads, 7);
        assert_eq!(details.nice, 5);
        assert_eq!(details.vm_rss_bytes, 2048 * 1024);
        assert_eq!(details.rss_shmem_bytes, 256 * 1024);
        assert_eq!(details.rss_file_bytes, 1024 * 1024);
        assert!(read_process_details(&root, 9999).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn process_uid_scope_separates_current_user_from_root() {
        let mut mine = sample_process(10, "editor", 1.0, 10, ProcessState::Sleeping);
        mine.uid = 1000;
        let mut root_proc = sample_process(11, "kthreadd", 0.0, 0, ProcessState::Idle);
        root_proc.uid = 0;
        root_proc.user = "root".to_string();
        let processes = vec![root_proc, mine];
        let my_scope = filter_and_sort_processes_in_scope(
            &processes,
            "",
            ProcessSortKey::Pid,
            SortDirection::Ascending,
            ProcessScope::My,
            1000,
        );
        assert_eq!(my_scope.len(), 1);
        assert_eq!(my_scope[0].pid, 10);
        let all_scope = filter_and_sort_processes_in_scope(
            &processes,
            "",
            ProcessSortKey::Pid,
            SortDirection::Ascending,
            ProcessScope::All,
            1000,
        );
        assert_eq!(all_scope.len(), 2);
        let query_and_scope = filter_and_sort_processes_in_scope(
            &processes,
            "kernel",
            ProcessSortKey::Pid,
            SortDirection::Ascending,
            ProcessScope::My,
            1000,
        );
        assert!(query_and_scope.is_empty());
    }

    #[test]
    fn process_auxiliary_files_parse() {
        assert_eq!(parse_proc_statm("1000 250 10 5 0 0 0"), Some(250));
        assert_eq!(parse_proc_statm("bad"), None);
        assert_eq!(
            parse_proc_status_uid("Name:\tbash\nUid:\t1000\t1000\t1000\t1000\n"),
            Some(1000)
        );
        assert_eq!(parse_proc_status_uid("Gid:\t1000\n"), None);
        assert!(current_uid().is_some());
        let passwd =
            parse_passwd("root:x:0:0:root:/root:/bin/bash\nbob:x:1000:1000::/home/bob:/bin/zsh\n");
        assert_eq!(passwd.get(&0).map(String::as_str), Some("root"));
        assert_eq!(passwd.get(&1000).map(String::as_str), Some("bob"));
        assert_eq!(
            parse_cmdline(b"/usr/bin/firefox\0--new-window\0https://example.com\0"),
            "/usr/bin/firefox --new-window https://example.com"
        );
        assert_eq!(parse_cmdline(b"\0\0"), "");
    }

    #[test]
    fn process_filtering_and_sorting_work() {
        let processes = vec![
            sample_process(3, "Wayland compositor", 12.5, 400, ProcessState::Running),
            sample_process(1, "init", 0.0, 100, ProcessState::Sleeping),
            sample_process(20, "firefox", 40.0, 900, ProcessState::Sleeping),
            sample_process(4, "zombie", 0.0, 0, ProcessState::Zombie),
        ];
        // Filter by name, command and PID.
        let filtered = filter_and_sort_processes(
            &processes,
            "fire",
            ProcessSortKey::Name,
            SortDirection::Ascending,
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, 20);
        let by_pid = filter_and_sort_processes(
            &processes,
            "4",
            ProcessSortKey::Pid,
            SortDirection::Ascending,
        );
        assert_eq!(by_pid.iter().map(|p| p.pid).collect::<Vec<_>>(), vec![4]);
        let by_command = filter_and_sort_processes(
            &processes,
            "--flag",
            ProcessSortKey::Pid,
            SortDirection::Ascending,
        );
        assert_eq!(by_command.len(), 4);
        // Sort by CPU descending.
        let by_cpu = filter_and_sort_processes(
            &processes,
            "",
            ProcessSortKey::Cpu,
            SortDirection::Descending,
        );
        assert_eq!(by_cpu[0].pid, 20);
        assert_eq!(by_cpu[1].pid, 3);
        // Sort by memory ascending.
        let by_memory = filter_and_sort_processes(
            &processes,
            "",
            ProcessSortKey::Memory,
            SortDirection::Ascending,
        );
        assert_eq!(by_memory[0].pid, 4);
        assert_eq!(by_memory.last().map(|p| p.pid), Some(20));
        // Filter with surrounding whitespace is treated as empty.
        assert_eq!(
            filter_and_sort_processes(
                &processes,
                "   ",
                ProcessSortKey::Pid,
                SortDirection::Ascending
            )
            .len(),
            4
        );
    }

    #[test]
    fn mounts_keep_real_filesystems_and_hide_system_mounts() {
        let text = "\
proc /proc proc rw,nosuid 0 0
sysfs /sys sysfs rw 0 0
tmpfs /run tmpfs rw 0 0
tmpfs /tmp tmpfs rw 0 0
tmpfs /dev/shm tmpfs rw 0 0
devpts /dev/pts devpts rw 0 0
cgroup2 /sys/fs/cgroup cgroup2 rw 0 0
/dev/nvme0n1p2 / ext4 rw 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
/dev/nvme0n1p3 /boot ext4 rw 0 0
/dev/sda2 /efi vfat rw 0 0
/dev/sda1 /mnt/My\\040Drive ext4 rw 0 0
//server/share /mnt/share cifs rw 0 0
/dev/sda3 /var/lib/waydroid/data ext4 rw 0 0
";
        let mounts = parse_mounts(text);
        let points: Vec<String> = mounts
            .iter()
            .map(|mount| mount.mount_point.display().to_string())
            .collect();
        assert_eq!(points, vec!["/", "/mnt/My Drive", "/mnt/share"]);
        assert_eq!(mounts[0].device, "/dev/nvme0n1p2");
        assert_eq!(mounts[0].filesystem, "ext4");
        assert_eq!(mounts[1].mount_point, Path::new("/mnt/My Drive"));
    }

    #[test]
    fn signals_refuse_pid_zero_and_one() {
        assert_eq!(Signal::Term.arg(), "TERM");
        assert_eq!(Signal::Kill.arg(), "KILL");
        assert_eq!(Signal::Stop.arg(), "STOP");
        assert_eq!(Signal::Cont.arg(), "CONT");
        assert!(send_signal(0, Signal::Term).is_err());
        assert!(send_signal(1, Signal::Kill).is_err());
    }
}
