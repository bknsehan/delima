//! Read-only Linux inventory. All filesystem probes accept a root for fixture tests.
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const LOGO: &str = "delima-logo";
pub const COMPONENTS: &[(&str, &str)] = &[
    ("Compositor", "delima-compositor"),
    ("Shell", "delima-shell"),
    ("Greeter", "delima-greeter"),
    ("Lock screen", "delima-lock"),
    ("UI toolkit", "Tupai · GTK4"),
    ("Secret service", "delima-keyring"),
    ("Desktop portal", "xdg-desktop-portal-delima"),
    (
        "Portal integration",
        "delima-gtk-unity / xdg-desktop-portal",
    ),
];

type Fields = BTreeMap<String, String>;

fn read(path: impl AsRef<Path>) -> Option<String> {
    let value = fs::read_to_string(path).ok()?.trim().to_owned();
    (!value.is_empty() && !value.contains('\0')).then_some(value)
}

fn numbered(root: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        if let Some(n) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.strip_prefix(prefix))
            .and_then(|s| s.parse::<u32>().ok())
        {
            entries.push((n, entry.path()));
        }
    }
    entries.sort_unstable();
    entries.into_iter().map(|(_, path)| path).collect()
}

fn unquote(s: &str) -> String {
    if let Some(value) = s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        return value.to_owned();
    }
    let quoted = s.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
    let mut chars = quoted.unwrap_or(s).chars().peekable();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c == '\\'
            && chars
                .peek()
                .is_some_and(|next| quoted.is_none() || matches!(next, '"' | '\\' | '$' | '`'))
        {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn release(root: &Path) -> Fields {
    read(root.join("etc/os-release"))
        .or_else(|| read(root.join("usr/lib/os-release")))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (key, value) = line.trim().split_once('=')?;
            let value = unquote(value.trim());
            (!key.starts_with('#') && !value.is_empty()).then(|| (key.trim().to_owned(), value))
        })
        .collect()
}

#[derive(Debug, PartialEq)]
pub enum Icon {
    File(PathBuf),
    Theme(String),
}

fn icons(root: &Path, os: &Fields) -> Vec<Icon> {
    let mut names = Vec::new();
    if let Some(name) = os.get("LOGO") {
        names.push(name.clone());
    }
    for key in ["ID", "ID_LIKE"] {
        for id in os.get(key).into_iter().flat_map(|v| v.split_whitespace()) {
            names.extend([
                id.to_owned(),
                format!("{id}-logo"),
                format!("distributor-logo-{id}"),
            ]);
            if id == "arch" {
                names.push("archlinux-logo".into());
            }
        }
    }
    names.push("distributor-logo".into());
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    let share = root.join("usr/share");
    for name in names {
        if name.contains('/') || !seen.insert(name.clone()) {
            continue;
        }
        for dir in [
            "icons",
            "icons/hicolor/scalable/apps",
            "icons/hicolor/scalable/places",
            "icons/hicolor/128x128/apps",
            "icons/hicolor/64x64/apps",
            "icons/hicolor/48x48/apps",
            "pixmaps",
        ] {
            for ext in ["svg", "png"] {
                let path = share.join(dir).join(format!("{name}.{ext}"));
                if path.is_file() {
                    result.push(Icon::File(path));
                }
            }
        }
        result.push(Icon::Theme(name));
    }
    result
}

pub struct System {
    pub os: Fields,
    pub icons: Vec<Icon>,
    pub kernel: Option<String>,
    pub arch: Option<String>,
    pub hostname: Option<String>,
    pub uptime: Option<u64>,
    pub init: Option<String>,
    pub desktop: Option<String>,
    pub session: Option<String>,
    pub device: String,
    pub board: String,
    pub cpu: Cpu,
    pub memory: Memory,
    pub graphics: Vec<Gpu>,
}

