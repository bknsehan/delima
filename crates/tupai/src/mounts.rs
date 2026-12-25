//! Mount points and filesystem usage for the sidebar's device list.
//!
//! `/proc/mounts` is parsed purely so the filtering rules (which mounts deserve
//! a sidebar row) are testable; usage comes from `statvfs` via `gio`, which has
//! no safe `std` equivalent.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::file_dialog::lexical_normalize as normalize;
use gtk::gio::prelude::FileExt;
use gtk::glib::object::Cast;

/// Filesystem types worth showing as a device.
const REAL_FILESYSTEMS: [&str; 20] = [
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "zfs", "vfat", "exfat", "ntfs", "ntfs3",
    "msdos", "fuseblk", "hfsplus", "bcachefs", "iso9660", "udf", "cifs", "nfs", "nfs4",
];

/// Pseudo filesystems that never deserve a sidebar row.
const PSEUDO_FILESYSTEMS: [&str; 12] = [
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "tmpfs",
    "ramfs",
    "overlay",
    "squashfs",
    "autofs",
    "securityfs",
];

/// Virtual/portal filesystems that never represent real storage.
///
/// `fuse.portal` backs the xdg document portal and `fuse.gvfsd-fuse` the GVFS
/// mount tree; both live under `/run/user/<uid>` and would otherwise show up as
/// devices with no meaningful capacity.
const VIRTUAL_FILESYSTEMS: [&str; 4] = ["fuse.portal", "fuse.gvfsd-fuse", "portal", "fusectl"];

/// Paths that only ever hold runtime plumbing, never user storage.
const RUNTIME_PREFIXES: [&str; 4] = ["/run/user", "/dev", "/sys/fs", "/run/media/.portal"];

/// A mounted filesystem shown in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    /// Kernel device name, e.g. `/dev/nvme0n1p2`.
    pub device: String,
    /// Mount point, e.g. `/home`.
    pub mount_point: PathBuf,
    /// Filesystem type.
    pub filesystem: String,
    /// Human label for the row.
    pub label: String,
}

/// Returns the mount whose mount point is exactly `path`, if any.
///
/// Properties uses this to tell a *drive* from an ordinary folder: a drive
/// shows volume capacity immediately instead of crawling hundreds of gigabytes.
/// The comparison is lexical, so it must be given an absolute, normalized path.
pub fn mount_at<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts.iter().find(|mount| mount.mount_point == path)
}

/// Whether `path` is the root of a mounted filesystem.
pub fn is_mount_root(mounts: &[Mount], path: &Path) -> bool {
    mount_at(mounts, path).is_some()
}

/// Usage of the filesystem backing a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub total: u64,
    pub free: u64,
}

impl Usage {
    /// Bytes in use.
    pub fn used(self) -> u64 {
        self.total.saturating_sub(self.free)
    }

    /// Used fraction in `0.0..=1.0`, or 0 for an empty/unknown filesystem.
    pub fn fraction(self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.used() as f64 / self.total as f64
        }
    }
}

/// Undoes the octal escapes `/proc/mounts` uses for spaces and tabs.
///
/// The kernel writes `\040` for a space, `\011` for a tab, `\012` for a newline
/// and `\134` for a backslash. Any other escape is left untouched.
pub fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = String::with_capacity(field.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..=index + 3]
                .iter()
                .all(|byte| (b'0'..=b'7').contains(byte))
        {
            // Only ASCII octal digits reach here, so slicing is UTF-8 safe.
            let digits = &field[index + 1..index + 4];
            if let Ok(code) = u8::from_str_radix(digits, 8)
                && let Some(character) = char::from_u32(u32::from(code))
            {
                out.push(character);
                index += 4;
                continue;
            }
        }
        // Push the byte's character; the escape sequences we handle are ASCII.
        let character = field[index..].chars().next().unwrap_or('\u{fffd}');
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// Whether `path` is a network mount below the per-user GVFS mount tree.
///
/// The GVFS root itself (`/run/user/<uid>/gvfs`) is plumbing and stays hidden,
/// but mounts below it (`/run/user/<uid>/gvfs/smb-share:…`) are real network
/// shares the user expects to see in Devices.
fn is_gvfs_child(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let Some(rest) = text.strip_prefix("/run/user/") else {
        return false;
    };
    let Some((uid, tail)) = rest.split_once('/') else {
        return false;
    };
    if uid.is_empty() {
        return false;
    }
    let Some(tail) = tail.strip_prefix("gvfs/") else {
        return false;
    };
    !tail.is_empty()
}

/// Whether a mount should be listed for the user.
pub fn is_user_visible(filesystem: &str, mount_point: &Path) -> bool {
    if PSEUDO_FILESYSTEMS.contains(&filesystem) {
        return false;
    }
    let gvfs_child = is_gvfs_child(mount_point);
    // Portal, GVFS and kernel-runtime filesystems are plumbing, not storage the
    // user browses: `/run/user/1000/doc` (fuse.portal) and
    // `/run/user/1000/gvfs` (fuse.gvfsd-fuse) otherwise appear as fake devices
    // with no meaningful size. GVFS network shares mounted *below* that root
    // are real storage and pass through.
    if VIRTUAL_FILESYSTEMS.contains(&filesystem)
        && !(gvfs_child && filesystem.eq_ignore_ascii_case("fuse.gvfsd-fuse"))
    {
        return false;
    }
    let text = mount_point.to_string_lossy();
    if !gvfs_child
        && RUNTIME_PREFIXES
            .iter()
            .any(|prefix| text == *prefix || text.starts_with(&format!("{prefix}/")))
    {
        return false;
    }
    // Snaps, flatpaks, container binds and Waydroid images live under these
    // and would flood the list with hundreds of identical rows (or fake drives
    // such as Waydroid's `rootfs` and `vendor` ext4 images).
    let hidden_prefixes = [
        "/snap",
        "/var/lib/docker",
        "/var/lib/containers",
        "/var/lib/waydroid",
        "/var/lib/lxc",
        "/var/lib/lxd",
        "/var/lib/flatpak",
        "/proc",
        "/sys",
    ];
    if hidden_prefixes
        .iter()
        .any(|prefix| text == *prefix || text.starts_with(&format!("{prefix}/")))
    {
        return false;
    }
    // Anything under the user's own home is already reachable via Places.
    if text.starts_with("/boot/efi") {
        return true;
    }
    REAL_FILESYSTEMS.contains(&filesystem) || filesystem.starts_with("fuse.") || gvfs_child
}

