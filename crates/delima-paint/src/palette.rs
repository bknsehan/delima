//! Named colour palettes: built-in templates plus user-created palettes.
//!
//! `PaletteSet` is GTK-free. Built-in templates are read-only and always
//! present; user palettes are created, renamed, deleted and edited in memory
//! and persist as a single text file on the app's data root (see
//! [`default_store_path`]). A palette is a name plus an ordered list of
//! straight RGBA8 swatches; order is the order the swatches are shown in.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::pixel::Rgba8;
use crate::storage::{StorageError, read_bounded_file, write_atomic};

/// One built-in palette template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaletteTemplate {
    pub name: &'static str,
    pub colors: &'static [Rgba8],
}

const fn rgb(r: u8, g: u8, b: u8) -> Rgba8 {
    Rgba8::new(r, g, b, 255)
}

/// The six shipped templates, in display order.
pub const PALETTE_TEMPLATES: [PaletteTemplate; 6] = [
    PaletteTemplate {
        name: "Essentials",
        colors: &[
            rgb(0, 0, 0),
            rgb(45, 47, 54),
            rgb(140, 142, 148),
            rgb(255, 255, 255),
            rgb(245, 205, 175),
            rgb(225, 45, 55),
            rgb(35, 120, 235),
            rgb(245, 175, 25),
        ],
    },
    PaletteTemplate {
        name: "Skin & Portrait",
        colors: &[
            rgb(250, 225, 205),
            rgb(240, 195, 170),
            rgb(225, 165, 130),
            rgb(195, 130, 95),
            rgb(135, 80, 55),
            rgb(220, 100, 110),
            rgb(120, 60, 80),
            rgb(255, 245, 235),
        ],
    },
    PaletteTemplate {
        name: "Manga & Inking",
        colors: &[
            rgb(0, 0, 0),
            rgb(50, 50, 55),
            rgb(125, 125, 130),
            rgb(200, 200, 205),
            rgb(255, 255, 255),
            rgb(65, 140, 240),
            rgb(105, 65, 40),
            rgb(215, 35, 45),
        ],
    },
    PaletteTemplate {
        name: "Landscape & Nature",
        colors: &[
            rgb(90, 175, 245),
            rgb(205, 225, 240),
            rgb(45, 145, 65),
            rgb(25, 85, 40),
            rgb(140, 90, 50),
            rgb(85, 75, 70),
            rgb(255, 220, 100),
            rgb(240, 110, 75),
        ],
    },
    PaletteTemplate {
        name: "Anime & Cel",
        colors: &[
            rgb(30, 25, 45),
            rgb(85, 70, 140),
            rgb(255, 215, 190),
            rgb(40, 205, 215),
            rgb(240, 75, 150),
            rgb(250, 220, 50),
            rgb(50, 205, 100),
            rgb(255, 255, 255),
        ],
    },
    PaletteTemplate {
        name: "Pastel Tones",
        colors: &[
            rgb(255, 190, 205),
            rgb(215, 190, 245),
            rgb(180, 235, 215),
            rgb(185, 215, 250),
            rgb(255, 240, 180),
            rgb(255, 210, 185),
            rgb(245, 240, 230),
            rgb(200, 175, 190),
        ],
    },
];

/// Largest accepted palettes file (bounds the read before parsing).
pub const MAX_PALETTE_FILE_BYTES: usize = 64 * 1024;
/// Most swatches one palette may hold.
pub const MAX_SWATCHES: usize = 64;
/// Longest palette name, in bytes.
pub const MAX_NAME_BYTES: usize = 40;
/// Most user palettes kept.
pub const MAX_USER_PALETTES: usize = 64;

const FILE_MAGIC: &str = "#DLMPALETTE v1";

/// A palette's colours in display order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Palette {
    pub name: String,
    pub colors: Vec<Rgba8>,
}

impl Palette {
    #[must_use]
    pub fn new(name: impl Into<String>, colors: impl IntoIterator<Item = Rgba8>) -> Self {
        Self {
            name: name.into(),
            colors: colors.into_iter().collect(),
        }
    }
}

/// Which palette a [`PaletteSet`] operation addressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteRef {
    Template(usize),
    User(usize),
}

/// Everything that can go wrong while editing or persisting palettes.
#[derive(Debug, PartialEq, Eq)]
pub enum PaletteError {
    InvalidName,
    DuplicateName,
    PaletteFull,
    SwatchLimit,
    ReadOnly,
    NotFound,
    Corrupt,
    Storage(String),
}

impl From<StorageError> for PaletteError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error.to_string())
    }
}