pub fn probe() -> System {
    let root = Path::new("/");
    let os = release(root);
    let uname = Command::new("uname")
        .args(["-r", "-m"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok());
    let mut parts = uname.as_deref().unwrap_or_default().split_whitespace();
    let kernel = read("/proc/sys/kernel/osrelease").or_else(|| parts.next().map(String::from));
    let arch = parts.next_back().map(String::from);
    let dmi = |keys: [&str; 2]| {
        keys.into_iter()
            .filter_map(|key| read(root.join("sys/devices/virtual/dmi/id").join(key)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let variable = |key: &str| env::var(key).ok().filter(|s| !s.is_empty());
    System {
        icons: icons(root, &os),
        os,
        kernel,
        arch,
        hostname: read("/etc/hostname").or_else(|| read("/proc/sys/kernel/hostname")),
        uptime: read("/proc/uptime")
            .and_then(|s| s.split_whitespace().next()?.split('.').next()?.parse().ok()),
        init: read("/proc/1/comm"),
        desktop: variable("XDG_CURRENT_DESKTOP"),
        session: variable("XDG_SESSION_TYPE")
            .or_else(|| variable("WAYLAND_DISPLAY").map(|_| "wayland".into())),
        device: dmi(["sys_vendor", "product_name"]),
        board: dmi(["board_vendor", "board_name"]),
        cpu: cpu(root),
        memory: memory(root),
        graphics: graphics(root),
    }
}

pub struct Cpu {
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub signature: [Option<String>; 3],
    pub packages: Option<usize>,
    pub cores: Option<usize>,
    pub threads: usize,
    pub clocks: [Option<f64>; 3],
    pub driver: Option<String>,
    pub governor: Option<String>,
    pub cache: Fields,
    pub flags: String,
}

fn cpu(root: &Path) -> Cpu {
    let info = read(root.join("proc/cpuinfo")).unwrap_or_default();
    let records: Vec<BTreeMap<_, _>> = info
        .split("\n\n")
        .map(|block| {
            block
                .lines()
                .filter_map(|line| line.split_once(':'))
                .map(|(k, v)| (k.trim(), v.trim()))
                .collect()
        })
        .collect();
    let field = |key: &str| {
        records
            .iter()
            .find_map(|r| r.get(key).copied())
            .map(String::from)
    };
    let mut packages = BTreeSet::new();
    let mut cores = BTreeSet::new();
    let mut threads = 0;
    let mut complete = true;
    let mut complete_packages = true;
    for record in records.iter().filter(|r| r.contains_key("processor")) {
        threads += 1;
        if let Some(package) = record.get("physical id") {
            packages.insert(package);
            if let Some(core) = record.get("core id") {
                cores.insert((package, core));
            } else {
                complete = false;
            }
        } else {
            complete_packages = false;
        }
    }
    let base = root.join("sys/devices/system/cpu");
    let mut cache = Fields::new();
    for index in numbered(&base.join("cpu0/cache"), "index") {
        if let (Some(level), Some(kind), Some(size)) = (
            read(index.join("level")),
            read(index.join("type")),
            read(index.join("size")),
        ) {
            let suffix = match kind.as_str() {
                "Data" => "d",
                "Instruction" => "i",
                _ => "",
            };
            cache.insert(format!("L{level}{suffix}"), size);
        }
    }
    // Keep current, policy limits and governor from the same logical CPU.
    let policy = numbered(&base, "cpu")
        .into_iter()
        .map(|p| p.join("cpufreq"))
        .find(|p| p.is_dir());
    let freq = |key: &str| read(policy.as_ref()?.join(key));
    let mhz = |key: &str| freq(key)?.parse::<u64>().ok().map(|v| v as f64 / 1000.);
    let flags = field("flags")
        .or_else(|| field("Features"))
        .unwrap_or_default();
    Cpu {
        model: field("model name")
            .or_else(|| field("Hardware"))
            .or_else(|| field("Processor")),
        vendor: field("vendor_id").or_else(|| field("CPU implementer")),
        signature: [field("cpu family"), field("model"), field("stepping")],
        packages: (complete_packages && threads > 0).then_some(packages.len()),
        cores: (complete_packages && complete && threads > 0).then_some(cores.len()),
        threads,
        clocks: [
            mhz("scaling_cur_freq")
                .or_else(|| mhz("cpuinfo_cur_freq"))
                .or_else(|| field("cpu MHz")?.parse().ok()),
            mhz("scaling_min_freq").or_else(|| mhz("cpuinfo_min_freq")),
            mhz("scaling_max_freq").or_else(|| mhz("cpuinfo_max_freq")),
        ],
        driver: freq("scaling_driver"),
        governor: freq("scaling_governor"),
        cache,
        flags: flags
            .split_whitespace()
            .filter(|s| {
                matches!(
                    *s,
                    "sse"
                        | "sse2"
                        | "ssse3"
                        | "sse4_1"
                        | "sse4_2"
                        | "avx"
                        | "avx2"
                        | "avx512f"
                        | "aes"
                        | "fma"
                        | "vmx"
                        | "svm"
                        | "neon"
                        | "asimd"
                        | "sve"
                        | "sha2"
                )
            })
            .collect::<Vec<_>>()
            .join("  "),
    }
}

pub struct Memory {
    pub total: Option<u64>,
    pub available: Option<u64>,
    pub swap: Option<u64>,
    pub swap_free: Option<u64>,
}

fn memory(root: &Path) -> Memory {
    let info = read(root.join("proc/meminfo")).unwrap_or_default();
    let bytes = |key: &str| {
        info.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name != key {
                return None;
            }
            value
                .trim()
                .strip_suffix("kB")?
                .trim()
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
    };
    Memory {
        total: bytes("MemTotal"),
        available: bytes("MemAvailable"),
        swap: bytes("SwapTotal"),
        swap_free: bytes("SwapFree"),
    }
}

pub struct Gpu {
    pub card: String,
    pub name: Option<String>,
    pub driver: Option<String>,
    pub pci: Option<String>,
    pub subsystem: Option<String>,
    pub revision: Option<String>,
    pub speed: Option<String>,
    pub width: Option<String>,
    pub vram: Option<u64>,
    pub used: Option<u64>,
    pub busy: Option<u8>,
    pub temperatures: Vec<(String, f64)>,
    primary: bool,
}

fn pci_name(db: &str, id: &str) -> Option<String> {
    let (vendor, device) = id.split_once(':')?;
    let mut manufacturer = None;
    for line in db.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            if manufacturer.is_some() {
                break;
            }
            if let Some((code, name)) = line.split_once(char::is_whitespace)
                && code.eq_ignore_ascii_case(vendor)
            {
                manufacturer = Some(name.trim());
            }
        } else if let Some(name) = manufacturer
            && !line.starts_with("\t\t")
            && let Some((code, model)) = line[1..].split_once(char::is_whitespace)
            && code.eq_ignore_ascii_case(device)
        {
            return Some(format!("{name} {}", model.trim()));
        }
    }
    manufacturer.map(|name| format!("{name} ({id})"))
}

fn temperatures(device: &Path) -> Vec<(String, f64)> {
    let mut readings = Vec::new();
    for dir in numbered(&device.join("hwmon"), "hwmon") {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let file = entry.file_name();
            let Some(sensor) = file.to_str().and_then(|v| v.strip_suffix("_input")) else {
                continue;
            };
            if sensor
                .strip_prefix("temp")
                .and_then(|s| s.parse::<u32>().ok())
                .is_none()
            {
                continue;
            }
            if let Some(value) = read(entry.path()).and_then(|v| v.parse::<i32>().ok()) {
                let name =
                    read(dir.join(format!("{sensor}_label"))).unwrap_or_else(|| sensor.to_owned());
                readings.push((name, f64::from(value) / 1000.));
            }
        }
    }
    readings.sort_by(|a, b| a.0.cmp(&b.0));
    readings
}

fn graphics(root: &Path) -> Vec<Gpu> {
    let mut db = None;
    let mut cards = Vec::new();
    for path in numbered(&root.join("sys/class/drm"), "card") {
        let device = path.join("device");
        let attr = |key: &str| read(device.join(key));
        let event = attr("uevent").unwrap_or_default();
        let prop = |key: &str| {
            event
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .map(String::from)
        };
        let pair = |a: &str, b: &str| {
            Some(format!(
                "{}:{}",
                attr(a)?.trim_start_matches("0x"),
                attr(b)?.trim_start_matches("0x")
            ))
        };
        let pci = pair("vendor", "device")
            .or_else(|| prop("PCI_ID="))
            .map(|s| s.to_ascii_uppercase());
        let name = pci.as_deref().and_then(|id| {
            let db = db.get_or_insert_with(|| {
                read(root.join("usr/share/hwdata/pci.ids"))
                    .or_else(|| read(root.join("usr/share/misc/pci.ids")))
                    .unwrap_or_default()
            });
            pci_name(db, id)
        });
        cards.push(Gpu {
            card: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            name,
            driver: prop("DRIVER="),
            pci,
            subsystem: pair("subsystem_vendor", "subsystem_device")
                .or_else(|| prop("PCI_SUBSYS_ID="))
                .map(|s| s.to_ascii_uppercase()),
            revision: attr("revision"),
            speed: attr("current_link_speed"),
            width: attr("current_link_width"),
            vram: attr("mem_info_vram_total").and_then(|s| s.parse().ok()),
            used: attr("mem_info_vram_used").and_then(|s| s.parse().ok()),
            busy: attr("gpu_busy_percent").and_then(|s| s.parse().ok()),
            temperatures: temperatures(&device),
            primary: attr("boot_vga").as_deref() == Some("1"),
        });
    }
    cards.sort_by_key(|gpu| !gpu.primary);
    cards
}

// Drain the pipe concurrently to avoid blocking on large reports.
fn output(program: &str, arg: &str) -> Option<String> {
    let mut child = Command::new(program)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (send, recv) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        if stdout.take(1024 * 1024).read_to_string(&mut text).is_ok() {
            let _ = send.send(text);
        }
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return recv.recv_timeout(Duration::from_millis(200)).ok();
            }
            Ok(Some(_)) => return None,
            Ok(None) if start.elapsed() < Duration::from_secs(3) => {
                thread::sleep(Duration::from_millis(30))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Session renderers need not correspond to the boot VGA adapter.
pub fn renderers() -> Vec<(&'static str, String)> {
    let mut result = Vec::new();
    if let Some(text) = output("glxinfo", "-B")
        && let Some(name) = text
            .lines()
            .find_map(|s| s.trim().strip_prefix("OpenGL renderer string:"))
    {
        result.push(("OpenGL", name.trim().to_owned()));
    }
    if let Some(text) = output("vulkaninfo", "--summary") {
        for (key, name) in text.lines().filter_map(|s| s.split_once('=')) {
            if key.trim() == "deviceName" {
                result.push(("Vulkan", name.trim().to_owned()));
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = env::temp_dir().join(format!(
                "delima-about-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn put(&self, file: &str, value: &str) {
            let path = self.0.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn release_precedence_and_logo_order() {
        let f = Fixture::new();
        f.put("usr/lib/os-release", "NAME=Fallback");
        assert_eq!(release(&f.0)["NAME"], "Fallback");
        f.put(
            "etc/os-release",
            r#"# ignored
NAME='Example Linux'
PRETTY_NAME="Example \"OS\" = 5"
ID=example
ID_LIKE="base arch"
VERSION_ID="5"
BUILD_ID=rolling
LOGO=custom"#,
        );
        f.put("usr/share/icons/custom.svg", "");
        f.put("usr/share/icons/hicolor/scalable/apps/example.svg", "");
        f.put("usr/share/pixmaps/base.png", "");
        let os = release(&f.0);
        assert_eq!(os["NAME"], "Example Linux");
        assert_eq!(os["PRETTY_NAME"], "Example \"OS\" = 5");
        assert_eq!(os["VERSION_ID"], "5");
        assert_eq!(os["BUILD_ID"], "rolling");
        let options = icons(&f.0, &os);
        assert_eq!(
            options[0],
            Icon::File(f.0.join("usr/share/icons/custom.svg"))
        );
        assert_eq!(
            options[2],
            Icon::File(f.0.join("usr/share/icons/hicolor/scalable/apps/example.svg"))
        );
        assert!(options.contains(&Icon::File(f.0.join("usr/share/pixmaps/base.png"))));
        assert!(options.contains(&Icon::Theme("archlinux-logo".into())));
        assert_eq!(
            options.last(),
            Some(&Icon::Theme("distributor-logo".into()))
        );
    }

    #[test]
    fn cpu_counts_socket_local_cores_and_reads_policy() {
        let f = Fixture::new();
        f.put("proc/cpuinfo","processor: 0\nvendor_id: GenuineIntel\nmodel name: Test CPU\ncpu MHz: 500.25\ncpu family: 6\nmodel: 42\nstepping: 2\nphysical id: 0\ncore id: 0\nflags: avx2 other vmx\n\nprocessor: 1\nphysical id: 0\ncore id: 0\n\nprocessor: 2\nphysical id: 1\ncore id: 0");
        assert_eq!(cpu(&f.0).clocks[0], Some(500.25));
        for (file, value) in [
            ("scaling_cur_freq", "2350500"),
            ("scaling_min_freq", "800000"),
            ("cpuinfo_max_freq", "4000000"),
            ("scaling_governor", "powersave"),
            ("scaling_driver", "test"),
        ] {
            f.put(
                &format!("sys/devices/system/cpu/cpu1/cpufreq/{file}"),
                value,
            );
        }
        for (i, kind) in ["Data", "Instruction"].iter().enumerate() {
            for (file, value) in [("level", "1"), ("type", *kind), ("size", "32K")] {
                f.put(
                    &format!("sys/devices/system/cpu/cpu0/cache/index{i}/{file}"),
                    value,
                );
            }
        }
        let c = cpu(&f.0);
        assert_eq!((c.packages, c.cores, c.threads), (Some(2), Some(2), 3));
        assert_eq!(c.clocks, [Some(2350.5), Some(800.), Some(4000.)]);
        assert_eq!(c.flags, "avx2  vmx");
        assert_eq!(c.signature.map(Option::unwrap), ["6", "42", "2"]);
        assert_eq!(c.cache["L1d"], "32K");
        assert_eq!(c.cache["L1i"], "32K");
        assert_eq!(c.governor.as_deref(), Some("powersave"));
    }

    #[test]
    fn missing_topology_and_malformed_memory_are_unknown() {
        let f = Fixture::new();
        f.put("proc/cpuinfo", "processor: 0\nFeatures: aes neon");
        assert_eq!(cpu(&f.0).cores, None);
        f.put(
            "proc/meminfo",
            "MemTotal:  4096 kB\nMemAvailable: 1024 kB\nSwapTotal: 128 kB\nSwapFree: 0 kB",
        );
        let m = memory(&f.0);
        assert_eq!(
            (m.total, m.available, m.swap, m.swap_free),
            (Some(4194304), Some(1048576), Some(131072), Some(0))
        );
        f.put(
            "proc/meminfo",
            "MemTotal: 18446744073709551615 kB\nSwapTotal: bad kB",
        );
        assert_eq!(memory(&f.0).total, None);
        assert_eq!(memory(&f.0).swap, None);
    }

    #[test]
    fn drm_excludes_connectors_and_resolves_only_matching_pci_devices() {
        let f = Fixture::new();
        f.put("sys/class/drm/card0-HDMI-A-1/status", "connected");
        f.put(
            "sys/class/drm/card0/device/uevent",
            "DRIVER=i915\nPCI_ID=8086:FFFF",
        );
        f.put("usr/share/misc/pci.ids","1234  Unrelated\n\tabcd  Wrong\n1002  Vendor\n\t0000  Other\n\t\tabcd 0000  Subsystem\n\tabcd  Test GPU\n");
        for (file, value) in [
            ("boot_vga", "1"),
            ("vendor", "0x1002"),
            ("device", "0xabcd"),
            ("subsystem_vendor", "0x0001"),
            ("subsystem_device", "0x00ff"),
            ("revision", "0xc0"),
            ("uevent", "DRIVER=amdgpu"),
            ("current_link_speed", "16 GT/s PCIe"),
            ("current_link_width", "8"),
            ("gpu_busy_percent", "21"),
            ("mem_info_vram_total", "8192"),
            ("mem_info_vram_used", "1024"),
            ("hwmon/hwmon2/temp1_input", "43250"),
            ("hwmon/hwmon2/temp1_label", "edge"),
            ("hwmon/hwmon2/temp2_input", "invalid"),
        ] {
            f.put(&format!("sys/class/drm/card2/device/{file}"), value);
        }
        let g = graphics(&f.0);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].name.as_deref(), Some("Vendor Test GPU"));
        assert_eq!(g[0].subsystem.as_deref(), Some("0001:00FF"));
        assert_eq!(g[0].driver.as_deref(), Some("amdgpu"));
        assert_eq!(g[0].width.as_deref(), Some("8"));
        assert_eq!(
            (g[0].vram, g[0].used, g[0].busy),
            (Some(8192), Some(1024), Some(21))
        );
        assert_eq!(g[0].temperatures, vec![("edge".into(), 43.25)]);
        assert_eq!(g[1].pci.as_deref(), Some("8086:FFFF"));
        assert!(g[1].name.is_none());
        assert!(g[1].temperatures.is_empty());
    }
}
