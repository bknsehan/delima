//! Optional `/sys` telemetry: hwmon temperatures and DRM GPU readings.
//!
//! Every parser degrades gracefully: a missing attribute or an unreadable
//! sensor becomes `None` rather than an error, so the UI can omit cards or mark
//! fields N/A on machines that do not expose them.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Which card a temperature belongs to, used to surface CPU/GPU temperatures
/// prominently in the Resources tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalKind {
    Cpu,
    Gpu,
    Other,
}

/// One temperature sensor reading in degrees Celsius.
#[derive(Clone, Debug, PartialEq)]
pub struct Temperature {
    pub source: String,
    pub label: String,
    pub celsius: f64,
    pub kind: ThermalKind,
}

/// Parses a hwmon `temp*_input` value in millidegrees Celsius.
///
/// Out-of-range values are treated as unavailable instead of being shown as
/// impossible temperatures.
pub fn parse_temp_input(text: &str) -> Option<f64> {
    let millidegrees = text.trim().parse::<i64>().ok()?;
    if !(-50_000..=200_000).contains(&millidegrees) {
        return None;
    }
    Some(millidegrees as f64 / 1000.0)
}

/// Classifies a hwmon sensor as CPU, GPU or other from its chip name and label.
pub fn classify_temperature(source: &str, label: &str) -> ThermalKind {
    let source = source.to_ascii_lowercase();
    let label = label.to_ascii_lowercase();
    if ["amdgpu", "nouveau", "radeon", "i915", "xe"]
        .iter()
        .any(|needle| source.contains(needle))
        || label.contains("gpu")
        || label.contains("vram")
    {
        return ThermalKind::Gpu;
    }
    if [
        "coretemp",
        "k10temp",
        "zenpower",
        "cpu_thermal",
        "soc_thermal",
        "acpitz",
    ]
    .iter()
    .any(|needle| source.contains(needle))
        || label.contains("package")
        || label.contains("tctl")
        || label.contains("tdie")
        || label.contains("cpu")
        || label.contains("core")
    {
        return ThermalKind::Cpu;
    }
    ThermalKind::Other
}

/// Builds a [`Temperature`] from raw hwmon fields.
pub fn make_temperature(source: &str, label: &str, input: &str) -> Option<Temperature> {
    let celsius = parse_temp_input(input)?;
    let source = source.trim();
    let label = label.trim();
    let (source, label) = if label.is_empty() {
        (
            if source.is_empty() { "hwmon" } else { source }.to_string(),
            if source.is_empty() { "hwmon" } else { source }.to_string(),
        )
    } else {
        (
            if source.is_empty() { "hwmon" } else { source }.to_string(),
            label.to_string(),
        )
    };
    let kind = classify_temperature(&source, &label);
    Some(Temperature {
        source,
        label,
        celsius,
        kind,
    })
}

fn temp_index(name: &str) -> u32 {
    name.strip_prefix("temp")
        .and_then(|rest| rest.parse::<u32>().ok())
        .unwrap_or(u32::MAX)
}

/// Reads every `temp*_input` under `/sys/class/hwmon/hwmon*`.
pub fn read_hwmon(root: &Path) -> Vec<Temperature> {
    let base = root.join("sys/class/hwmon");
    let Ok(entries) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut directories: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("hwmon") && path.is_dir())
        })
        .collect();
    directories.sort();

    let mut readings = Vec::new();
    for directory in directories {
        let source = fs::read_to_string(directory.join("name"))
            .map(|name| name.trim().to_string())
            .ok()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "hwmon".to_string());
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut prefixes: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                let prefix = name.strip_suffix("_input")?;
                prefix.starts_with("temp").then(|| prefix.to_string())
            })
            .collect();
        prefixes.sort_by_key(|prefix| temp_index(prefix));
        prefixes.dedup();
        for prefix in prefixes {
            let Ok(input) = fs::read_to_string(directory.join(format!("{prefix}_input"))) else {
                continue;
            };
            let label = fs::read_to_string(directory.join(format!("{prefix}_label")))
                .map(|label| label.trim().to_string())
                .unwrap_or_default();
            if let Some(reading) = make_temperature(&source, &label, &input) {
                readings.push(reading);
            }
        }
    }
    readings.sort_by(|left, right| {
        let priority = |kind: ThermalKind| match kind {
            ThermalKind::Cpu => 0,
            ThermalKind::Gpu => 1,
            ThermalKind::Other => 2,
        };
        priority(left.kind)
            .cmp(&priority(right.kind))
            .then_with(|| left.source.cmp(&right.source))
            .then_with(|| left.label.cmp(&right.label))
    });
    readings
}