/// User-chosen display names for mount points.
///
/// These are purely cosmetic aliases kept in `devices.conf`; the OS partition
/// label is never touched. Keys are mount points so an alias survives a rename
/// of the underlying device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceAliases {
    names: BTreeMap<PathBuf, String>,
}

impl DeviceAliases {
    /// Parses `devices.conf` content.
    ///
    /// The format is one `mount-point<TAB>display name` pair per line. Blank
    /// lines and lines starting with `#` are ignored, and a malformed line is
    /// skipped rather than failing the whole file.
    pub fn parse(content: &str) -> Self {
        let mut names = BTreeMap::new();
        for line in content.lines() {
            let line = line.trim_end_matches('\r');
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let Some((path, name)) = line.split_once('\t') else {
                continue;
            };
            let path = path.trim();
            let name = name.trim();
            if path.is_empty() || name.is_empty() {
                continue;
            }
            names.insert(PathBuf::from(path), name.to_string());
        }
        Self { names }
    }

    /// Renders the aliases back to `devices.conf` form.
    pub fn render(&self) -> String {
        let mut out = String::from("# Device display names, written by File Manager.\n");
        for (path, name) in &self.names {
            out.push_str(&path.to_string_lossy());
            out.push('\t');
            out.push_str(name);
            out.push('\n');
        }
        out
    }

    /// The alias for `mount_point`, if one is set.
    #[must_use]
    pub fn get(&self, mount_point: &Path) -> Option<&str> {
        self.names.get(mount_point).map(String::as_str)
    }

    /// Sets an alias; an empty or whitespace-only name clears it.
    pub fn set(&mut self, mount_point: &Path, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            self.names.remove(mount_point);
        } else {
            self.names
                .insert(mount_point.to_path_buf(), name.to_string());
        }
    }

    /// Removes any alias for `mount_point`.
    pub fn clear(&mut self, mount_point: &Path) {
        self.names.remove(mount_point);
    }

    /// Whether any alias is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The name to show for `mount`: the alias when set, else the label the
    /// mount reports.
    #[must_use]
    pub fn display_label<'a>(&'a self, mount: &'a Mount) -> &'a str {
        self.get(&mount.mount_point).unwrap_or(&mount.label)
    }
}

/// Validates a device **display** alias.
///
/// An alias is cosmetic: it may contain spaces and punctuation, and never
/// changes the mount path or the on-disk volume label. Empty and
/// control-character names are rejected so the sidebar always has a legible
/// row.
pub fn validate_alias_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a display name.".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("The display name cannot contain control characters.".to_string());
    }
    if name.chars().count() > 120 {
        return Err("Keep the display name under 120 characters.".to_string());
    }
    Ok(name)
}

/// Loads the alias file from `$XDG_CONFIG_HOME/delima/devices.conf`.
#[must_use]
pub fn aliases_path(config_home: &Path) -> PathBuf {
    config_home.join("delima").join("devices.conf")
}

/// Reads the alias file, returning an empty set when it is absent or unreadable.
#[must_use]
pub fn load_aliases(config_home: &Path) -> DeviceAliases {
    std::fs::read_to_string(aliases_path(config_home))
        .map(|text| DeviceAliases::parse(&text))
        .unwrap_or_default()
}

/// Writes the alias file atomically.
pub fn save_aliases(config_home: &Path, aliases: &DeviceAliases) -> std::io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let path = aliases_path(config_home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Write a unique sibling then rename, so a crash or concurrent save can
    // never observe a truncated or half-merged config.
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "devices.conf".to_string());
    let temporary = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(aliases.render().as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, &path)
}

/// Parses `/proc/mounts` content into the sidebar's device list.
///
/// Duplicate mount points are collapsed (bind mounts) and the result is ordered
/// by mount point so the list is stable across reloads.
pub fn parse_mounts(contents: &str) -> Vec<Mount> {
    let mut seen = BTreeSet::new();
    let mut mounts = Vec::new();
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        let (Some(device), Some(mount_point), Some(filesystem)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let mount_point = PathBuf::from(unescape_mount_field(mount_point));
        if !is_user_visible(filesystem, &mount_point) {
            continue;
        }
        if !seen.insert(mount_point.clone()) {
            continue;
        }
        mounts.push(Mount {
            device: unescape_mount_field(device),
            label: mount_label(&mount_point),
            mount_point,
            filesystem: filesystem.to_string(),
        });
    }
    mounts.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    mounts
}

/// A short label for a mount point: `/` becomes "Filesystem".
pub fn mount_label(mount_point: &Path) -> String {
    if mount_point == Path::new("/") {
        return "Filesystem".to_string();
    }
    mount_point
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| mount_point.display().to_string())
}

/// Broad category of a sidebar device, used for its icon and tooltip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    /// Internal disk or partition.
    Internal,
    /// USB stick, SD card, floppy or other removable media.
    Removable,
    /// Optical disc (CD/DVD/Blu-ray).
    Optical,
    /// Network share (GVFS/SSHFS/SMB/NFS).
    Network,
}

impl DeviceKind {
    /// Human label for the Removable/Internal distinction.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Internal => "Internal",
            Self::Removable => "Removable",
            Self::Optical => "Optical",
            Self::Network => "Network",
        }
    }

    /// Whether media can be physically removed (removable or optical).
    #[must_use]
    pub fn is_removable(self) -> bool {
        matches!(self, Self::Removable | Self::Optical)
    }
}

