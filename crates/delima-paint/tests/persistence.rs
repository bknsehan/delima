use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use delima_paint::document::{
    Document, DocumentError, ExtensionBlock, LayerId, MAX_DIMENSION,
};
use delima_paint::draft::{DraftStore, MAX_DRAFT_BYTES, draft_key_for_path};
use delima_paint::format::{
    FormatError, MAX_PROJECT_BYTES, ParseLimits, decode, decode_with_limits, encode,
};
use delima_paint::render::composite_region;
use delima_paint::storage::{StorageError, load_project, save_project};
use delima_paint::stroke::{Brush, StrokeMode, StrokeSample, apply_stroke};
use delima_paint::Rgba8;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "delima-paint-lab-{}-{}-{}",
            label,
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct SampleIds {
    paper: LayerId,
    folder: LayerId,
    nested: LayerId,
    ink: LayerId,
}

fn sample(x: f32, y: f32, pressure: f32) -> StrokeSample {
    StrokeSample { x, y, pressure }
}

fn brush(color: Rgba8, radius: f32, spacing: f32) -> Brush {
    Brush {
        color,
        radius,
        spacing,
    }
}

fn build_sample() -> (Document, SampleIds) {
    let mut doc = Document::new(300, 200).unwrap();
    let paper = doc.edit(|d| d.create_paint_layer("Paper", None)).unwrap();
    let folder = doc.edit(|d| d.create_group("Folder", None)).unwrap();
    let nested = doc.edit(|d| d.create_group("Nested", Some(folder))).unwrap();
    let ink = doc
        .edit(|d| d.create_paint_layer("Ink \u{03b1}", Some(nested)))
        .unwrap();

    // Allocate then remove a layer to prove IDs are not reused after load.
    doc.edit(|d| {
        let temporary = d.create_paint_layer("temporary layer", None)?;
        d.remove_layer(temporary)?;
        Ok(())
    })
    .unwrap();

    doc.edit(|d| {
        apply_stroke(
            d,
            paper,
            StrokeMode::Paint,
            &brush(Rgba8::new(0, 0, 255, 255), 2.0, 1.0),
            &[sample(10.5, 10.5, 1.0), sample(280.5, 10.5, 1.0)],
        )
    })
    .unwrap();
    doc.edit(|d| {
        apply_stroke(
            d,
            ink,
            StrokeMode::Paint,
            &brush(Rgba8::new(255, 0, 0, 255), 1.5, 1.0),
            &[sample(20.5, 50.5, 1.0), sample(200.5, 120.5, 0.5)],
        )
    })
    .unwrap();

    doc.edit(|d| {
        d.set_layer_visible(paper, false)?;
        d.set_layer_opacity(paper, 200)?;
        d.set_layer_opacity(folder, 128)?;
        d.set_layer_opacity(ink, 180)?;
        let layer_ext = vec![ExtensionBlock {
            tag: 0x1234,
            data: vec![1, 2, 3, 4, 5],
        }];
        d.set_layer_extensions(ink, layer_ext)?;
        let doc_ext = vec![ExtensionBlock {
            tag: 0x5151,
            data: b"ext".to_vec(),
        }];
        d.set_document_extensions(doc_ext)
    })
    .unwrap();

    (
        doc,
        SampleIds {
            paper,
            folder,
            nested,
            ink,
        },
    )
}

