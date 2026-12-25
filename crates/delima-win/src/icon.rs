//! Minimal pure-Rust PE32/PE32+ icon extractor for Windows executables.
//!
//! Walks the PE resource directory (`RT_GROUP_ICON` = 14, `RT_ICON` = 3) using
//! bounded seeking so even multi-hundred-MiB installers are scanned without
//! reading the entire file into memory. Selects the largest icon image in the
//! first icon group and writes it as a standalone `.png` (converting DIB icons
//! through `gdk-pixbuf` when possible so GTK4 and desktop launchers render them
//! reliably), falling back to `.ico` if conversion is unavailable.
//! Fails silently with `None` on malformed, encrypted or icon-less files.

use std::fs::{self, File};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const MAX_ICON_BYTES: usize = 16 * 1024 * 1024;
const MAX_GROUP_BYTES: usize = 64 * 1024;
const MAX_PE_HEADER_OFFSET: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
struct Section {
    virtual_address: u32,
    virtual_size: u32,
    raw_offset: u32,
    raw_size: u32,
}

#[derive(Clone, Copy, Debug)]
struct GroupIconEntry {
    width: u8,
    height: u8,
    color_count: u8,
    planes: u16,
    bit_count: u16,
    bytes_in_res: u32,
    icon_id: u16,
}

impl GroupIconEntry {
    fn dimension_score(self) -> u32 {
        let w = if self.width == 0 {
            256
        } else {
            u32::from(self.width)
        };
        let h = if self.height == 0 {
            256
        } else {
            u32::from(self.height)
        };
        w.saturating_mul(h)
    }
}

fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn rva_to_offset(sections: &[Section], rva: u32) -> Option<u64> {
    for section in sections {
        let span = section.virtual_size.max(section.raw_size);
        let end = section.virtual_address.checked_add(span)?;
        if rva >= section.virtual_address && rva < end {
            let delta = rva - section.virtual_address;
            if delta < section.raw_size {
                return section.raw_offset.checked_add(delta).map(u64::from);
            }
        }
    }
    None
}

struct ResourceReader<R> {
    reader: R,
    file_len: u64,
    sections: Vec<Section>,
    base_offset: u64,
}

impl<R: Read + Seek> ResourceReader<R> {
    fn read_exact_at(&mut self, offset: u64, len: usize) -> Option<Vec<u8>> {
        let end = offset.checked_add(len as u64)?;
        if end > self.file_len {
            return None;
        }
        self.reader.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0u8; len];
        self.reader.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    fn parse(mut reader: R, file_len: u64) -> Option<Self> {
        if file_len < 64 {
            return None;
        }
        reader.seek(SeekFrom::Start(0)).ok()?;
        let mut dos = [0u8; 64];
        reader.read_exact(&mut dos).ok()?;
        if &dos[0..2] != b"MZ" {
            return None;
        }
        let pe_offset = u64::from(read_u32(&dos, 0x3c)?);
        if pe_offset > MAX_PE_HEADER_OFFSET || pe_offset.checked_add(24)? > file_len {
            return None;
        }
        reader.seek(SeekFrom::Start(pe_offset)).ok()?;
        let mut pe_and_coff = [0u8; 24];
        reader.read_exact(&mut pe_and_coff).ok()?;
        if &pe_and_coff[0..4] != b"PE\0\0" {
            return None;
        }
        let num_sections = usize::from(read_u16(&pe_and_coff, 6)?).min(64);
        let opt_size = usize::from(read_u16(&pe_and_coff, 20)?);
        if opt_size < 120 || opt_size > 4096 {
            return None;
        }
        let opt_offset = pe_offset.checked_add(24)?;
        let sec_table_len = num_sections.checked_mul(40)?;
        let header_end = opt_offset
            .checked_add(opt_size as u64)?
            .checked_add(sec_table_len as u64)?;
        if header_end > file_len {
            return None;
        }

        let mut opt_buf = vec![0u8; opt_size];
        reader.seek(SeekFrom::Start(opt_offset)).ok()?;
        reader.read_exact(&mut opt_buf).ok()?;
        let magic = read_u16(&opt_buf, 0)?;
        // PE32 (0x10b) has data directories at +96; PE32+ (0x20b) at +112.
        let data_dirs_rel: usize = match magic {
            0x10b => 96,
            0x20b => 112,
            _ => return None,
        };
        let resource_entry = data_dirs_rel.checked_add(2 * 8)?;
        if resource_entry.checked_add(8)? > opt_size {
            return None;
        }
        let resource_rva = read_u32(&opt_buf, resource_entry)?;
        let resource_size = read_u32(&opt_buf, resource_entry.checked_add(4)?)?;
        if resource_rva == 0 || resource_size == 0 {
            return None;
        }

        let mut sec_buf = vec![0u8; sec_table_len];
        reader.read_exact(&mut sec_buf).ok()?;
        let mut sections = Vec::with_capacity(num_sections);
        for index in 0..num_sections {
            let entry = index * 40;
            let virtual_size = read_u32(&sec_buf, entry + 8)?;
            let virtual_address = read_u32(&sec_buf, entry + 12)?;
            let raw_size = read_u32(&sec_buf, entry + 16)?;
            let raw_offset = read_u32(&sec_buf, entry + 20)?;
            sections.push(Section {
                virtual_address,
                virtual_size,
                raw_offset,
                raw_size,
            });
        }
        let base_offset = rva_to_offset(&sections, resource_rva)?;
        Some(Self {
            reader,
            file_len,
            sections,
            base_offset,
        })
    }