/// Preferred CPU package/edge temperature, if any CPU sensor is present.
pub fn cpu_temperature(readings: &[Temperature]) -> Option<&Temperature> {
    readings
        .iter()
        .find(|reading| reading.kind == ThermalKind::Cpu)
}

/// Preferred GPU temperature, if any GPU sensor is present.
pub fn gpu_temperature(readings: &[Temperature]) -> Option<&Temperature> {
    readings
        .iter()
        .find(|reading| reading.kind == ThermalKind::Gpu)
}

// ------------------------------------------------------------------- DRM

/// One DRM GPU discovered under `/sys/class/drm/card*`.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuReading {
    pub name: String,
    pub driver: String,
    pub busy_percent: Option<f64>,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
}

/// Extracts `DRIVER` and `PCI_ID` from a DRM device `uevent` file.
pub fn parse_drm_uevent(text: &str) -> (Option<String>, Option<String>) {
    let mut driver = None;
    let mut pci_id = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "DRIVER" => driver = Some(value.to_string()),
            "PCI_ID" => pci_id = Some(value.to_string()),
            _ => {}
        }
    }
    (driver, pci_id)
}

/// Parses an AMD-style `gpu_busy_percent` attribute.
pub fn parse_busy_percent(text: &str) -> Option<f64> {
    let value = text.trim().parse::<f64>().ok()?;
    value.is_finite().then(|| value.clamp(0.0, 100.0))
}

/// Parses a VRAM byte-count attribute.
pub fn parse_mem_info(text: &str) -> Option<u64> {
    text.trim().parse::<u64>().ok()
}

/// Parsed vendor and device names from the system `pci.ids` database.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PciIds {
    vendors: HashMap<String, String>,
    devices: HashMap<(String, String), String>,
}

impl PciIds {
    /// Resolves `vendor:device` (for example `8086:0412`) to a display name.
    pub fn lookup(&self, pci_id: &str) -> Option<String> {
        let (vendor, device) = pci_id.split_once(':')?;
        let vendor = vendor.trim().to_ascii_lowercase();
        let device = device.trim().to_ascii_lowercase();
        let device_name = self.devices.get(&(vendor.clone(), device))?;
        Some(match self.vendors.get(&vendor) {
            Some(vendor_name) => format!("{vendor_name} {device_name}"),
            None => device_name.clone(),
        })
    }
}

/// Parses the `pci.ids` database (vendor and device names only).
///
/// Vendor lines are unindented (`8086  Intel Corporation`), device lines are
/// indented once (`\t0412  Name`) and subsystem lines are indented twice, so
/// subsystem entries are ignored. Class sections (`C 03 ...`) end whatever
/// vendor block was open.
pub fn parse_pci_ids(text: &str) -> PciIds {
    let mut table = PciIds::default();
    let mut current_vendor: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let leading = &line[..line.len() - line.trim_start().len()];
        let tabs = leading.chars().filter(|c| *c == '\t').count();
        let spaces = leading.chars().filter(|c| *c == ' ').count();
        let depth = if tabs > 0 { tabs } else { spaces.div_ceil(4) };
        if depth == 0 {
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let Some(id) = parts.next() else {
                continue;
            };
            let name = parts.next().unwrap_or("").trim();
            if id.len() == 4 && id.chars().all(|c| c.is_ascii_hexdigit()) && !name.is_empty() {
                let id = id.to_ascii_lowercase();
                table.vendors.insert(id.clone(), name.to_string());
                current_vendor = Some(id);
            } else {
                current_vendor = None;
            }
            continue;
        }
        if depth > 1 {
            continue;
        }
        let Some(vendor) = current_vendor.as_ref() else {
            continue;
        };
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(id) = parts.next() else {
            continue;
        };
        let name = parts.next().unwrap_or("").trim();
        if id.len() != 4 || !id.chars().all(|c| c.is_ascii_hexdigit()) || name.is_empty() {
            continue;
        }
        table
            .devices
            .insert((vendor.clone(), id.to_ascii_lowercase()), name.to_string());
    }
    table
}