fn assert_documents_equal(a: &Document, b: &Document) {
    assert_eq!(a.width(), b.width());
    assert_eq!(a.height(), b.height());
    assert_eq!(a.next_layer_id(), b.next_layer_id());
    assert_eq!(a.root_layers(), b.root_layers());
    assert_eq!(a.extensions(), b.extensions());
    assert_eq!(a.layer_count(), b.layer_count());
    let order = a.layers_top_down();
    assert_eq!(order, b.layers_top_down());
    for id in order {
        let la = a.layer(id).unwrap();
        let lb = b.layer(id).unwrap_or_else(|| panic!("missing layer {id}"));
        assert_eq!(la.id(), lb.id());
        assert_eq!(la.name(), lb.name());
        assert_eq!(la.visible(), lb.visible());
        assert_eq!(la.opacity(), lb.opacity());
        assert_eq!(la.is_paint(), lb.is_paint());
        assert_eq!(la.is_group(), lb.is_group());
        assert_eq!(la.children(), lb.children());
        assert_eq!(la.extensions(), lb.extensions());
        assert_eq!(a.tile_coords(id), b.tile_coords(id));
        if la.is_paint() {
            for y in 0..a.height() {
                for x in 0..a.width() {
                    assert_eq!(
                        a.pixel(id, x, y),
                        b.pixel(id, x, y),
                        "pixel mismatch layer {id} at ({x},{y})"
                    );
                }
            }
        }
    }
    assert_eq!(
        composite_region(a, 0, 0, a.width(), a.height()).unwrap(),
        composite_region(b, 0, 0, b.width(), b.height()).unwrap()
    );
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn resign(bytes: &mut [u8]) {
    let payload_len = bytes.len() - 4;
    let checksum = crc32(&bytes[..payload_len]);
    bytes[payload_len..].copy_from_slice(&checksum.to_le_bytes());
}

fn truncate_resigned(bytes: &[u8], content_len: usize) -> Vec<u8> {
    let mut out = bytes[..content_len].to_vec();
    let checksum = crc32(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
        .expect("pattern present in encoded fixture")
}

fn assert_decode_err(bytes: &[u8], expected: FormatError) {
    match decode(bytes) {
        Ok(_) => panic!("expected error {expected:?}, decoded successfully"),
        Err(error) => assert_eq!(error, expected),
    }
}

fn assert_decode_limits_err(bytes: &[u8], limits: &ParseLimits, expected: FormatError) {
    match decode_with_limits(bytes, limits) {
        Ok(_) => panic!("expected error {expected:?}, decoded successfully"),
        Err(error) => assert_eq!(error, expected),
    }
}

fn tile_fixture() -> (Document, LayerId) {
    let mut doc = Document::new(256, 128).unwrap();
    let layer = doc.edit(|d| d.create_paint_layer("Ink", None)).unwrap();
    doc.edit(|d| {
        apply_stroke(
            d,
            layer,
            StrokeMode::Paint,
            &brush(Rgba8::new(1, 2, 3, 255), 1.0, 1.0),
            &[sample(5.5, 5.5, 1.0)],
        )
    })
    .unwrap();
    (doc, layer)
}

#[test]
fn native_roundtrip_preserves_tree_ids_properties_transparency_and_rendering() {
    let (doc, ids) = build_sample();
    assert_eq!(ids.paper.get(), 1);
    assert_eq!(ids.folder.get(), 2);
    assert_eq!(ids.nested.get(), 3);
    assert_eq!(ids.ink.get(), 4);
    assert_eq!(doc.next_layer_id(), 6);
    assert_eq!(doc.root_layers(), &[ids.folder, ids.paper]);
    assert_eq!(doc.layer(ids.folder).unwrap().children(), Some(&[ids.nested][..]));
    assert_eq!(doc.layer(ids.nested).unwrap().children(), Some(&[ids.ink][..]));
    assert_eq!(doc.layer(ids.paper).unwrap().visible(), false);
    assert_eq!(doc.layer(ids.paper).unwrap().opacity(), 200);
    assert_eq!(doc.layer(ids.folder).unwrap().opacity(), 128);
    assert_eq!(doc.layer(ids.ink).unwrap().name(), "Ink \u{03b1}");
    assert_eq!(doc.extensions().len(), 1);
    assert_eq!(doc.layer(ids.ink).unwrap().extensions().len(), 1);

    // Transparency and semi-transparent pixels exist in the fixture.
    let composite = composite_region(&doc, 0, 0, 300, 200).unwrap();
    assert_eq!(composite[0], Rgba8::TRANSPARENT);
    let hit = composite[50 * 300 + 20];
    assert!(hit.a > 0 && hit.r > 0);

    let encoded = encode(&doc);
    let decoded = decode(&encoded).unwrap();
    assert_documents_equal(&doc, &decoded);
    assert_eq!(decode(&encode(&decoded)).unwrap().next_layer_id(), 6);
    assert_eq!(encode(&decoded), encoded, "encoding must be canonical");

    // An optional (non-critical) unknown extension round-trips verbatim.
    assert_eq!(
        decoded.extensions(),
        &[ExtensionBlock {
            tag: 0x5151,
            data: b"ext".to_vec()
        }]
    );
    assert_eq!(
        decoded.layer(ids.ink).unwrap().extensions(),
        &[ExtensionBlock {
            tag: 0x1234,
            data: vec![1, 2, 3, 4, 5]
        }]
    );
}

#[test]
fn malformed_and_unsupported_projects_are_rejected() {
    let (doc, _) = build_sample();
    let valid = encode(&doc);

    // Bad magic.
    let mut bytes = valid.clone();
    bytes[0] ^= 0x01;
    resign(&mut bytes);
    assert_decode_err(&bytes, FormatError::BadMagic);

    // Unsupported versions and flags.
    let mut bytes = valid.clone();
    bytes[8..10].copy_from_slice(&2u16.to_le_bytes());
    resign(&mut bytes);
    assert_decode_err(
        &bytes,
        FormatError::UnsupportedVersion { major: 2, minor: 0 },
    );
    let mut bytes = valid.clone();
    bytes[10..12].copy_from_slice(&1u16.to_le_bytes());
    resign(&mut bytes);
    assert_decode_err(
        &bytes,
        FormatError::UnsupportedVersion { major: 1, minor: 1 },
    );
    let mut bytes = valid.clone();
    bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
    resign(&mut bytes);
    assert_decode_err(&bytes, FormatError::UnsupportedFlags);

    // Checksum corruption.
    let mut bytes = valid.clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    assert_decode_err(&bytes, FormatError::ChecksumMismatch);

    // Oversized dimensions and root count declarations.
    let mut bytes = valid.clone();
    bytes[16..20].copy_from_slice(&(MAX_DIMENSION + 1).to_le_bytes());
    resign(&mut bytes);
    assert_decode_err(&bytes, FormatError::LimitExceeded("dimensions"));
    let mut bytes = valid.clone();
    bytes[32..36].copy_from_slice(&1_000_000u32.to_le_bytes());
    resign(&mut bytes);
    assert_decode_err(&bytes, FormatError::LimitExceeded("root layer count"));

    // Invalid next layer id (not greater than the largest layer id).
    let mut bytes = valid.clone();
    bytes[24..32].copy_from_slice(&1u64.to_le_bytes());
    resign(&mut bytes);
    assert_decode_err(
        &bytes,
        FormatError::Document(DocumentError::InvalidNextLayerId),
    );

    // Declared name length beyond the limit (first root layer starts at 36).
    let mut bytes = valid.clone();
    bytes[48..50].copy_from_slice(&0xFFFFu16.to_le_bytes());
    resign(&mut bytes);
    assert_decode_err(&bytes, FormatError::LimitExceeded("layer name"));

    // Critical extension must be rejected, not silently ignored.
    let mut bytes = valid.clone();
    let ext_pos = find_subslice(
        &bytes,
        &[0x51, 0x51, 0x00, 0x00, 3, 0, 0, 0, b'e', b'x', b't'],
    );
    bytes[ext_pos + 3] |= 0x80;
    resign(&mut bytes);
    assert_decode_err(
        &bytes,
        FormatError::UnsupportedCriticalExtension(0x8000_5151),
    );

    // Explicit lower byte limit.
    let mut limits = ParseLimits::default();
    limits.max_bytes = 16;
    assert_decode_limits_err(&valid, &limits, FormatError::TooLarge { limit: 16 });
}

#[test]
fn tile_level_bad_encoding_and_duplicates_are_rejected() {
    let (doc, _) = tile_fixture();
    let valid = encode(&doc);
    let pixel_index = (5 * 128 + 5) * 4;
    let found = find_subslice(&valid, &[1, 2, 3, 255]);
    let tile_data_start = found - pixel_index;
    assert_eq!(valid[tile_data_start + pixel_index], 1);
    // Encoding byte sits 5 bytes before tile payload (tx, ty, enc, len[4]).
    let encoding_offset = tile_data_start - 5;
    let mut bytes = valid.clone();
    bytes[encoding_offset] = 9;
    resign(&mut bytes);
    assert_decode_err(&bytes, FormatError::UnsupportedTileEncoding(9));

    // Truncated tile payload with a valid trailing checksum.
    let truncated = truncate_resigned(&valid, tile_data_start + 100);
    assert_decode_err(&truncated, FormatError::Truncated);

    // Duplicate tile coordinate: append a copy of the tile record and bump
    // the layer's tile count.
    let content_end = valid.len() - 4;
    let doc_extensions_offset = content_end - 2;
    let record_start = tile_data_start - 9;
    let record_end = tile_data_start + (128 * 128 * 4);
    assert!(record_end <= doc_extensions_offset);
    let mut content = valid[..doc_extensions_offset].to_vec();
    content.extend_from_slice(&valid[record_start..record_end]);
    content.extend_from_slice(&valid[doc_extensions_offset..content_end]);
    let tile_count_offset = record_start - 4;
    content[tile_count_offset..tile_count_offset + 4].copy_from_slice(&2u32.to_le_bytes());
    let mut bytes = content;
    let checksum = crc32(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    assert_decode_err(
        &bytes,
        FormatError::DuplicateTile(delima_paint::TileCoord::new(0, 0)),
    );
}

#[test]
fn every_truncation_prefix_is_rejected_without_panicking() {
    let mut doc = Document::new(16, 16).unwrap();
    doc.edit(|d| d.create_paint_layer("Ink", None)).unwrap();
    let valid = encode(&doc);
    for len in 0..valid.len() {
        assert!(decode(&valid[..len]).is_err(), "prefix {len} must be rejected");
    }
    // Structural truncation with a valid trailing checksum.
    for cut in [1usize, 5, 20, valid.len() - 4 - 1] {
        let content_len = (valid.len() - 4).saturating_sub(cut);
        let bytes = truncate_resigned(&valid, content_len);
        assert!(decode(&bytes).is_err());
    }

    let (tile_doc, _) = tile_fixture();
    let tile_bytes = encode(&tile_doc);
    let pixel_start = find_subslice(&tile_bytes, &[1, 2, 3, 255]);
    for cut in [1usize, 10, 1000] {
        let bytes = truncate_resigned(&tile_bytes, pixel_start + cut);
        assert_decode_err(&bytes, FormatError::Truncated);
    }
}

#[test]
fn atomic_save_load_and_failed_save_preserves_existing_file() {
    let dir = TempDir::new("atomic");
    let path = dir.path().join("project.delimapaint");
    let (doc, _) = build_sample();
    save_project(&path, &doc).unwrap();
    let loaded = load_project(&path).unwrap();
    assert_documents_equal(&doc, &loaded);

    let entries = || -> Vec<String> {
        fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    assert_eq!(entries(), vec!["project.delimapaint".to_owned()]);

    let original = fs::read(&path).unwrap();
    let mut other = Document::new(64, 64).unwrap();
    let layer = other.edit(|d| d.create_paint_layer("Other", None)).unwrap();
    other
        .edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &brush(Rgba8::new(9, 8, 7, 255), 1.0, 1.0),
                &[sample(3.5, 3.5, 1.0)],
            )
        })
        .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let original_perms = fs::metadata(dir.path()).unwrap().permissions();
        let mut readonly = original_perms.clone();
        readonly.set_mode(0o555);
        fs::set_permissions(dir.path(), readonly).unwrap();
        let result = save_project(&path, &other);
        fs::set_permissions(dir.path(), original_perms).unwrap();
        assert!(result.is_err(), "read-only directory must fail the save");
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(entries(), vec!["project.delimapaint".to_owned()]);
        assert_documents_equal(&load_project(&path).unwrap(), &doc);
    }

    // Saving over an existing directory fails and cleans its temp file.
    let dir_target = dir.path().join("as_directory");
    fs::create_dir(&dir_target).unwrap();
    assert!(save_project(&dir_target, &other).is_err());
    assert!(dir_target.is_dir());
    assert!(!entries()
        .iter()
        .any(|name| name.contains(".tmp-")));

    // Missing parent directory fails without creating anything.
    let missing = dir.path().join("missing").join("project.delimapaint");
    assert!(save_project(&missing, &other).is_err());
    assert!(!missing.exists());
}