/// GIO's knowledge of the drive behind a volume, when available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveKind {
    Internal,
    Removable,
}

/// One sidebar device: a mounted filesystem or an unmounted removable volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Mount metadata; `mount_point` is empty for an unmounted volume.
    pub mount: Mount,
    pub kind: DeviceKind,
    pub mounted: bool,
    pub usage: Option<Usage>,
    pub can_mount: bool,
    pub can_unmount: bool,
    pub can_eject: bool,
}

/// Pure description of a GIO volume or mount, fed into [`merge_devices`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeEntry {
    pub name: String,
    /// Device path or a stable volume key supplied by GIO.
    pub device: String,
    /// Mount point when mounted; `None` for an unmounted volume.
    pub mount_point: Option<PathBuf>,
    pub filesystem: String,
    pub drive: Option<DriveKind>,
    pub optical: bool,
    pub can_mount: bool,
    pub can_unmount: bool,
    pub can_eject: bool,
}

/// Whether `/boot` or `/boot/efi` should be hidden in the Devices section.
///
/// They are system partitions, not user storage, unless the user explicitly
/// gave one a display alias.
#[must_use]
pub fn is_hidden_boot(mount_point: &Path, aliases: &DeviceAliases) -> bool {
    let path = normalize(mount_point);
    (path == Path::new("/boot") || path == Path::new("/boot/efi"))
        && aliases.get(&path).is_none()
}

/// Classifies a device for its icon and Removable/Internal distinction.
#[must_use]
pub fn classify_device(
    filesystem: &str,
    mount_point: &Path,
    drive: Option<DriveKind>,
    optical: bool,
) -> DeviceKind {
    let fs = filesystem.to_ascii_lowercase();
    let point = mount_point.to_string_lossy();
    if optical || matches!(fs.as_str(), "iso9660" | "udf") {
        return DeviceKind::Optical;
    }
    if matches!(
        fs.as_str(),
        "fuse.sshfs" | "fuse.smb" | "fuse.rclone" | "cifs" | "smb3" | "nfs" | "nfs4"
    ) || point.contains("/gvfs/")
    {
        return DeviceKind::Network;
    }
    match drive {
        Some(DriveKind::Removable) => DeviceKind::Removable,
        Some(DriveKind::Internal) => DeviceKind::Internal,
        None => {
            if matches!(
                fs.as_str(),
                "vfat" | "exfat" | "ntfs" | "ntfs3" | "msdos" | "fuseblk"
            ) {
                DeviceKind::Removable
            } else {
                DeviceKind::Internal
            }
        }
    }
}

/// Merges `/proc/mounts` entries with GIO volumes/mounts and applies the
/// sidebar's dedupe and visibility rules.
///
/// Rules:
/// - `/boot` and `/boot/efi` are hidden unless `aliases` names them.
/// - A GIO volume already represented by a `/proc/mounts` entry (same mount
///   point or device path) enriches that entry instead of duplicating it.
/// - A mounted GIO volume missing from `/proc/mounts` (e.g. GVFS, udisks,
///   optical media) is added when user-visible.
/// - An unmounted removable/optical volume is added with `mounted = false`.
/// - Duplicate mount points and device paths are collapsed.
#[must_use]
pub fn merge_devices(
    proc_mounts: Vec<Mount>,
    volumes: &[VolumeEntry],
    aliases: &DeviceAliases,
) -> Vec<Device> {
    let mut devices: Vec<Device> = Vec::new();
    let mut seen_mounts: BTreeSet<PathBuf> = BTreeSet::new();
    let mut seen_devices: BTreeSet<String> = BTreeSet::new();
    let mut matched = vec![false; volumes.len()];

    for mount in proc_mounts {
        let point = normalize(&mount.mount_point);
        if is_hidden_boot(&point, aliases) {
            continue;
        }
        if !seen_mounts.insert(point.clone()) {
            continue;
        }
        if !mount.device.is_empty() && seen_devices.contains(&mount.device) {
            continue;
        }
        let match_index = volumes.iter().enumerate().find_map(|(index, volume)| {
            if matched[index] {
                return None;
            }
            let same_point = volume
                .mount_point
                .as_ref()
                .is_some_and(|candidate| normalize(candidate) == point);
            let same_device = !volume.device.is_empty() && volume.device == mount.device;
            (same_point || same_device).then_some(index)
        });
        let volume = match_index.map(|index| {
            matched[index] = true;
            &volumes[index]
        });
        let drive = volume.and_then(|entry| entry.drive);
        let optical = volume.is_some_and(|entry| entry.optical);
        let kind = classify_device(&mount.filesystem, &point, drive, optical);
        if !mount.device.is_empty() {
            seen_devices.insert(mount.device.clone());
        }
        seen_devices.insert(format!("mount:{}", point.display()));
        let mut mount = mount;
        mount.mount_point = point;
        devices.push(Device {
            mount,
            kind,
            mounted: true,
            usage: None,
            can_mount: false,
            can_unmount: volume.is_some_and(|entry| entry.can_unmount),
            can_eject: volume.is_some_and(|entry| entry.can_eject),
        });
    }

    let mut unmounted: Vec<Device> = Vec::new();
    for (index, entry) in volumes.iter().enumerate() {
        if matched[index] {
            continue;
        }
        if !entry.device.is_empty() && seen_devices.contains(&entry.device) {
            continue;
        }
        if let Some(point) = &entry.mount_point {
            let point = normalize(point);
            if is_hidden_boot(&point, aliases)
                || seen_mounts.contains(&point)
                || is_hidden_mount_point(&point)
            {
                continue;
            }
            let filesystem = if entry.filesystem.is_empty() {
                "auto".to_string()
            } else {
                entry.filesystem.clone()
            };
            if filesystem != "auto" && !is_user_visible(&filesystem, &point) {
                continue;
            }
            seen_mounts.insert(point.clone());
            if !entry.device.is_empty() {
                seen_devices.insert(entry.device.clone());
            }
            seen_devices.insert(format!("mount:{}", point.display()));
            let label = if point == Path::new("/") {
                "Filesystem".to_string()
            } else if entry.name.trim().is_empty() {
                mount_label(&point)
            } else {
                entry.name.clone()
            };
            let kind = classify_device(&filesystem, &point, entry.drive, entry.optical);
            devices.push(Device {
                mount: Mount {
                    device: if entry.device.is_empty() {
                        point.display().to_string()
                    } else {
                        entry.device.clone()
                    },
                    mount_point: point,
                    filesystem,
                    label,
                },
                kind,
                mounted: true,
                usage: None,
                can_mount: false,
                can_unmount: entry.can_unmount,
                can_eject: entry.can_eject,
            });
        } else if entry.drive == Some(DriveKind::Removable) || entry.optical {
            let device_key = if entry.device.is_empty() {
                format!("volume:{}", entry.name)
            } else {
                entry.device.clone()
            };
            if !seen_devices.insert(device_key.clone()) {
                continue;
            }
            let label = if entry.name.trim().is_empty() {
                mount_label(Path::new(&device_key))
            } else {
                entry.name.clone()
            };
            let kind = classify_device(&entry.filesystem, Path::new(""), entry.drive, entry.optical);
            unmounted.push(Device {
                mount: Mount {
                    device: device_key,
                    mount_point: PathBuf::new(),
                    filesystem: entry.filesystem.clone(),
                    label,
                },
                kind,
                mounted: false,
                usage: None,
                can_mount: true,
                can_unmount: false,
                can_eject: entry.can_eject,
            });
        }
    }

    devices.sort_by(|a, b| a.mount.mount_point.cmp(&b.mount.mount_point));
    unmounted.sort_by(|a, b| {
        a.mount
            .label
            .to_ascii_lowercase()
            .cmp(&b.mount.label.to_ascii_lowercase())
            .then_with(|| a.mount.device.cmp(&b.mount.device))
    });
    devices.extend(unmounted);
    devices
}