impl From<std::io::Error> for PaletteError {
    fn from(error: std::io::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

impl fmt::Display for PaletteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::InvalidName => "Palette names are 1–40 bytes.",
            Self::DuplicateName => "A palette with that name already exists.",
            Self::PaletteFull => "No more user palettes can be added.",
            Self::SwatchLimit => "This palette holds as many colours as it can.",
            Self::ReadOnly => "Built-in palettes cannot be changed; save a copy instead.",
            Self::NotFound => "That palette no longer exists.",
            Self::Corrupt => "The saved palettes file is not valid.",
            Self::Storage(error) => return write!(f, "{error}"),
        };
        f.write_str(text)
    }
}

impl std::error::Error for PaletteError {}

/// Built-in templates plus the user's own palettes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaletteSet {
    users: Vec<Palette>,
}

impl PaletteSet {
    /// The set with built-in templates only.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Total number of palettes, templates first.
    #[must_use]
    pub fn len(&self) -> usize {
        PALETTE_TEMPLATES.len() + self.users.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Palette at `index`; templates come before user palettes.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<PaletteRef> {
        let templates = PALETTE_TEMPLATES.len();
        if index < templates {
            Some(PaletteRef::Template(index))
        } else if index - templates < self.users.len() {
            Some(PaletteRef::User(index - templates))
        } else {
            None
        }
    }

    /// Position of the first user palette, if any.
    #[must_use]
    pub fn first_user_index(&self) -> Option<usize> {
        (!self.users.is_empty()).then(|| PALETTE_TEMPLATES.len())
    }

    /// Name of the addressed palette.
    #[must_use]
    pub fn name(&self, palette: PaletteRef) -> Option<&str> {
        match palette {
            PaletteRef::Template(index) => PALETTE_TEMPLATES.get(index).map(|t| t.name),
            PaletteRef::User(index) => self.users.get(index).map(|p| p.name.as_str()),
        }
    }

    /// Swatches of the addressed palette.
    #[must_use]
    pub fn colors(&self, palette: PaletteRef) -> Option<&[Rgba8]> {
        match palette {
            PaletteRef::Template(index) => PALETTE_TEMPLATES.get(index).map(|t| t.colors),
            PaletteRef::User(index) => self.users.get(index).map(|p| p.colors.as_slice()),
        }
    }

    /// `true` for the shipped templates, which cannot be edited.
    #[must_use]
    pub fn is_read_only(&self, palette: PaletteRef) -> bool {
        matches!(palette, PaletteRef::Template(_))
    }

    /// The user's palettes in order.
    #[must_use]
    pub fn user_palettes(&self) -> &[Palette] {
        &self.users
    }

    /// Adds an empty user palette named `name` and returns it.
    pub fn create(&mut self, name: &str) -> Result<PaletteRef, PaletteError> {
        self.check_name(name, None)?;
        if self.users.len() >= MAX_USER_PALETTES {
            return Err(PaletteError::PaletteFull);
        }
        self.users.push(Palette {
            name: name.trim().to_owned(),
            colors: Vec::new(),
        });
        Ok(PaletteRef::User(self.users.len() - 1))
    }

    /// Adds a user palette holding `colors` (a copy of a template).
    pub fn create_with(
        &mut self,
        name: &str,
        colors: impl IntoIterator<Item = Rgba8>,
    ) -> Result<PaletteRef, PaletteError> {
        let palette = self.create(name)?;
        let PaletteRef::User(index) = palette else {
            unreachable!("create returns a user palette");
        };
        self.users[index].colors = colors.into_iter().collect();
        Ok(palette)
    }

    /// Renames a user palette.
    pub fn rename(&mut self, palette: PaletteRef, name: &str) -> Result<(), PaletteError> {
        let index = self.user_index(palette)?;
        self.check_name(name, Some(index))?;
        self.users[index].name = name.trim().to_owned();
        Ok(())
    }

    /// Removes a user palette.
    #[must_use]
    pub fn delete(&mut self, palette: PaletteRef) -> Result<(), PaletteError> {
        let index = self.user_index(palette)?;
        self.users.remove(index);
        Ok(())
    }

    /// Appends `color` to a user palette. Duplicates are allowed: a palette
    /// may hold the same colour in several places if the user puts it there.
    pub fn add_color(&mut self, palette: PaletteRef, color: Rgba8) -> Result<(), PaletteError> {
        let index = self.user_index(palette)?;
        if self.users[index].colors.len() >= MAX_SWATCHES {
            return Err(PaletteError::SwatchLimit);
        }
        self.users[index].colors.push(color);
        Ok(())
    }

    /// Removes the swatch at `swatch`.
    pub fn remove_color(&mut self, palette: PaletteRef, swatch: usize) -> Result<(), PaletteError> {
        let index = self.user_index(palette)?;
        if swatch >= self.users[index].colors.len() {
            return Err(PaletteError::NotFound);
        }
        self.users[index].colors.remove(swatch);
        Ok(())
    }

    /// Moves the swatch at `from` so it sits at `to` (both in list positions
    /// before the move).
    pub fn move_color(
        &mut self,
        palette: PaletteRef,
        from: usize,
        to: usize,
    ) -> Result<(), PaletteError> {
        let index = self.user_index(palette)?;
        let colors = &mut self.users[index].colors;
        if from >= colors.len() || to >= colors.len() || from == to {
            return Err(PaletteError::NotFound);
        }
        let color = colors.remove(from);
        colors.insert(to, color);
        Ok(())
    }

    fn user_index(&self, palette: PaletteRef) -> Result<usize, PaletteError> {
        match palette {
            PaletteRef::Template(_) => Err(PaletteError::ReadOnly),
            PaletteRef::User(index) if index < self.users.len() => Ok(index),
            PaletteRef::User(_) => Err(PaletteError::NotFound),
        }
    }

    fn check_name(&self, name: &str, self_index: Option<usize>) -> Result<(), PaletteError> {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.len() > MAX_NAME_BYTES
            || name.lines().count() != 1
        {
            return Err(PaletteError::InvalidName);
        }
        let taken = self
            .users
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != self_index)
            .any(|(_, palette)| palette.name == trimmed)
            || PALETTE_TEMPLATES
                .iter()
                .any(|template| template.name == trimmed);
        if taken {
            return Err(PaletteError::DuplicateName);
        }
        Ok(())
    }