#[test]
fn failed_load_keeps_current_document_and_history() {
    let dir = TempDir::new("replace");
    let mut current = Document::new(64, 48).unwrap();
    let layer = current.edit(|d| d.create_paint_layer("Current", None)).unwrap();
    current
        .edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &brush(Rgba8::new(10, 20, 30, 255), 1.0, 1.0),
                &[sample(8.5, 8.5, 1.0)],
            )
        })
        .unwrap();
    let before_width = current.width();
    let before_height = current.height();
    let before_roots = current.root_layers().to_vec();
    let before_pixel = current.pixel(layer, 8, 8);
    let before_depth = current.undo_depth();

    let bad_path = dir.path().join("broken.delimapaint");
    let valid = encode(&current);
    fs::write(&bad_path, &valid[..valid.len() - 12]).unwrap();
    let error = current.replace_from_file(&bad_path).unwrap_err();
    assert!(matches!(error, StorageError::Format(_)));
    assert_eq!(current.width(), before_width);
    assert_eq!(current.height(), before_height);
    assert_eq!(current.root_layers(), before_roots.as_slice());
    assert_eq!(current.pixel(layer, 8, 8), before_pixel);
    assert_eq!(current.undo_depth(), before_depth);

    // A malformed file larger than the limit is rejected before parsing.
    let huge = dir.path().join("huge.delimapaint");
    File::create(&huge)
        .unwrap()
        .set_len(MAX_PROJECT_BYTES as u64 + 1)
        .unwrap();
    let error = current.replace_from_file(&huge).unwrap_err();
    assert!(matches!(error, StorageError::TooLarge { .. }));
    assert_eq!(current.width(), before_width);

    // A valid file replaces the document and resets history.
    let replacement_path = dir.path().join("replacement.delimapaint");
    let mut replacement = Document::new(32, 24).unwrap();
    let new_layer = replacement
        .edit(|d| d.create_paint_layer("Replacement", None))
        .unwrap();
    save_project(&replacement_path, &replacement).unwrap();
    current.replace_from_file(&replacement_path).unwrap();
    assert_eq!(current.width(), 32);
    assert_eq!(current.height(), 24);
    assert_eq!(current.root_layers(), &[new_layer]);
    assert!(!current.can_undo());
}