    /// Lists `(name_or_id, is_subdir, offset_from_base)` entries in a resource dir.
    fn dir_entries(&mut self, rel_offset: u64) -> Option<Vec<(u32, bool, u64)>> {
        let dir = self.base_offset.checked_add(rel_offset)?;
        let header = self.read_exact_at(dir, 16)?;
        let named_count = usize::from(read_u16(&header, 12)?);
        let id_count = usize::from(read_u16(&header, 14)?);
        let total = named_count.saturating_add(id_count).min(512);
        let raw = self.read_exact_at(dir.checked_add(16)?, total.checked_mul(8)?)?;
        let mut entries = Vec::with_capacity(total);
        for index in 0..total {
            let item = index * 8;
            let name_or_id = read_u32(&raw, item)?;
            let data_or_dir = read_u32(&raw, item + 4)?;
            let is_subdir = (data_or_dir & 0x8000_0000) != 0;
            let rel = u64::from(data_or_dir & 0x7fff_ffff);
            entries.push((name_or_id, is_subdir, rel));
        }
        Some(entries)
    }

    fn read_leaf_data(&mut self, rel_offset: u64, max_bytes: usize) -> Option<Vec<u8>> {
        let entry = self.base_offset.checked_add(rel_offset)?;
        let meta = self.read_exact_at(entry, 8)?;
        let rva = read_u32(&meta, 0)?;
        let size = read_u32(&meta, 4)? as usize;
        if size == 0 || size > max_bytes {
            return None;
        }
        let file_offset = rva_to_offset(&self.sections, rva)?;
        self.read_exact_at(file_offset, size)
    }

    fn find_first_leaf_in_subdir(
        &mut self,
        subdir_rel: u64,
        max_bytes: usize,
    ) -> Option<Vec<u8>> {
        let langs = self.dir_entries(subdir_rel)?;
        for (_, is_subdir, rel) in langs {
            if !is_subdir {
                if let Some(bytes) = self.read_leaf_data(rel, max_bytes) {
                    return Some(bytes);
                }
            }
        }
        None
    }

    fn find_type_subdir(&mut self, target_type: u32) -> Option<u64> {
        let root = self.dir_entries(0)?;
        root.into_iter()
            .find(|(id, is_subdir, _)| *is_subdir && *id == target_type)
            .map(|(_, _, rel)| rel)
    }

    fn find_icon_bytes(&mut self, icon_dir_rel: u64, icon_id: u16) -> Option<Vec<u8>> {
        let entries = self.dir_entries(icon_dir_rel)?;
        let (_, _, lang_dir_rel) = entries
            .into_iter()
            .find(|(id, is_subdir, _)| *is_subdir && *id == u32::from(icon_id))?;
        self.find_first_leaf_in_subdir(lang_dir_rel, MAX_ICON_BYTES)
    }