    // ---------------------------------------------------------- persistence

    /// Serializes the user palettes (templates are not stored).
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = String::from(FILE_MAGIC);
        for palette in &self.users {
            out.push('\n');
            out.push_str(&palette.name);
            out.push(':');
            for color in &palette.colors {
                out.push_str(&format!("{:02x}{:02x}{:02x}", color.r, color.g, color.b));
                if color.a != 255 {
                    out.push_str(&format!("{:02x}", color.a));
                }
                out.push(' ');
            }
        }
        out.push('\n');
        out.into_bytes()
    }

    /// Parses the output of [`encode`](Self::encode). A file whose magic line
    /// is missing is rejected whole rather than partially loaded.
    pub fn decode(bytes: &[u8]) -> Result<Self, PaletteError> {
        let text = std::str::from_utf8(bytes).map_err(|_| PaletteError::Corrupt)?;
        let mut lines = text.lines();
        if lines.next() != Some(FILE_MAGIC) {
            return Err(PaletteError::Corrupt);
        }
        let mut set = Self::new();
        for (line_no, line) in lines.enumerate() {
            if line.is_empty() {
                continue;
            }
            let mut parts = line.splitn(2, ':');
            let name = parts.next().ok_or(PaletteError::Corrupt)?;
            let body = parts.next().ok_or(PaletteError::Corrupt)?;
            let colors = body
                .split(' ')
                .filter(|token| !token.is_empty())
                .map(|token| parse_hex_color(token).ok_or(PaletteError::Corrupt))
                .collect::<Result<Vec<_>, _>>()?;
            if line_no >= MAX_USER_PALETTES || colors.len() > MAX_SWATCHES {
                return Err(PaletteError::Corrupt);
            }
            set.users.push(Palette {
                name: name.to_owned(),
                colors,
            });
        }
        Ok(set)
    }

    /// Replaces the user palettes from `path`. A missing file leaves the
    /// built-ins; an unreadable or corrupt file is an error.
    pub fn load(path: &Path) -> Result<Self, PaletteError> {
        match read_bounded_file(path, MAX_PALETTE_FILE_BYTES) {
            Ok(bytes) => Self::decode(&bytes),
            Err(StorageError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(Self::new())
            }
            Err(error) => Err(PaletteError::from(error)),
        }
    }

    /// Atomically writes the user palettes to `path`, creating the directory.
    pub fn save(&self, path: &Path) -> Result<(), PaletteError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        write_atomic(path, &self.encode())?;
        Ok(())
    }
}

fn parse_hex_color(token: &str) -> Option<Rgba8> {
    let (rgb, alpha) = match token.len() {
        6 => (token, None),
        8 => (&token[..6], Some(&token[6..])),
        _ => return None,
    };
    let nibble = |c: char| c.to_digit(16);
    let mut out = Vec::with_capacity(4);
    let mut rest = rgb.chars().chain(alpha.unwrap_or("").chars());
    while let Some(hi) = rest.next() {
        let lo = rest.next()?;
        out.push((nibble(hi)? << 4 | nibble(lo)?) as u8);
    }
    if out.len() == 3 {
        out.push(255);
    }
    let [r, g, b, a] = out.as_slice() else {
        return None;
    };
    Some(Rgba8::new(*r, *g, *b, *a))
}

/// Default palettes file (`$XDG_DATA_HOME/delima-paint/palettes.txt`) on the
/// same data root as the recovery drafts.
#[must_use]
pub fn default_store_path() -> PathBuf {
    crate::model::default_draft_root()
        .parent()
        .expect("draft root has a parent")
        .join("palettes.txt")
}