#[test]
fn drafts_recover_without_touching_source_project() {
    let dir = TempDir::new("drafts");
    let drafts_root = dir.path().join("draft-store");
    let store = DraftStore::new(&drafts_root);
    let source_image = dir.path().join("source.png");
    fs::write(&source_image, b"original source image bytes").unwrap();
    let project_path = dir.path().join("painting.delimapaint");

    let (saved_doc, _) = build_sample();
    save_project(&project_path, &saved_doc).unwrap();
    let project_before = fs::read(&project_path).unwrap();
    let source_before = fs::read(&source_image).unwrap();

    // Modify a document in memory and write a draft keyed by the project path.
    let mut modified = build_sample().0;
    let layer = modified
        .edit(|d| d.create_paint_layer("Unsaved", None))
        .unwrap();
    modified
        .edit(|d| {
            apply_stroke(
                d,
                layer,
                StrokeMode::Paint,
                &brush(Rgba8::new(0, 255, 0, 200), 2.0, 1.0),
                &[sample(30.5, 30.5, 0.7)],
            )
        })
        .unwrap();

    let key = draft_key_for_path(&project_path);
    let info = store
        .write(&key, Some(&project_path), &modified)
        .unwrap();
    assert_eq!(info.key, key);
    assert_eq!(info.source_path.as_deref(), Some(project_path.as_path()));
    assert!(info.saved_at_ms > 0);

    // Draft writes are separate from the source project and source image.
    assert_eq!(fs::read(&project_path).unwrap(), project_before);
    assert_eq!(fs::read(&source_image).unwrap(), source_before);
    assert!(drafts_root.join(format!("{key}.dlmdraft")).is_file());

    let listed = store.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, key);
    assert_eq!(listed[0].source_path.as_deref(), Some(project_path.as_path()));

    let record = store.read(&key).unwrap();
    assert_eq!(record.info.source_path.as_deref(), Some(project_path.as_path()));
    assert_documents_equal(&record.document, &modified);
    // The saved project file still holds the pre-draft document.
    assert_documents_equal(&load_project(&project_path).unwrap(), &saved_doc);

    // Recover into a live document only via explicit replacement/save.
    let mut live = load_project(&project_path).unwrap();
    live.replace_from_file(&project_path).unwrap();
    assert_documents_equal(&live, &saved_doc);
    let recovered = record.document;
    save_project(&project_path, &recovered).unwrap();
    assert_documents_equal(&load_project(&project_path).unwrap(), &recovered);
    assert_eq!(fs::read(&source_image).unwrap(), source_before);

    assert!(store.remove(&key).unwrap());
    assert!(!store.remove(&key).unwrap());
    assert!(store.list().unwrap().is_empty());
    assert!(store.read(&key).is_err());
}

