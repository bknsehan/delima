//! User palettes: templates, editing, and persistence across a restart.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use delima_paint::palette::{
    MAX_SWATCHES, PALETTE_TEMPLATES, PaletteRef, PaletteSet, default_store_path,
};
use delima_paint::Rgba8;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(label: &str) -> PathBuf {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "delima-paint-palette-{label}-{}-{seq}",
        std::process::id()
    ))
}

const RED: Rgba8 = Rgba8::new(255, 0, 0, 255);
const BLUE: Rgba8 = Rgba8::new(0, 0, 255, 255);
const HALF_GREEN: Rgba8 = Rgba8::new(0, 255, 0, 128);

#[test]
fn six_templates_are_present_and_read_only() {
    let mut set = PaletteSet::new();
    assert_eq!(set.len(), 6);
    let names: Vec<&str> = PALETTE_TEMPLATES.iter().map(|t| t.name).collect();
    assert_eq!(
        names,
        ["Essentials", "Skin & Portrait", "Manga & Inking", "Landscape & Nature", "Anime & Cel", "Pastel Tones"]
    );
    for index in 0..set.len() {
        let palette = PaletteRef::Template(index);
        assert!(set.is_read_only(palette));
        assert!(set.colors(palette).is_some_and(|c| !c.is_empty()));
        assert_eq!(
            set.add_color(palette, RED),
            Err(delima_paint::palette::PaletteError::ReadOnly)
        );
        assert!(set.rename(palette, "Mine").is_err());
        assert!(set.delete(palette).is_err());
    }
    assert_eq!(
        set.colors(PaletteRef::Template(0)),
        Some(&[
            Rgba8::new(0, 0, 0, 255),
            Rgba8::new(45, 47, 54, 255),
            Rgba8::new(140, 142, 148, 255),
            Rgba8::new(255, 255, 255, 255),
            Rgba8::new(245, 205, 175, 255),
            Rgba8::new(225, 45, 55, 255),
            Rgba8::new(35, 120, 235, 255),
            Rgba8::new(245, 175, 25, 255),
        ][..])
    );
}

#[test]
fn user_palette_create_rename_add_remove_reorder_delete() {
    let mut set = PaletteSet::new();
    let mine = set.create("My Inks").unwrap();
    assert_eq!(mine, PaletteRef::User(0));
    assert_eq!(set.name(mine), Some("My Inks"));
    assert!(set.colors(mine).unwrap().is_empty());
    assert!(!set.is_read_only(mine));

    set.add_color(mine, RED).unwrap();
    set.add_color(mine, BLUE).unwrap();
    set.add_color(mine, HALF_GREEN).unwrap();
    assert_eq!(set.colors(mine), Some(&[RED, BLUE, HALF_GREEN][..]));

    set.move_color(mine, 2, 0).unwrap();
    assert_eq!(set.colors(mine), Some(&[HALF_GREEN, RED, BLUE][..]));
    assert_eq!(set.move_color(mine, 0, 5), Err(delima_paint::palette::PaletteError::NotFound));

    set.remove_color(mine, 1).unwrap();
    assert_eq!(set.colors(mine), Some(&[HALF_GREEN, BLUE][..]));
    assert_eq!(set.remove_color(mine, 9), Err(delima_paint::palette::PaletteError::NotFound));

    set.rename(mine, "Night Inks").unwrap();
    assert_eq!(set.name(mine), Some("Night Inks"));
    assert_eq!(set.len(), 7);

    set.delete(mine).unwrap();
    assert_eq!(set.len(), 6);
    assert_eq!(set.name(mine), None);
    assert!(set.add_color(mine, RED).is_err());
}

#[test]
fn names_are_validated_against_templates_and_each_other() {
    let mut set = PaletteSet::new();
    for bad in ["", "   ", "line one\nline two"] {
        assert_eq!(set.create(bad), Err(delima_paint::palette::PaletteError::InvalidName));
    }
    let long = "x".repeat(41);
    assert_eq!(set.create(&long), Err(delima_paint::palette::PaletteError::InvalidName));
    assert_eq!(set.create("Essentials"), Err(delima_paint::palette::PaletteError::DuplicateName));
    let first = set.create("Inks").unwrap();
    assert_eq!(set.create("Inks"), Err(delima_paint::palette::PaletteError::DuplicateName));
    // Renaming to its own name is allowed.
    set.rename(first, "Inks").unwrap();
    let second = set.create("Skins").unwrap();
    assert_eq!(set.rename(second, "Inks"), Err(delima_paint::palette::PaletteError::DuplicateName));
}