    fn extract(&mut self) -> Option<ExtractedIcon> {
        let group_dir_rel = self.find_type_subdir(RT_GROUP_ICON)?;
        let icon_dir_rel = self.find_type_subdir(RT_ICON)?;
        let groups = self.dir_entries(group_dir_rel)?;
        let (_, _, first_group_rel) = groups.into_iter().find(|(_, is_dir, _)| *is_dir)?;
        let group_bytes = self.find_first_leaf_in_subdir(first_group_rel, MAX_GROUP_BYTES)?;
        let mut entries = parse_group_icon(&group_bytes)?;
        entries.sort_by(|left, right| {
            right
                .dimension_score()
                .cmp(&left.dimension_score())
                .then(right.bit_count.cmp(&left.bit_count))
                .then(right.bytes_in_res.cmp(&left.bytes_in_res))
        });
        for entry in entries {
            let Some(payload) = self.find_icon_bytes(icon_dir_rel, entry.icon_id) else {
                continue;
            };
            if payload.len() >= PNG_MAGIC.len() && payload[..PNG_MAGIC.len()] == PNG_MAGIC {
                return Some(ExtractedIcon {
                    extension: "png",
                    bytes: payload,
                });
            }
            return Some(ExtractedIcon {
                extension: "ico",
                bytes: build_ico(entry, &payload),
            });
        }
        None
    }
}

fn parse_group_icon(group_bytes: &[u8]) -> Option<Vec<GroupIconEntry>> {
    if group_bytes.len() < 6 {
        return None;
    }
    let reserved = read_u16(group_bytes, 0)?;
    let kind = read_u16(group_bytes, 2)?;
    let count = usize::from(read_u16(group_bytes, 4)?);
    if reserved != 0 || kind != 1 || count == 0 {
        return None;
    }
    let mut entries = Vec::with_capacity(count.min(64));
    for index in 0..count.min(64) {
        let off = 6usize.checked_add(index.checked_mul(14)?)?;
        if off.checked_add(14)? > group_bytes.len() {
            break;
        }
        entries.push(GroupIconEntry {
            width: group_bytes[off],
            height: group_bytes[off + 1],
            color_count: group_bytes[off + 2],
            planes: read_u16(group_bytes, off + 4)?,
            bit_count: read_u16(group_bytes, off + 6)?,
            bytes_in_res: read_u32(group_bytes, off + 8)?,
            icon_id: read_u16(group_bytes, off + 12)?,
        });
    }
    (!entries.is_empty()).then_some(entries)
}