#[test]
fn draft_keys_corruption_limits_and_failed_writes() {
    let dir = TempDir::new("draft-errors");
    let store = DraftStore::new(dir.path().join("drafts"));
    let (doc, _) = build_sample();
    let key = "valid-key_1";

    for bad in ["", "../escape", "a/b", "with space", &"x".repeat(65)] {
        assert!(matches!(
            store.write(bad, None, &doc),
            Err(StorageError::InvalidDraftKey)
        ));
        assert!(matches!(
            store.path_for(bad),
            Err(StorageError::InvalidDraftKey)
        ));
    }

    store.write(key, None, &doc).unwrap();
    let path = store.path_for(key).unwrap();

    // Corrupt checksum.
    let original = fs::read(&path).unwrap();
    let mut corrupted = original.clone();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0x01;
    fs::write(&path, &corrupted).unwrap();
    assert!(matches!(
        store.read(key),
        Err(StorageError::DraftChecksumMismatch)
    ));

    // Truncated envelope with a valid checksum still fails structurally.
    let content = &original[..original.len() - 4 - 10];
    let mut truncated = content.to_vec();
    truncated.extend_from_slice(&crc32(content).to_le_bytes());
    fs::write(&path, &truncated).unwrap();
    assert!(matches!(store.read(key), Err(StorageError::InvalidDraft(_))));

    // Corrupt drafts are skipped by list; valid sibling still lists.
    store.write("other", None, &doc).unwrap();
    let listed = store.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, "other");

    // Oversized draft files are rejected from metadata before reading.
    let oversized = store.path_for("oversized").unwrap();
    File::create(&oversized)
        .unwrap()
        .set_len(MAX_DRAFT_BYTES as u64 + 1)
        .unwrap();
    assert!(matches!(
        store.read("oversized"),
        Err(StorageError::TooLarge { .. })
    ));
    assert_eq!(store.list().unwrap().len(), 1);

    // Draft parse limits apply to the embedded project payload.
    let mut limits = ParseLimits::default();
    limits.max_bytes = 8;
    assert!(matches!(
        store.read_with_limits("other", &limits),
        Err(StorageError::Format(FormatError::TooLarge { .. }))
    ));

    // Root path occupied by a regular file fails cleanly.
    let blocked_root = dir.path().join("blocked");
    fs::write(&blocked_root, b"not a directory").unwrap();
    let blocked = DraftStore::new(&blocked_root);
    assert!(blocked.write("key", None, &doc).is_err());
    assert_eq!(fs::read(&blocked_root).unwrap(), b"not a directory");
}