#[test]
fn user_palette_survives_save_and_load_with_order_and_alpha() {
    let path = temp_path("roundtrip");
    let _ = std::fs::remove_file(&path);
    let mut set = PaletteSet::new();
    let mine = set.create("Mine").unwrap();
    for color in [BLUE, HALF_GREEN, RED] {
        set.add_color(mine, color).unwrap();
    }
    let second = set.create("Second").unwrap();
    set.add_color(second, Rgba8::new(1, 2, 3, 4)).unwrap();
    set.save(&path).unwrap();

    // A "restart" is a fresh set loaded from the same file.
    let loaded = PaletteSet::load(&path).unwrap();
    assert_eq!(loaded, set);
    assert_eq!(loaded.len(), 8);
    assert_eq!(loaded.colors(PaletteRef::User(0)), Some(&[BLUE, HALF_GREEN, RED][..]));
    assert_eq!(loaded.colors(PaletteRef::User(1)), Some(&[Rgba8::new(1, 2, 3, 4)][..]));
    assert_eq!(loaded.name(PaletteRef::User(0)), Some("Mine"));
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn missing_corrupt_and_empty_files_are_handled() {
    let missing = temp_path("missing");
    let _ = std::fs::remove_file(&missing);
    let set = PaletteSet::load(&missing).unwrap();
    assert_eq!(set, PaletteSet::new());

    let corrupt = temp_path("corrupt");
    std::fs::write(&corrupt, b"not a palette file").unwrap();
    assert_eq!(PaletteSet::load(&corrupt), Err(delima_paint::palette::PaletteError::Corrupt));

    std::fs::write(&corrupt, b"#DLMPALETTE v1\nOnlyName").unwrap();
    assert_eq!(PaletteSet::load(&corrupt), Err(delima_paint::palette::PaletteError::Corrupt));

    // A swatch token of the wrong length is rejected rather than skipped.
    std::fs::write(&corrupt, b"#DLMPALETTE v1\nName:ff0000 ff00\n").unwrap();
    assert_eq!(PaletteSet::load(&corrupt), Err(delima_paint::palette::PaletteError::Corrupt));

    std::fs::write(&corrupt, b"#DLMPALETTE v1\n").unwrap();
    assert_eq!(PaletteSet::load(&corrupt).unwrap(), PaletteSet::new());
    std::fs::remove_file(&corrupt).unwrap();
}

#[test]
fn save_creates_the_directory_and_overwrites_atomically() {
    let dir = temp_path("nested");
    let path = dir.join("palettes.txt");
    let _ = std::fs::remove_dir_all(&dir);
    let mut set = PaletteSet::new();
    let mine = set.create("Mine").unwrap();
    set.add_color(mine, RED).unwrap();
    set.save(&path).unwrap();
    assert!(path.is_file());

    set.remove_color(mine, 0).unwrap();
    set.save(&path).unwrap();
    let loaded = PaletteSet::load(&path).unwrap();
    assert_eq!(loaded.colors(mine), Some(&[][..]));
    assert_eq!(loaded.name(mine), Some("Mine"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn swatch_limit_is_enforced() {
    let mut set = PaletteSet::new();
    let mine = set.create("Mine").unwrap();
    for _ in 0..MAX_SWATCHES {
        set.add_color(mine, RED).unwrap();
    }
    assert_eq!(
        set.add_color(mine, RED),
        Err(delima_paint::palette::PaletteError::SwatchLimit)
    );
    assert_eq!(set.colors(mine).map(<[Rgba8]>::len), Some(MAX_SWATCHES));
}

#[test]
fn default_store_path_sits_beside_the_draft_root() {
    let path = default_store_path();
    let drafts = delima_paint::model::default_draft_root();
    assert_eq!(path.parent(), drafts.parent());
    assert_eq!(path.file_name().and_then(|n| n.to_str()), Some("palettes.txt"));
    assert_ne!(path, drafts);
}