/// Paths that never represent user storage when a GIO-only mount lists them.
fn is_hidden_mount_point(mount_point: &Path) -> bool {
    let text = mount_point.to_string_lossy();
    let hidden = [
        "/proc",
        "/sys",
        "/dev",
        "/snap",
        "/var/lib/docker",
        "/var/lib/containers",
        "/var/lib/waydroid",
        "/var/lib/lxc",
        "/var/lib/lxd",
        "/var/lib/flatpak",
    ];
    hidden
        .iter()
        .any(|prefix| text == *prefix || text.starts_with(&format!("{prefix}/")))
}

/// Stable key for a GIO volume, matching `/proc/mounts` device names when the
/// volume exposes `unix-device`.
#[must_use]
pub fn volume_device_key(volume: &gtk::gio::Volume) -> String {
    use gtk::gio::prelude::*;
    if let Some(device) = volume.identifier("unix-device") {
        return device.to_string();
    }
    if let Some(uuid) = volume.uuid() {
        return format!("uuid:{uuid}");
    }
    format!("volume:{}", volume.name())
}

/// Mount point of a GIO volume, if mounted or carrying an activation root.
#[must_use]
pub fn volume_mount_point(volume: &gtk::gio::Volume) -> Option<PathBuf> {
    use gtk::gio::prelude::*;
    let mount = volume.get_mount();
    let root = mount
        .as_ref()
        .map(gtk::gio::Mount::root)
        .or_else(|| volume.activation_root());
    root.and_then(|file| file.path())
        .map(|path| normalize(&path))
}

fn icon_search_text(icon: &gtk::gio::Icon) -> String {
    let mut text = String::new();
    if let Some(themed) = icon.downcast_ref::<gtk::gio::ThemedIcon>() {
        for name in themed.names() {
            text.push(' ');
            text.push_str(&name.to_ascii_lowercase());
        }
    }
    text
}

fn filesystem_for_mount_point(path: &Path) -> String {
    if path.to_string_lossy().contains("/gvfs/") {
        return "fuse.gvfsd-fuse".to_string();
    }
    use gtk::gio::prelude::*;
    let file = gtk::gio::File::for_path(path);
    file.query_filesystem_info("filesystem::type", gtk::gio::Cancellable::NONE)
        .ok()
        .and_then(|info| info.attribute_string("filesystem::type"))
        .map(|value| value.to_string())
        .unwrap_or_default()
}

/// Enumerates GIO volumes, drives and mounts into the pure merge description.
fn collect_volume_entries(monitor: &gtk::gio::VolumeMonitor) -> Vec<VolumeEntry> {
    use gtk::gio::prelude::*;
    let mut entries = Vec::new();
    for volume in monitor.volumes() {
        let gmount = volume.get_mount();
        let mount_point = volume_mount_point(&volume);
        let drive = volume.drive().map(|drive| {
            if drive.is_removable() || drive.is_media_removable() {
                DriveKind::Removable
            } else {
                DriveKind::Internal
            }
        });
        let icon_text = format!(
            "{} {}",
            icon_search_text(&volume.symbolic_icon()),
            icon_search_text(&volume.icon())
        );
        let optical = icon_text.contains("optical")
            || icon_text.contains("cdrom")
            || icon_text.contains("dvd");
        let filesystem = mount_point
            .as_ref()
            .map(|point| filesystem_for_mount_point(point))
            .unwrap_or_default();
        let can_unmount = gmount.as_ref().is_some_and(|mount| mount.can_unmount());
        let can_eject = gmount.as_ref().is_some_and(|mount| mount.can_eject())
            || volume.can_eject();
        entries.push(VolumeEntry {
            name: volume.name().to_string(),
            device: volume_device_key(&volume),
            mount_point,
            filesystem,
            drive,
            optical,
            can_mount: gmount.is_none() || volume.can_mount(),
            can_unmount,
            can_eject,
        });
    }
    for gmount in monitor.mounts() {
        let Some(point) = gmount.root().path().map(|path| normalize(&path)) else {
            continue;
        };
        if entries
            .iter()
            .any(|entry| entry.mount_point.as_deref() == Some(point.as_path()))
        {
            continue;
        }
        let icon_text = format!(
            "{} {}",
            icon_search_text(&gmount.symbolic_icon()),
            icon_search_text(&gmount.icon())
        );
        let optical = icon_text.contains("optical")
            || icon_text.contains("cdrom")
            || icon_text.contains("dvd");
        entries.push(VolumeEntry {
            name: gmount.name().to_string(),
            device: gmount
                .volume()
                .map(|volume| volume_device_key(&volume))
                .unwrap_or_default(),
            mount_point: Some(point.clone()),
            filesystem: filesystem_for_mount_point(&point),
            drive: None,
            optical,
            can_mount: false,
            can_unmount: gmount.can_unmount(),
            can_eject: gmount.can_eject(),
        });
    }
    entries
}