fn build_ico(entry: GroupIconEntry, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(22 + payload.len());
    // ICONDIR header
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    // ICONDIRENTRY
    out.push(entry.width);
    out.push(entry.height);
    out.push(entry.color_count);
    out.push(0);
    out.extend_from_slice(&entry.planes.to_le_bytes());
    out.extend_from_slice(&entry.bit_count.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Extracted icon payload and its file extension (`"png"` or `"ico"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedIcon {
    /// File extension without a leading dot.
    pub extension: &'static str,
    /// Standalone PNG or ICO bytes.
    pub bytes: Vec<u8>,
}

/// Extracts the largest icon from PE executable bytes, if present.
#[must_use]
pub fn extract_icon_bytes(data: &[u8]) -> Option<ExtractedIcon> {
    let file_len = data.len() as u64;
    let mut reader = ResourceReader::parse(Cursor::new(data), file_len)?;
    reader.extract()
}

/// Converts raw `.ico` bytes into PNG bytes using `gdk-pixbuf` so GTK4
/// `Image::from_file` and desktop launchers display DIB icons reliably.
fn ico_to_png_bytes(ico_bytes: &[u8]) -> Option<Vec<u8>> {
    let bytes = gtk::glib::Bytes::from(ico_bytes);
    let stream = gtk::gio::MemoryInputStream::from_bytes(&bytes);
    let pixbuf = gtk::gdk::gdk_pixbuf::Pixbuf::from_stream(&stream, gtk::gio::Cancellable::NONE)
        .ok()?;
    pixbuf.save_to_bufferv("png", &[]).ok()
}

/// Extracts an executable's icon into `icons_dir/<slug>.{png,ico}`.
///
/// Uses bounded file seeking so huge installers (hundreds of MiB) work
/// cleanly without loading the binary into RAM.
pub fn extract_exe_icon(exe_path: &Path, icons_dir: &Path, slug: &str) -> Option<PathBuf> {
    let file = File::open(exe_path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut reader = ResourceReader::parse(file, metadata.len())?;
    let icon = reader.extract()?;
    fs::create_dir_all(icons_dir).ok()?;
    if icon.extension == "png" {
        let dest = icons_dir.join(format!("{slug}.png"));
        fs::write(&dest, &icon.bytes).ok()?;
        let _ = fs::remove_file(icons_dir.join(format!("{slug}.ico")));
        return Some(dest);
    }
    if let Some(png_bytes) = ico_to_png_bytes(&icon.bytes) {
        let dest = icons_dir.join(format!("{slug}.png"));
        fs::write(&dest, &png_bytes).ok()?;
        let _ = fs::remove_file(icons_dir.join(format!("{slug}.ico")));
        return Some(dest);
    }
    let dest = icons_dir.join(format!("{slug}.ico"));
    fs::write(&dest, &icon.bytes).ok()?;
    Some(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u16(buf: &mut [u8], off: usize, val: u16) {
        buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn put_u32(buf: &mut [u8], off: usize, val: u32) {
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    /// Builds a minimal PE32 binary with two icons (16x16 DIB and 256x256 PNG)
    /// inside `RT_GROUP_ICON` #1.
    fn synthetic_pe_with_icons() -> Vec<u8> {
        let mut pe = vec![0u8; 1024];
        // DOS header
        pe[0..2].copy_from_slice(b"MZ");
        put_u32(&mut pe, 0x3c, 0x40);
        // PE signature + COFF header
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        put_u16(&mut pe, 0x46, 1); // 1 section
        put_u16(&mut pe, 0x54, 0xe0); // PE32 optional header size
        // Optional header (starts at 0x58)
        put_u16(&mut pe, 0x58, 0x10b); // PE32 magic
        // DataDirectory[2] (resource table) at 0x58 + 96 + 16 = 0xc8
        let rsrc_rva = 0x1000u32;
        let rsrc_raw = 0x200usize;
        put_u32(&mut pe, 0xc8, rsrc_rva);
        put_u32(&mut pe, 0xcc, 0x200);
        // Section header at 0x58 + 0xe0 = 0x138
        let sec = 0x138usize;
        pe[sec..sec + 5].copy_from_slice(b".rsrc");
        put_u32(&mut pe, sec + 8, 0x200); // virtual_size
        put_u32(&mut pe, sec + 12, rsrc_rva);
        put_u32(&mut pe, sec + 16, 0x200); // raw_size
        put_u32(&mut pe, sec + 20, rsrc_raw as u32);

        let write_dir = |buf: &mut [u8], rel: usize, entries: &[(u32, u32)]| {
            let base = rsrc_raw + rel;
            put_u16(buf, base + 14, entries.len() as u16);
            for (idx, (id, val)) in entries.iter().enumerate() {
                put_u32(buf, base + 16 + idx * 8, *id);
                put_u32(buf, base + 16 + idx * 8 + 4, *val);
            }
        };
        let write_leaf = |buf: &mut [u8], rel: usize, data_rel: usize, data_len: usize| {
            let base = rsrc_raw + rel;
            put_u32(buf, base, rsrc_rva + data_rel as u32);
            put_u32(buf, base + 4, data_len as u32);
        };

        // Directory layout (relative to rsrc_raw)
        write_dir(
            &mut pe,
            0x00,
            &[(RT_ICON, 0x8000_0020), (RT_GROUP_ICON, 0x8000_0040)],
        );
        // RT_ICON dir: id 1 and id 2
        write_dir(&mut pe, 0x20, &[(1, 0x8000_0060), (2, 0x8000_0080)]);
        // RT_GROUP_ICON dir: id 1
        write_dir(&mut pe, 0x40, &[(1, 0x8000_00a0)]);
        // Language dirs
        write_dir(&mut pe, 0x60, &[(0x0409, 0x00c0)]); // icon 1 leaf
        write_dir(&mut pe, 0x80, &[(0x0409, 0x00d0)]); // icon 2 leaf
        write_dir(&mut pe, 0xa0, &[(0x0409, 0x00e0)]); // group 1 leaf

        // Payloads
        let dib_bytes = [0x28u8, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00];
        let mut png_bytes = PNG_MAGIC.to_vec();
        png_bytes.extend_from_slice(b"FAKEPNG");

        let mut group = Vec::new();
        group.extend_from_slice(&0u16.to_le_bytes()); // reserved
        group.extend_from_slice(&1u16.to_le_bytes()); // type = icon
        group.extend_from_slice(&2u16.to_le_bytes()); // 2 entries
        // Entry 1: 16x16 DIB
        group.extend_from_slice(&[16, 16, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(dib_bytes.len() as u32).to_le_bytes());
        group.extend_from_slice(&1u16.to_le_bytes());
        // Entry 2: 256x256 PNG (width/height = 0 means 256)
        group.extend_from_slice(&[0, 0, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(png_bytes.len() as u32).to_le_bytes());
        group.extend_from_slice(&2u16.to_le_bytes());

        pe[rsrc_raw + 0x100..rsrc_raw + 0x100 + dib_bytes.len()].copy_from_slice(&dib_bytes);
        pe[rsrc_raw + 0x120..rsrc_raw + 0x120 + png_bytes.len()].copy_from_slice(&png_bytes);
        pe[rsrc_raw + 0x150..rsrc_raw + 0x150 + group.len()].copy_from_slice(&group);

        write_leaf(&mut pe, 0x00c0, 0x100, dib_bytes.len());
        write_leaf(&mut pe, 0x00d0, 0x120, png_bytes.len());
        write_leaf(&mut pe, 0x00e0, 0x150, group.len());
        pe
    }

    #[test]
    fn extracts_largest_png_icon_from_pe32() {
        let pe = synthetic_pe_with_icons();
        let icon = extract_icon_bytes(&pe).expect("icon should extract");
        assert_eq!(icon.extension, "png");
        assert!(icon.bytes.starts_with(&PNG_MAGIC));
    }

    #[test]
    fn extracts_icon_from_large_sparse_installer_file() {
        let root = std::env::temp_dir().join(format!("delima-big-pe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let exe = root.join("huge.exe");
        let icons_dir = root.join("icons");
        let mut pe = synthetic_pe_with_icons();
        // Move .rsrc raw_offset past 100 MiB (like a 234 MiB installer).
        let big_rsrc_raw = 100 * 1024 * 1024u64;
        let rsrc_slice = pe[0x200..0x400].to_vec();
        put_u32(&mut pe, 0x138 + 20, big_rsrc_raw as u32);
        let mut file = File::create(&exe).unwrap();
        use std::io::Write as _;
        file.write_all(&pe[..0x200]).unwrap();
        file.seek(SeekFrom::Start(big_rsrc_raw)).unwrap();
        file.write_all(&rsrc_slice).unwrap();
        drop(file);

        let extracted = extract_exe_icon(&exe, &icons_dir, "huge").expect("should seek past 100 MiB");
        assert_eq!(extracted, icons_dir.join("huge.png"));
        assert!(fs::read(&extracted).unwrap().starts_with(&PNG_MAGIC));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn non_pe_and_truncated_files_return_none() {
        assert_eq!(extract_icon_bytes(b""), None);
        assert_eq!(extract_icon_bytes(b"not a pe"), None);
        assert_eq!(extract_icon_bytes(b"MZ\0\0"), None);
    }

    #[test]
    fn build_ico_writes_valid_single_entry_header() {
        let entry = GroupIconEntry {
            width: 32,
            height: 32,
            color_count: 0,
            planes: 1,
            bit_count: 32,
            bytes_in_res: 4,
            icon_id: 1,
        };
        let ico = build_ico(entry, &[1, 2, 3, 4]);
        assert_eq!(ico.len(), 26);
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(ico[6], 32);
        assert_eq!(ico[7], 32);
        assert_eq!(&ico[18..22], &22u32.to_le_bytes());
    }
}