/// Builds a lowercase `vendor:device` PCI ID from sysfs hex attribute text.
pub fn pci_id_from_vendor_device(vendor: &str, device: &str) -> Option<String> {
    fn normalize(text: &str) -> Option<String> {
        let trimmed = text.trim();
        let hex = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        if hex.is_empty() || hex.len() > 4 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let value = u16::from_str_radix(hex, 16).ok()?;
        Some(format!("{value:04x}"))
    }
    Some(format!("{}:{}", normalize(vendor)?, normalize(device)?))
}

fn trimmed_file(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn default_pci_ids_path() -> Option<PathBuf> {
    [
        PathBuf::from("/usr/share/hwdata/pci.ids"),
        PathBuf::from("/usr/share/misc/pci.ids"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

fn gpu_rank(busy_percent: Option<f64>, vram_total: Option<u64>, boot_vga: bool) -> u8 {
    let active = busy_percent.is_some() || vram_total.is_some() || boot_vga;
    let mut score = u8::from(active) * 8;
    if busy_percent.is_some() {
        score += 2;
    }
    if vram_total.is_some() {
        score += 2;
    }
    if boot_vga {
        score += 1;
    }
    score
}

#[allow(clippy::too_many_arguments)]
fn make_gpu(
    card: &str,
    driver: Option<&str>,
    pci_id: Option<&str>,
    product_name: Option<&str>,
    pci_name: Option<&str>,
    busy_text: Option<&str>,
    vram_used_text: Option<&str>,
    vram_total_text: Option<&str>,
) -> Option<GpuReading> {
    let driver = driver.map(str::trim).filter(|value| !value.is_empty());
    let pci_id = pci_id.map(str::trim).filter(|value| !value.is_empty());
    let product_name = product_name
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let pci_name = pci_name.map(str::trim).filter(|value| !value.is_empty());
    let busy_percent = busy_text.and_then(parse_busy_percent);
    let vram_used = vram_used_text.and_then(parse_mem_info);
    let vram_total = vram_total_text.and_then(parse_mem_info);
    if driver.is_none()
        && pci_id.is_none()
        && product_name.is_none()
        && pci_name.is_none()
        && busy_percent.is_none()
        && vram_used.is_none()
        && vram_total.is_none()
    {
        return None;
    }
    let name = if let Some(product_name) = product_name {
        product_name.to_string()
    } else if let Some(pci_name) = pci_name {
        pci_name.to_string()
    } else {
        match (driver, pci_id) {
            (Some(driver), Some(pci_id)) => format!("{driver} ({pci_id})"),
            (Some(driver), None) => driver.to_string(),
            (None, Some(pci_id)) => format!("DRM GPU ({pci_id})"),
            (None, None) => format!("DRM GPU ({card})"),
        }
    };
    Some(GpuReading {
        name,
        driver: driver.unwrap_or("unknown").to_string(),
        busy_percent,
        vram_used,
        vram_total,
    })
}

fn is_card_name(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

/// Reads all DRM cards that expose at least one telemetry attribute.
///
/// Cards are returned best-first: cards with active telemetry (`gpu_busy_percent`,
/// `mem_info_vram_total`) or `device/boot_vga == "1"` rank ahead of idle cards,
/// so callers that pick the first card get the primary/active GPU.
pub fn read_drm_gpus(root: &Path) -> Vec<GpuReading> {
    read_drm_gpus_with_pci_ids(root, default_pci_ids_path().as_deref())
}

/// Reads DRM cards using an explicit `pci.ids` path (or `None` to skip lookup).
///
/// Kept separate from [`read_drm_gpus`] so tests never depend on the host
/// `/usr/share/hwdata/pci.ids` file.
pub fn read_drm_gpus_with_pci_ids(root: &Path, pci_ids_path: Option<&Path>) -> Vec<GpuReading> {
    let base = root.join("sys/class/drm");
    let Ok(entries) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut cards: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            is_card_name(&name).then(|| (name, entry.path()))
        })
        .collect();
    cards.sort_by(|left, right| left.0.cmp(&right.0));
    let pci_ids = pci_ids_path
        .and_then(|path| fs::read_to_string(path).ok())
        .map(|text| parse_pci_ids(&text))
        .unwrap_or_default();

    let mut ranked = Vec::new();
    for (card, path) in cards {
        let device = path.join("device");
        if !device.is_dir() {
            continue;
        }
        let uevent = fs::read_to_string(device.join("uevent")).ok();
        let (mut driver, mut pci_id) = uevent
            .as_deref()
            .map(parse_drm_uevent)
            .unwrap_or((None, None));
        if driver.is_none()
            && let Ok(link) = fs::read_link(device.join("driver"))
        {
            driver = link
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
        }
        if pci_id.is_none() {
            pci_id = match (
                trimmed_file(&device.join("vendor")),
                trimmed_file(&device.join("device")),
            ) {
                (Some(vendor), Some(device_id)) => pci_id_from_vendor_device(&vendor, &device_id),
                _ => None,
            };
        }
        let product_name = trimmed_file(&device.join("product_name"))
            .or_else(|| trimmed_file(&device.join("label")));
        let pci_name = pci_id.as_deref().and_then(|id| pci_ids.lookup(id));
        let busy = fs::read_to_string(device.join("gpu_busy_percent")).ok();
        let vram_used = fs::read_to_string(device.join("mem_info_vram_used")).ok();
        let vram_total = fs::read_to_string(device.join("mem_info_vram_total")).ok();
        let boot_vga = trimmed_file(&device.join("boot_vga")).is_some_and(|value| value == "1");
        if let Some(gpu) = make_gpu(
            &card,
            driver.as_deref(),
            pci_id.as_deref(),
            product_name.as_deref(),
            pci_name.as_deref(),
            busy.as_deref(),
            vram_used.as_deref(),
            vram_total.as_deref(),
        ) {
            let rank = gpu_rank(gpu.busy_percent, gpu.vram_total, boot_vga);
            ranked.push((rank, card, gpu));
        }
    }
    ranked.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    ranked.into_iter().map(|(_, _, gpu)| gpu).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(source: &str, label: &str, celsius: f64) -> Temperature {
        Temperature {
            source: source.to_string(),
            label: label.to_string(),
            celsius,
            kind: classify_temperature(source, label),
        }
    }

    #[test]
    fn hwmon_temp_input_parses_millidegrees_and_rejects_garbage() {
        assert_eq!(parse_temp_input("52500\n"), Some(52.5));
        assert_eq!(parse_temp_input("0"), Some(0.0));
        assert_eq!(parse_temp_input("-5000"), Some(-5.0));
        assert_eq!(parse_temp_input("not-a-number"), None);
        assert_eq!(parse_temp_input("9999999"), None);
        assert_eq!(parse_temp_input(""), None);
    }

    #[test]
    fn hwmon_temperatures_classify_cpu_and_gpu() {
        let package = make_temperature("coretemp", "Package id 0", "45000").unwrap();
        assert_eq!(package.celsius, 45.0);
        assert_eq!(package.kind, ThermalKind::Cpu);
        assert_eq!(package.label, "Package id 0");

        let edge = make_temperature("amdgpu", "edge", "56000").unwrap();
        assert_eq!(edge.kind, ThermalKind::Gpu);
        assert_eq!(edge.celsius, 56.0);

        let tctl = make_temperature("k10temp", "Tctl", "61000").unwrap();
        assert_eq!(tctl.kind, ThermalKind::Cpu);

        let nvme = make_temperature("nvme", "Composite", "38000").unwrap();
        assert_eq!(nvme.kind, ThermalKind::Other);

        // Missing label falls back to the chip name.
        let unlabeled = make_temperature("acpitz", "", "30000").unwrap();
        assert_eq!(unlabeled.label, "acpitz");
        assert_eq!(unlabeled.kind, ThermalKind::Cpu);
        assert!(make_temperature("coretemp", "Package id 0", "bogus").is_none());

        let readings = vec![
            temp("amdgpu", "edge", 56.0),
            temp("coretemp", "Package id 0", 45.0),
            temp("nvme", "Composite", 38.0),
        ];
        assert_eq!(cpu_temperature(&readings).map(|t| t.celsius), Some(45.0));
        assert_eq!(gpu_temperature(&readings).map(|t| t.celsius), Some(56.0));
    }

    #[test]
    fn hwmon_directory_reader_handles_multiple_chips_and_missing_files() {
        let root = std::env::temp_dir().join(format!("delima-sysmon-hwmon-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let hwmon = root.join("sys/class/hwmon");
        let core = hwmon.join("hwmon0");
        let gpu = hwmon.join("hwmon1");
        let broken = hwmon.join("hwmon2");
        fs::create_dir_all(&core).unwrap();
        fs::create_dir_all(&gpu).unwrap();
        fs::create_dir_all(&broken).unwrap();
        fs::write(core.join("name"), "coretemp\n").unwrap();
        fs::write(core.join("temp1_label"), "Package id 0\n").unwrap();
        fs::write(core.join("temp1_input"), "47000\n").unwrap();
        fs::write(core.join("temp10_input"), "not-a-number\n").unwrap();
        fs::write(gpu.join("name"), "amdgpu\n").unwrap();
        fs::write(gpu.join("temp1_label"), "edge\n").unwrap();
        fs::write(gpu.join("temp1_input"), "54000\n").unwrap();
        fs::write(broken.join("name"), "acpitz\n").unwrap();

        let readings = read_hwmon(&root);
        assert_eq!(readings.len(), 2);
        assert_eq!(readings[0].kind, ThermalKind::Cpu);
        assert_eq!(readings[0].celsius, 47.0);
        assert_eq!(readings[1].kind, ThermalKind::Gpu);
        assert_eq!(readings[1].celsius, 54.0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn drm_parsers_handle_uevent_and_attributes() {
        let (driver, pci) = parse_drm_uevent(
            "DRIVER=amdgpu\nPCI_CLASS=30000\nPCI_ID=1002:1638\nSUBSYS=1002:1638\n",
        );
        assert_eq!(driver.as_deref(), Some("amdgpu"));
        assert_eq!(pci.as_deref(), Some("1002:1638"));
        assert_eq!(parse_drm_uevent("garbage"), (None, None));
        assert_eq!(parse_busy_percent("37\n"), Some(37.0));
        assert_eq!(parse_busy_percent("-5"), Some(0.0));
        assert_eq!(parse_busy_percent("250"), Some(100.0));
        assert_eq!(parse_busy_percent("nope"), None);
        assert_eq!(parse_mem_info("4294967296\n"), Some(4_294_967_296));
        assert_eq!(parse_mem_info("nope"), None);
    }

    #[test]
    fn drm_directory_reader_finds_cards_and_skips_empty_connectors() {
        let root = std::env::temp_dir().join(format!("delima-sysmon-drm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let drm = root.join("sys/class/drm");
        let card0_device = drm.join("card0/device");
        let card1 = drm.join("card1");
        let connector = drm.join("card0-HDMI-A-1");
        fs::create_dir_all(&card0_device).unwrap();
        fs::create_dir_all(&card1).unwrap();
        fs::create_dir_all(&connector).unwrap();
        fs::write(
            card0_device.join("uevent"),
            "DRIVER=amdgpu\nPCI_ID=1002:1638\n",
        )
        .unwrap();
        fs::write(card0_device.join("gpu_busy_percent"), "42\n").unwrap();
        fs::write(card0_device.join("mem_info_vram_used"), "1073741824\n").unwrap();
        fs::write(card0_device.join("mem_info_vram_total"), "8589934592\n").unwrap();

        let gpus = read_drm_gpus_with_pci_ids(&root, None);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "amdgpu (1002:1638)");
        assert_eq!(gpus[0].driver, "amdgpu");
        assert_eq!(gpus[0].busy_percent, Some(42.0));
        assert_eq!(gpus[0].vram_used, Some(1_073_741_824));
        assert_eq!(gpus[0].vram_total, Some(8_589_934_592));

        // A machine with no DRM directory simply reports no GPUs.
        assert!(read_drm_gpus_with_pci_ids(Path::new("/definitely/not/here"), None).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pci_ids_parser_resolves_vendor_and_device_names() {
        let table = parse_pci_ids(
            "# comment\n\
             8086  Intel Corporation\n\
             \t0412  Xeon E3-1200 v3/4th Gen Core Processor Integrated Graphics Controller\n\
             \t\t17aa 220e  ThinkPad T440p\n\
             1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\
             \t1638  Cezanne\n\
             C 03  Display controller\n\
             \t00  VGA compatible controller\n",
        );
        assert_eq!(
            table.lookup("8086:0412").as_deref(),
            Some(
                "Intel Corporation Xeon E3-1200 v3/4th Gen Core Processor Integrated Graphics Controller"
            )
        );
        assert_eq!(
            table.lookup("1002:1638").as_deref(),
            Some("Advanced Micro Devices, Inc. [AMD/ATI] Cezanne")
        );
        assert_eq!(table.lookup("8086:ffff"), None);
        assert_eq!(table.lookup("not-an-id"), None);
    }

    #[test]
    fn drm_reader_falls_back_to_vendor_device_and_resolves_pci_ids() {
        let root =
            std::env::temp_dir().join(format!("delima-sysmon-drm-pciids-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let drm = root.join("sys/class/drm");
        let device = drm.join("card0/device");
        fs::create_dir_all(&device).unwrap();
        fs::write(device.join("uevent"), "DRIVER=i915\n").unwrap();
        fs::write(device.join("vendor"), "0x8086\n").unwrap();
        fs::write(device.join("device"), "0x0412\n").unwrap();
        let pci_ids = root.join("pci.ids");
        fs::write(
            &pci_ids,
            "8086  Intel Corporation\n\t0412  Xeon E3-1200 v3/4th Gen Core Processor Integrated Graphics Controller\n",
        )
        .unwrap();

        let gpus = read_drm_gpus_with_pci_ids(&root, Some(&pci_ids));
        assert_eq!(
            pci_id_from_vendor_device("0x8086", "0x0412").as_deref(),
            Some("8086:0412")
        );
        assert_eq!(gpus.len(), 1);
        assert_eq!(
            gpus[0].name,
            "Intel Corporation Xeon E3-1200 v3/4th Gen Core Processor Integrated Graphics Controller"
        );
        assert_eq!(gpus[0].driver, "i915");

        // Without a pci.ids table the driver and PCI ID remain the fallback.
        let fallback = read_drm_gpus_with_pci_ids(&root, None);
        assert_eq!(fallback[0].name, "i915 (8086:0412)");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn drm_reader_ranks_active_or_boot_gpu_first() {
        let root =
            std::env::temp_dir().join(format!("delima-sysmon-drm-rank-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let drm = root.join("sys/class/drm");

        // card0 looks like an idle, non-primary GPU even though it sorts first.
        let idle = drm.join("card0/device");
        fs::create_dir_all(&idle).unwrap();
        fs::write(idle.join("uevent"), "DRIVER=i915\nPCI_ID=8086:0412\n").unwrap();

        // card1 has active AMD telemetry.
        let active = drm.join("card1/device");
        fs::create_dir_all(&active).unwrap();
        fs::write(active.join("uevent"), "DRIVER=amdgpu\nPCI_ID=1002:1638\n").unwrap();
        fs::write(active.join("gpu_busy_percent"), "37\n").unwrap();
        fs::write(active.join("mem_info_vram_total"), "8589934592\n").unwrap();

        // card2 is only marked as the boot VGA device.
        let boot = drm.join("card2/device");
        fs::create_dir_all(&boot).unwrap();
        fs::write(boot.join("uevent"), "DRIVER=simpledrm\nPCI_ID=1234:5678\n").unwrap();
        fs::write(boot.join("boot_vga"), "1\n").unwrap();

        let gpus = read_drm_gpus_with_pci_ids(&root, None);
        assert_eq!(gpus.len(), 3);
        assert_eq!(gpus[0].driver, "amdgpu");
        assert_eq!(gpus[1].driver, "simpledrm");
        assert_eq!(gpus[2].driver, "i915");

        let _ = fs::remove_dir_all(&root);
    }
}