/// The symbolic icon for a device, honouring its Removable/Internal/Optical/
/// Network classification.
pub fn device_icon_for(kind: DeviceKind, filesystem: &str) -> &'static str {
    match kind {
        DeviceKind::Internal => "drive-harddisk-symbolic",
        DeviceKind::Optical => "media-optical-symbolic",
        DeviceKind::Network => "folder-remote-symbolic",
        DeviceKind::Removable => match filesystem {
            "iso9660" | "udf" => "media-optical-symbolic",
            "vfat" | "exfat" | "ntfs" | "ntfs3" | "msdos" | "fuseblk" => {
                "drive-harddisk-usb-symbolic"
            }
            _ => "drive-removable-media-symbolic",
        },
    }
}

/// Reads live devices: `/proc/mounts` merged with GIO volumes/mounts, with
/// usage queried for mounted entries.
#[must_use]
pub fn read_devices(aliases: &DeviceAliases) -> Vec<Device> {
    let mut devices = list_devices(aliases);
    for device in &mut devices {
        if device.mounted && !device.mount.mount_point.as_os_str().is_empty() {
            device.usage = usage_for(&device.mount.mount_point);
        }
    }
    devices
}

/// The picker needs the same devices as Files, without querying free space.
pub(crate) fn list_devices(aliases: &DeviceAliases) -> Vec<Device> {
    let contents = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let monitor = gtk::gio::VolumeMonitor::get();
    merge_devices(
        parse_mounts(&contents),
        &collect_volume_entries(&monitor),
        aliases,
    )
}

/// Finds the GIO volume backing a sidebar row (mounted or not).
#[must_use]
pub fn find_volume_for(device: &Mount) -> Option<gtk::gio::Volume> {
    use gtk::gio::prelude::*;
    let monitor = gtk::gio::VolumeMonitor::get();
    monitor.volumes().into_iter().find(|volume| {
        if !device.device.is_empty() && volume_device_key(volume) == device.device {
            return true;
        }
        if !device.mount_point.as_os_str().is_empty()
            && let Some(point) = volume_mount_point(volume)
            && point == normalize(&device.mount_point)
        {
            return true;
        }
        false
    })
}

/// Finds the GIO mount backing a mounted sidebar row.
#[must_use]
pub fn find_mount_for(device: &Mount) -> Option<gtk::gio::Mount> {
    use gtk::gio::prelude::*;
    let monitor = gtk::gio::VolumeMonitor::get();
    monitor.mounts().into_iter().find(|mount| {
        if !device.mount_point.as_os_str().is_empty()
            && let Some(point) = mount.root().path()
            && normalize(&point) == normalize(&device.mount_point)
        {
            return true;
        }
        if !device.device.is_empty()
            && let Some(volume) = mount.volume()
            && volume_device_key(&volume) == device.device
        {
            return true;
        }
        false
    })
}

/// Queries usage for the filesystem containing `path`.
///
/// Returns `None` when the path does not exist or the query fails, which the
/// sidebar renders as a row without a usage bar.
pub fn usage_for(path: &Path) -> Option<Usage> {
    let file = gtk::gio::File::for_path(path);
    let info = file
        .query_filesystem_info(
            "filesystem::size,filesystem::free",
            gtk::gio::Cancellable::NONE,
        )
        .ok()?;
    let total = info.attribute_uint64("filesystem::size");
    let free = info.attribute_uint64("filesystem::free");
    // A filesystem that reports no size cannot carry a usage bar.
    (total > 0).then_some(Usage { total, free })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_at_matches_only_exact_mount_points() {
        let mounts =
            parse_mounts("/dev/nvme0n1p2 / ext4 rw 0 0\n/dev/sda1 /mnt/data vfat rw 0 0\n");
        assert!(mount_at(&mounts, Path::new("/mnt/data")).is_some());
        assert!(mount_at(&mounts, Path::new("/")).is_some());
        // A folder inside a mount is not the mount itself.
        assert!(mount_at(&mounts, Path::new("/mnt/data/photos")).is_none());
        assert!(is_mount_root(&mounts, Path::new("/mnt/data")));
        assert!(!is_mount_root(&mounts, Path::new("/home")));
    }

    fn sample_mount(label: &str, point: &str) -> Mount {
        Mount {
            device: "/dev/sdb1".to_string(),
            mount_point: PathBuf::from(point),
            filesystem: "ext4".to_string(),
            label: label.to_string(),
        }
    }

    #[test]
    fn device_aliases_round_trip_and_fall_back() {
        let mount = sample_mount("Data", "/mnt/data");
        let mut aliases = DeviceAliases::default();
        // With no alias the row keeps the mount's own label.
        assert_eq!(aliases.display_label(&mount), "Data");

        aliases.set(Path::new("/mnt/data"), "Work Stuff");
        assert_eq!(aliases.display_label(&mount), "Work Stuff");
        assert_eq!(aliases.get(Path::new("/mnt/data")), Some("Work Stuff"));

        // Round-trips through the on-disk format.
        let parsed = DeviceAliases::parse(&aliases.render());
        assert_eq!(parsed, aliases);
        assert_eq!(parsed.display_label(&mount), "Work Stuff");

        // An empty name clears the alias and the label comes back.
        aliases.set(Path::new("/mnt/data"), "   ");
        assert_eq!(aliases.display_label(&mount), "Data");
        assert!(aliases.is_empty());
    }

    #[test]
    fn display_alias_validation_is_cosmetic_only() {
        let mount = sample_mount("Data", "/mnt/data");
        let mut aliases = DeviceAliases::default();
        // Spaces and punctuation are legal display names.
        let name = validate_alias_name("  Work Stuff (USB)  ").expect("valid alias");
        assert_eq!(name, "Work Stuff (USB)");
        aliases.set(&mount.mount_point, name);
        assert_eq!(aliases.display_label(&mount), "Work Stuff (USB)");
        // The mount path and volume label are untouched by an alias.
        assert_eq!(mount.label, "Data");
        assert_eq!(mount.mount_point, PathBuf::from("/mnt/data"));

        assert!(validate_alias_name("   ").is_err());
        assert!(validate_alias_name("bad\nname").is_err());
        assert!(validate_alias_name(&"x".repeat(121)).is_err());
    }

    #[test]
    fn device_alias_file_ignores_junk_and_uses_tabs() {
        let text = "# comment\n\n/mnt/a\tAlpha\n/mnt/b\tBeta\nno-tab-here\n/mnt/c\t\n";
        let aliases = DeviceAliases::parse(text);
        assert_eq!(aliases.get(Path::new("/mnt/a")), Some("Alpha"));
        assert_eq!(aliases.get(Path::new("/mnt/b")), Some("Beta"));
        // A line without a tab, and one with an empty name, are both skipped.
        assert_eq!(aliases.get(Path::new("/mnt/c")), None);
        assert_eq!(aliases.get(Path::new("no-tab-here")), None);
    }

    #[test]
    fn device_aliases_persist_atomically() {
        let dir = std::env::temp_dir().join(format!("delima-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut aliases = DeviceAliases::default();
        aliases.set(Path::new("/mnt/data"), "Backup");
        save_aliases(&dir, &aliases).expect("save");
        assert_eq!(load_aliases(&dir), aliases);
        assert_eq!(aliases_path(&dir), dir.join("delima/devices.conf"));
        // No stray temporary file is left behind.
        assert!(!dir.join("delima/devices.conf.tmp").exists());
        let leftovers: Vec<_> = std::fs::read_dir(dir.join("delima"))
            .expect("config dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "stray temp files: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn virtual_portal_and_gvfs_mounts_are_hidden() {
        // The live regression: both of these showed up as devices with a
        // meaningless size in the sidebar.
        assert!(!is_user_visible(
            "fuse.portal",
            Path::new("/run/user/1000/doc")
        ));
        assert!(!is_user_visible(
            "fuse.gvfsd-fuse",
            Path::new("/run/user/1000/gvfs")
        ));
        // Any other runtime path is plumbing too.
        assert!(!is_user_visible("tmpfs", Path::new("/run/user/1000")));
        assert!(!is_user_visible("devtmpfs", Path::new("/dev")));
        assert!(!is_user_visible("fuse.portal", Path::new("/run/user")));
        assert!(!is_user_visible("ext4", Path::new("/dev/shm")));
        // Real disks are untouched.
        assert!(is_user_visible("ext4", Path::new("/")));
        assert!(is_user_visible("vfat", Path::new("/boot/efi")));
        assert!(is_user_visible("btrfs", Path::new("/mnt/data")));
        // A real user FUSE mount outside the runtime dirs still shows.
        assert!(is_user_visible("fuse.sshfs", Path::new("/mnt/remote")));
        assert!(is_user_visible("fuse.rclone", Path::new("/media/cloud")));
    }

    const SAMPLE: &str = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
proc /proc proc rw,nosuid 0 0
sysfs /sys sysfs rw 0 0
tmpfs /run tmpfs rw 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
/dev/sda1 /media/My\\040Drive exfat rw 0 0
/dev/sdb1 /mnt/data ext4 rw 0 0
/dev/sdb1 /mnt/data ext4 rw 0 0
/snap/core/1234 /snap/core/1234 squashfs ro 0 0
";

    #[test]
    fn parses_real_filesystems_only() {
        let mounts = parse_mounts(SAMPLE);
        let points: Vec<_> = mounts
            .iter()
            .map(|mount| mount.mount_point.to_string_lossy().into_owned())
            .collect();
        assert_eq!(points, ["/", "/boot/efi", "/media/My Drive", "/mnt/data"]);
    }

    #[test]
    fn duplicates_and_snaps_are_collapsed() {
        let mounts = parse_mounts(SAMPLE);
        assert_eq!(
            mounts
                .iter()
                .filter(|mount| mount.mount_point == Path::new("/mnt/data"))
                .count(),
            1
        );
        assert!(
            !mounts
                .iter()
                .any(|mount| mount.mount_point.starts_with("/snap"))
        );
    }

    #[test]
    fn octal_escapes_are_decoded() {
        assert_eq!(unescape_mount_field("My\\040Drive"), "My Drive");
        assert_eq!(unescape_mount_field("a\\011b"), "a\tb");
        assert_eq!(unescape_mount_field("back\\\\slash"), "back\\\\slash");
        assert_eq!(unescape_mount_field("plain"), "plain");
        // A truncated escape is passed through instead of being dropped.
        assert_eq!(unescape_mount_field("odd\\04"), "odd\\04");
    }

    #[test]
    fn unescape_mount_field_handles_non_ascii_and_boundary_backslashes() {
        // Multi-byte characters around a backslash must not slice mid-char.
        assert_eq!(unescape_mount_field("é\\040x"), "é x");
        assert_eq!(unescape_mount_field("日本\\011語"), "日本\t語");
        assert_eq!(unescape_mount_field("é\\"), "é\\");
        assert_eq!(unescape_mount_field("é\\0"), "é\\0");
        // A non-octal byte right after the backslash is left untouched.
        assert_eq!(unescape_mount_field("a\\04x"), "a\\04x");
    }

    #[test]
    fn root_mount_is_labelled_filesystem() {
        assert_eq!(mount_label(Path::new("/")), "Filesystem");
        assert_eq!(mount_label(Path::new("/mnt/data")), "data");
        assert_eq!(mount_label(Path::new("/home/tester")), "tester");
    }

    #[test]
    fn pseudo_filesystems_are_rejected() {
        for name in ["proc", "sysfs", "tmpfs", "devpts", "cgroup2", "squashfs"] {
            assert!(!is_user_visible(name, Path::new("/x")), "{name}");
        }
        assert!(is_user_visible("ext4", Path::new("/mnt/x")));
        assert!(is_user_visible("fuse.sshfs", Path::new("/mnt/x")));
    }

    #[test]
    fn snap_and_container_mounts_are_hidden() {
        assert!(!is_user_visible("ext4", Path::new("/snap/core/1")));
        assert!(!is_user_visible(
            "ext4",
            Path::new("/var/lib/docker/overlay2")
        ));
        assert!(is_user_visible("ext4", Path::new("/mnt/snapshots")));
    }

    #[test]
    fn waydroid_and_container_storage_mounts_are_hidden() {
        // Waydroid image mounts and single-file binds look like ext4 drives.
        assert!(!is_user_visible(
            "ext4",
            Path::new("/var/lib/waydroid/rootfs")
        ));
        assert!(!is_user_visible(
            "ext4",
            Path::new("/var/lib/waydroid/rootfs/vendor")
        ));
        assert!(!is_user_visible(
            "ext4",
            Path::new("/var/lib/waydroid/rootfs/vendor/waydroid.prop")
        ));
        assert!(!is_user_visible(
            "ext4",
            Path::new("/var/lib/lxc/container/rootfs")
        ));
        assert!(!is_user_visible(
            "ext4",
            Path::new("/var/lib/lxd/storage-pools/default")
        ));
        assert!(!is_user_visible(
            "ext4",
            Path::new("/var/lib/flatpak/app/org.gnome.Calculator")
        ));
        // Real user filesystems, including loop-backed media, stay visible.
        assert!(is_user_visible("ext4", Path::new("/")));
        assert!(is_user_visible("ext4", Path::new("/home")));
        assert!(is_user_visible("ext4", Path::new("/mnt/extra")));
        assert!(is_user_visible("vfat", Path::new("/run/media/user/USB")));
        assert!(is_user_visible(
            "iso9660",
            Path::new("/run/media/user/install.iso")
        ));
        assert!(is_user_visible("ext4", Path::new("/mnt/image.img")));
    }

    #[test]
    fn parse_mounts_drops_waydroid_and_lxc_images() {
        let contents = "\
/dev/loop0 /var/lib/waydroid/rootfs ext4 rw 0 0
/dev/loop1 /var/lib/waydroid/rootfs/vendor ext4 rw 0 0
/var/lib/waydroid/rootfs/vendor/waydroid.prop /var/lib/waydroid/rootfs/vendor/waydroid.prop ext4 rw 0 0
overlay /var/lib/waydroid/rootfs/system overlay rw 0 0
/dev/loop2 /var/lib/lxc/demo/rootfs ext4 rw 0 0
/dev/nvme0n1p2 / ext4 rw 0 0
/dev/nvme0n1p3 /home ext4 rw 0 0
/dev/sdb1 /mnt/extra ext4 rw 0 0
/dev/loop3 /run/media/user/USB\\040image.iso iso9660 ro 0 0
/dev/sdb2 /run/media/user/USB vfat rw 0 0
";
        let points: Vec<_> = parse_mounts(contents)
            .into_iter()
            .map(|mount| mount.mount_point.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            points,
            [
                "/",
                "/home",
                "/mnt/extra",
                "/run/media/user/USB",
                "/run/media/user/USB image.iso",
            ]
        );
    }

    #[test]
    fn usage_fraction_is_clamped_and_safe() {
        let usage = Usage {
            total: 100,
            free: 25,
        };
        assert_eq!(usage.used(), 75);
        assert!((usage.fraction() - 0.75).abs() < f64::EPSILON);
        let empty = Usage { total: 0, free: 0 };
        assert_eq!(empty.fraction(), 0.0);
        let over = Usage {
            total: 10,
            free: 20,
        };
        assert_eq!(over.used(), 0);
    }

    #[test]
    fn usage_of_the_root_filesystem_is_available() {
        let usage = usage_for(Path::new("/")).expect("/ must have filesystem info");
        assert!(usage.total > 0);
        assert!(usage.free <= usage.total);
    }

    #[test]
    fn usage_of_a_missing_path_is_none() {
        assert!(usage_for(Path::new("/definitely/not/here")).is_none());
    }

    fn volume(
        name: &str,
        device: &str,
        mount_point: Option<&str>,
        drive: Option<DriveKind>,
    ) -> VolumeEntry {
        VolumeEntry {
            name: name.to_string(),
            device: device.to_string(),
            mount_point: mount_point.map(PathBuf::from),
            filesystem: "vfat".to_string(),
            drive,
            optical: false,
            can_mount: mount_point.is_none(),
            can_unmount: mount_point.is_some(),
            can_eject: true,
        }
    }

    #[test]
    fn merge_dedupes_gio_volumes_against_proc_mounts() {
        let proc_mounts =
            parse_mounts("/dev/nvme0n1p2 / ext4 rw 0 0\n/dev/sdb1 /media/usb vfat rw 0 0\n");
        let volumes = vec![
            volume("Root", "/dev/nvme0n1p2", Some("/"), Some(DriveKind::Internal)),
            volume(
                "USB",
                "/dev/sdb1",
                Some("/media/usb"),
                Some(DriveKind::Removable),
            ),
            // A duplicate mount point under a different device is dropped.
            volume(
                "Duplicate",
                "/dev/sdc1",
                Some("/media/usb"),
                Some(DriveKind::Removable),
            ),
        ];
        let devices = merge_devices(proc_mounts, &volumes, &DeviceAliases::default());
        let points: Vec<_> = devices
            .iter()
            .map(|device| device.mount.mount_point.clone())
            .collect();
        assert_eq!(points, [PathBuf::from("/"), PathBuf::from("/media/usb")]);
        assert_eq!(devices[1].kind, DeviceKind::Removable);
        assert!(devices[1].can_unmount);
        assert!(devices[1].can_eject);

        // Duplicate device paths are collapsed too (bind mounts).
        let proc_duplicate =
            parse_mounts("/dev/sdb1 /media/usb vfat rw 0 0\n/dev/sdb1 /mnt/bind vfat rw 0 0\n");
        let merged = merge_devices(
            proc_duplicate,
            &[volume(
                "USB",
                "/dev/sdb1",
                Some("/media/usb"),
                Some(DriveKind::Removable),
            )],
            &DeviceAliases::default(),
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].mount.mount_point, PathBuf::from("/media/usb"));
    }

    #[test]
    fn merge_hides_boot_unless_aliased() {
        let proc_mounts = parse_mounts(
            "/dev/nvme0n1p2 / ext4 rw 0 0\n/dev/nvme0n1p1 /boot vfat rw 0 0\n/dev/nvme0n1p3 /boot/efi vfat rw 0 0\n",
        );
        let hidden = merge_devices(proc_mounts.clone(), &[], &DeviceAliases::default());
        assert_eq!(
            hidden
                .iter()
                .map(|device| device.mount.mount_point.clone())
                .collect::<Vec<_>>(),
            [PathBuf::from("/")]
        );
        assert_eq!(hidden[0].mount.label, "Filesystem");

        let mut aliases = DeviceAliases::default();
        aliases.set(Path::new("/boot/efi"), "EFI");
        let aliased = merge_devices(proc_mounts, &[], &aliases);
        assert_eq!(
            aliased
                .iter()
                .map(|device| device.mount.mount_point.clone())
                .collect::<Vec<_>>(),
            [PathBuf::from("/"), PathBuf::from("/boot/efi")]
        );
    }

    #[test]
    fn merge_includes_unmounted_removable_and_optical_but_not_internal() {
        let volumes = vec![
            volume("SD Card", "uuid:sd", None, Some(DriveKind::Removable)),
            VolumeEntry {
                name: "DVD".to_string(),
                device: "/dev/sr0".to_string(),
                mount_point: None,
                filesystem: String::new(),
                drive: Some(DriveKind::Removable),
                optical: true,
                can_mount: true,
                can_unmount: false,
                can_eject: true,
            },
            volume(
                "Internal Data",
                "uuid:internal",
                None,
                Some(DriveKind::Internal),
            ),
        ];
        let devices = merge_devices(Vec::new(), &volumes, &DeviceAliases::default());
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].mount.label, "DVD");
        assert_eq!(devices[0].kind, DeviceKind::Optical);
        assert!(!devices[0].mounted);
        assert_eq!(devices[1].mount.label, "SD Card");
        assert_eq!(devices[1].kind, DeviceKind::Removable);
        assert!(!devices[1].mounted);
        assert!(devices[1].can_mount);
        assert!(devices[1].mount.mount_point.as_os_str().is_empty());
    }

    #[test]
    fn optical_gvfs_and_removable_mounts_are_visible_and_classified() {
        assert!(is_user_visible("iso9660", Path::new("/media/DVD")));
        assert!(is_user_visible("udf", Path::new("/media/DVD")));
        assert!(is_user_visible("msdos", Path::new("/media/floppy")));
        // The GVFS root stays hidden while shares below it show up.
        assert!(!is_user_visible(
            "fuse.gvfsd-fuse",
            Path::new("/run/user/1000/gvfs")
        ));
        assert!(is_user_visible(
            "fuse.gvfsd-fuse",
            Path::new("/run/user/1000/gvfs/smb-share:server,share")
        ));
        assert_eq!(
            classify_device("iso9660", Path::new("/media/DVD"), None, false),
            DeviceKind::Optical
        );
        assert_eq!(
            classify_device(
                "fuse.gvfsd-fuse",
                Path::new("/run/user/1000/gvfs/smb-share:server,share"),
                None,
                false
            ),
            DeviceKind::Network
        );
        assert_eq!(
            classify_device("ext4", Path::new("/"), Some(DriveKind::Internal), false),
            DeviceKind::Internal
        );
        assert_eq!(
            classify_device(
                "ntfs",
                Path::new("/media/win"),
                Some(DriveKind::Internal),
                false
            ),
            DeviceKind::Internal
        );
        assert_eq!(
            classify_device(
                "vfat",
                Path::new("/media/usb"),
                Some(DriveKind::Removable),
                false
            ),
            DeviceKind::Removable
        );
    }

    #[test]
    fn gio_only_gvfs_mount_is_added_with_network_kind() {
        let volumes = vec![VolumeEntry {
            name: "server share".to_string(),
            device: "smb://server/share".to_string(),
            mount_point: Some(PathBuf::from(
                "/run/user/1000/gvfs/smb-share:server,share",
            )),
            filesystem: "fuse.gvfsd-fuse".to_string(),
            drive: None,
            optical: false,
            can_mount: false,
            can_unmount: true,
            can_eject: false,
        }];
        let devices = merge_devices(Vec::new(), &volumes, &DeviceAliases::default());
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].kind, DeviceKind::Network);
        assert!(devices[0].mounted);
    }
}
