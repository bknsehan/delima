//! Pure KMS logic: mode selection, multi-monitor layout, VT keys, capabilities.
//!
//! Everything here is a plain function over plain data. That is deliberate: the
//! decisions that most often go wrong on real hardware (which mode to pick, how
//! outputs are placed, whether a plane can be used) are exactly the ones that
//! cannot be exercised on a developer machine, so they are kept free of any
//! device handle and unit-tested directly.

use smithay::input::keyboard::{Keysym, keysyms};
use smithay::output::Mode;

/// One advertised KMS mode plus the flags that decide between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KmsMode {
    /// Resolution and refresh, as Smithay reports it to clients.
    pub mode: Mode,
    /// The connector marked this mode `DRM_MODE_TYPE_PREFERRED`.
    pub preferred: bool,
    /// Interlaced modes are only used when nothing progressive exists.
    pub interlaced: bool,
}

impl KmsMode {
    /// A progressive mode.
    #[must_use]
    pub fn progressive(size: (i32, i32), refresh_mhz: i32) -> Self {
        Self {
            mode: Mode {
                size: size.into(),
                refresh: refresh_mhz,
            },
            preferred: false,
            interlaced: false,
        }
    }

    /// An interlaced mode.
    #[must_use]
    pub fn interlaced(size: (i32, i32), refresh_mhz: i32) -> Self {
        Self {
            interlaced: true,
            ..Self::progressive(size, refresh_mhz)
        }
    }

    /// Marks this mode as the connector's preferred one.
    #[must_use]
    pub fn preferred(mut self) -> Self {
        self.preferred = true;
        self
    }

    /// Pixel count, used as the resolution tie-break.
    fn pixels(&self) -> i64 {
        i64::from(self.mode.size.w) * i64::from(self.mode.size.h)
    }
}

/// Converts a KMS `vrefresh` (millihertz) to whole hertz for logs.
#[must_use]
pub fn refresh_hz(refresh_mhz: i32) -> f32 {
    refresh_mhz as f32 / 1000.0
}

/// Picks the mode a connector should drive.
///
/// Rules, in order:
///
/// 1. Interlaced modes are dropped as soon as any progressive mode exists.
/// 2. A `PREFERRED` mode wins outright; among several, the fastest wins.
/// 3. Otherwise the largest resolution wins, and the fastest refresh breaks a
///    tie, so a 1920x1080@144 is preferred over a 1920x1080@60.
///
/// Returns `None` for an empty list, which is what a disconnected connector
/// reports.
#[must_use]
pub fn pick_mode(modes: &[KmsMode]) -> Option<KmsMode> {
    if modes.is_empty() {
        return None;
    }
    let progressive = modes.iter().any(|mode| !mode.interlaced);
    let candidates: Vec<&KmsMode> = modes
        .iter()
        .filter(|mode| !progressive || !mode.interlaced)
        .collect();

    let preferred: Vec<&KmsMode> = candidates.iter().copied().filter(|m| m.preferred).collect();
    let pool = if preferred.is_empty() {
        candidates
    } else {
        preferred
    };
    pool.into_iter()
        .max_by_key(|mode| (mode.pixels(), mode.mode.refresh))
        .copied()
}

/// Modes in the order a mode list should be registered on an output.
///
/// Best first, so a client that only looks at the first mode still gets the one
/// the compositor picked. Interlaced modes sink to the bottom but are kept: a
/// connector whose only modes are interlaced must still be usable.
#[must_use]
pub fn ordered_modes(modes: &[KmsMode]) -> Vec<KmsMode> {
    let mut ordered = modes.to_vec();
    ordered.sort_by_key(|mode| {
        (
            mode.interlaced,
            !mode.preferred,
            std::cmp::Reverse(mode.pixels()),
            std::cmp::Reverse(mode.mode.refresh),
        )
    });
    ordered
}

/// Placement of one output in the global logical space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    /// Index into the input list this placement came from.
    pub index: usize,
    /// Top-left corner in global logical coordinates.
    pub x: i32,
    /// Top-left corner in global logical coordinates.
    pub y: i32,
    /// Logical size.
    pub width: i32,
    /// Logical size.
    pub height: i32,
}

/// Places outputs side by side along `x`, never overlapping.
///
/// Each output's height only affects its own row: outputs are laid out at
/// `y = 0`, which is what makes the global space a simple horizontal strip and
/// keeps the workspace ring's `output_width` meaningful.
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub fn place_side_by_side(sizes: &[(i32, i32)]) -> Vec<Placed> {
    let mut placed = Vec::with_capacity(sizes.len());
    let mut x = 0i32;
    for (index, (width, height)) in sizes.iter().enumerate() {
        let width = (*width).max(1);
        let height = (*height).max(1);
        placed.push(Placed {
            index,
            x,
            y: 0,
            width,
            height,
        });
        x += width;
    }
    placed
}

/// Total width of a placed layout.
#[must_use]
pub fn layout_width(placed: &[Placed]) -> i32 {
    placed
        .iter()
        .map(|output| output.x + output.width)
        .max()
        .unwrap_or(0)
}

/// The largest output in a layout, which is what the workspace ring is sized to.
///
/// The workspace strip pans one output at a time, so a ring sized for the
/// *smallest* monitor would clip a window snapped to the right half of a larger
/// one.
#[must_use]
pub fn largest_output(placed: &[Placed]) -> (i32, i32) {
    placed
        .iter()
        .map(|output| (output.width, output.height))
        .max_by_key(|(width, height)| i64::from(*width) * i64::from(*height))
        .unwrap_or((1920, 1080))
}

/// True when no two placements overlap.
///
/// A debug assertion in the layout code and a test helper; a hotplug bug that
/// stacked two outputs would otherwise only show up as invisible windows.
#[must_use]
pub fn layout_is_disjoint(placed: &[Placed]) -> bool {
    placed.iter().enumerate().all(|(index, a)| {
        placed.iter().skip(index + 1).all(|b| {
            let ax1 = a.x + a.width;
            let ay1 = a.y + a.height;
            let bx1 = b.x + b.width;
            let by1 = b.y + b.height;
            a.x >= bx1 || b.x >= ax1 || a.y >= by1 || b.y >= ay1
        })
    })
}

/// One connector in a [`Layout`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutEntry {
    connector: String,
    size: (i32, i32),
    /// Saved logical position, or `None` for automatic side-by-side placement.
    position: Option<(i32, i32)>,
}

/// A live set of outputs, kept in a stable order across hotplugs.
///
/// Connector names are the key, so unplugging `HDMI-A-1` and plugging it back
/// in puts it where it was rather than at the end.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Layout {
    entries: Vec<LayoutEntry>,
}

impl Layout {
    /// Adds or resizes a connector and returns the resulting placements.
    ///
    /// `size` is the logical size the output should occupy.
    pub fn upsert(&mut self, connector: impl Into<String>, size: (i32, i32)) -> Vec<Placed> {
        let connector = connector.into();
        match self
            .entries
            .iter_mut()
            .find(|entry| entry.connector == connector)
        {
            Some(entry) => entry.size = size,
            None => self.entries.push(LayoutEntry {
                connector,
                size,
                position: None,
            }),
        }
        self.placements()
    }

    /// Sets (or clears) a connector's explicit logical position.
    pub fn set_position(&mut self, connector: &str, position: Option<(i32, i32)>) -> Vec<Placed> {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.connector == connector)
        {
            entry.position = position;
        }
        self.placements()
    }

    /// Removes a connector and returns the resulting placements.
    pub fn remove(&mut self, connector: &str) -> Vec<Placed> {
        self.entries.retain(|entry| entry.connector != connector);
        self.placements()
    }

    /// Current placements, in insertion order.
    ///
    /// An explicit position is honored verbatim; connectors without one are
    /// laid side by side after the rightmost explicit edge, so a saved layout
    /// and a freshly plugged monitor never overlap.
    #[must_use]
    pub fn placements(&self) -> Vec<Placed> {
        let mut placed = Vec::with_capacity(self.entries.len());
        let mut next_x = 0i32;
        for (index, entry) in self.entries.iter().enumerate() {
            let width = entry.size.0.max(1);
            let height = entry.size.1.max(1);
            let (x, y) = match entry.position {
                Some((x, y)) => {
                    next_x = next_x.max(x.saturating_add(width));
                    (x, y)
                }
                None => {
                    let x = next_x;
                    next_x = next_x.saturating_add(width);
                    (x, 0)
                }
            };
            placed.push(Placed {
                index,
                x,
                y,
                width,
                height,
            });
        }
        placed
    }

    /// Connector names in layout order.
    #[must_use]
    pub fn connectors(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.connector.as_str())
            .collect()
    }
}

/// The advertised mode matching a saved configuration.
///
/// A positive `refresh_mhz` must match exactly: a saved 143.981Hz entry must
/// never silently land on 60Hz. A zero refresh accepts any mode of that size
/// and picks the best one with [`pick_mode`].
#[must_use]
pub fn mode_for_request(
    modes: &[KmsMode],
    width: i32,
    height: i32,
    refresh_mhz: i32,
) -> Option<KmsMode> {
    let matching: Vec<KmsMode> = modes
        .iter()
        .filter(|mode| {
            mode.mode.size.w == width
                && mode.mode.size.h == height
                && (refresh_mhz <= 0 || mode.mode.refresh == refresh_mhz)
        })
        .copied()
        .collect();
    pick_mode(&matching)
}

/// The virtual terminal a `Ctrl+Alt+Fn` chord switches to.
///
/// Two spellings reach the compositor:
///
/// - the stock `evdev`/`pc+us` keymap translates `Ctrl+Alt+F1..F12` into
///   `XF86Switch_VT_1..12` (`0x1008_fe01..=0x1008_fe0c`) and consumes the
///   modifiers itself, so that keysym alone is enough;
/// - a layout that leaves the function keys raw still reports `F1..F12`, which
///   only counts while both modifiers are held.
///
/// Returns `None` otherwise, so an application receiving `Ctrl+Alt+F5` still
/// gets it when the compositor did not claim it.
#[must_use]
pub fn vt_for_chord(ctrl: bool, alt: bool, sym: Keysym) -> Option<i32> {
    // `modified_sym()` may already be the switch keysym with no modifiers
    // left in `ModifiersState`: XKB consumed them, so requiring `ctrl && alt`
    // here would drop every real `Ctrl+Alt+F2` on a stock keymap.
    if let Some(index) = match sym.raw() {
        keysyms::KEY_XF86Switch_VT_1 => Some(1),
        keysyms::KEY_XF86Switch_VT_2 => Some(2),
        keysyms::KEY_XF86Switch_VT_3 => Some(3),
        keysyms::KEY_XF86Switch_VT_4 => Some(4),
        keysyms::KEY_XF86Switch_VT_5 => Some(5),
        keysyms::KEY_XF86Switch_VT_6 => Some(6),
        keysyms::KEY_XF86Switch_VT_7 => Some(7),
        keysyms::KEY_XF86Switch_VT_8 => Some(8),
        keysyms::KEY_XF86Switch_VT_9 => Some(9),
        keysyms::KEY_XF86Switch_VT_10 => Some(10),
        keysyms::KEY_XF86Switch_VT_11 => Some(11),
        keysyms::KEY_XF86Switch_VT_12 => Some(12),
        _ => None,
    } {
        return Some(index);
    }
    if !ctrl || !alt {
        return None;
    }
    match sym.raw() {
        keysyms::KEY_F1 => Some(1),
        keysyms::KEY_F2 => Some(2),
        keysyms::KEY_F3 => Some(3),
        keysyms::KEY_F4 => Some(4),
        keysyms::KEY_F5 => Some(5),
        keysyms::KEY_F6 => Some(6),
        keysyms::KEY_F7 => Some(7),
        keysyms::KEY_F8 => Some(8),
        keysyms::KEY_F9 => Some(9),
        keysyms::KEY_F10 => Some(10),
        keysyms::KEY_F11 => Some(11),
        keysyms::KEY_F12 => Some(12),
        _ => None,
    }
}

/// The virtual terminal any of `syms` asks for.
///
/// The backend checks both `modified_sym()` and `raw_syms()`: the stock keymap
/// reports the switch keysym as the modified one, while a keymap that does not
/// bind `Ctrl+Alt+Fn` reports raw `F1..F12` with the modifiers still set.
#[must_use]
pub fn vt_for_syms(ctrl: bool, alt: bool, syms: impl IntoIterator<Item = Keysym>) -> Option<i32> {
    syms.into_iter()
        .find_map(|sym| vt_for_chord(ctrl, alt, sym))
}

/// What the DRM device and its planes can do, as one comparable record.
///
/// Logged at startup and on every hotplug, so a report of "the cursor flickers"
/// or "fullscreen games tear" can be checked against what the hardware actually
/// offered without guessing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HardwareCapabilities {
    /// The device accepted the atomic API (required for plane use).
    pub atomic: bool,
    /// At least one overlay plane is usable for direct scan-out.
    pub overlay_planes: usize,
    /// At least one cursor plane exists.
    pub cursor_planes: usize,
    /// The cursor plane accepts the negotiated format.
    pub hardware_cursor: bool,
    /// Client buffers can be scanned out without compositing.
    pub direct_scanout: bool,
    /// Number of shared format modifiers negotiated with KMS.
    pub modifiers: usize,
}

impl HardwareCapabilities {
    /// A one-line summary for the startup log.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "atomic={} overlay_planes={} cursor_planes={} hardware_cursor={} direct_scanout={} modifiers={}",
            self.atomic,
            self.overlay_planes,
            self.cursor_planes,
            self.hardware_cursor,
            self.direct_scanout,
            self.modifiers
        )
    }

    /// Whether the frame path can move the pointer without re-rendering.
    #[must_use]
    pub fn cursor_without_redraw(&self) -> bool {
        self.atomic && self.hardware_cursor
    }

    /// Whether an opaque fullscreen client can bypass composition.
    #[must_use]
    pub fn can_scanout_fullscreen(&self) -> bool {
        self.atomic && self.direct_scanout
    }
}

/// Derives the capability record from the device and plane facts.
#[must_use]
pub fn capabilities(
    atomic: bool,
    overlay_planes: usize,
    cursor_planes: usize,
    cursor_format_ok: bool,
    modifier_count: usize,
) -> HardwareCapabilities {
    HardwareCapabilities {
        atomic,
        overlay_planes,
        cursor_planes,
        // A cursor plane is only useful with the atomic API: legacy commits
        // move it through `set_cursor2`, which Smithay's compositor path does
        // not drive.
        hardware_cursor: atomic && cursor_planes > 0 && cursor_format_ok,
        // Direct scan-out needs atomic plane assignment and at least one plane
        // that is not the primary one; a single-plane device can still scan a
        // fullscreen client out on the primary plane, which `DrmCompositor`
        // handles without an overlay plane.
        direct_scanout: atomic,
        modifiers: modifier_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_mode_wins_over_a_larger_one() {
        let modes = [
            KmsMode::progressive((2560, 1440), 144_000),
            KmsMode::progressive((1920, 1080), 60_000).preferred(),
        ];
        let picked = pick_mode(&modes).expect("a mode");
        assert_eq!(picked.mode.size, (1920, 1080).into());
        assert!(picked.preferred);
    }

    #[test]
    fn interlaced_modes_lose_to_progressive_ones() {
        // A 1080i mode advertises more pixels than 1280x720, so only the
        // progressive filter can keep it from winning.
        let modes = [
            KmsMode::interlaced((1920, 1080), 60_000),
            KmsMode::progressive((1280, 720), 60_000),
        ];
        let picked = pick_mode(&modes).expect("a mode");
        assert!(!picked.interlaced);
        assert_eq!(picked.mode.size, (1280, 720).into());

        // With nothing progressive, an interlaced mode is still usable.
        let only_interlaced = [KmsMode::interlaced((1920, 1080), 50_000)];
        let picked = pick_mode(&only_interlaced).expect("a mode");
        assert!(picked.interlaced);
    }

    #[test]
    fn highest_refresh_breaks_a_resolution_tie() {
        let modes = [
            KmsMode::progressive((1920, 1080), 60_000),
            KmsMode::progressive((1920, 1080), 144_000),
            KmsMode::progressive((1280, 1024), 75_000),
        ];
        let picked = pick_mode(&modes).expect("a mode");
        assert_eq!(picked.mode.size, (1920, 1080).into());
        assert_eq!(picked.mode.refresh, 144_000);
    }

    #[test]
    fn larger_resolution_wins_without_a_preferred_flag() {
        let modes = [
            KmsMode::progressive((1280, 720), 240_000),
            KmsMode::progressive((1920, 1080), 60_000),
        ];
        let picked = pick_mode(&modes).expect("a mode");
        assert_eq!(picked.mode.size, (1920, 1080).into());
    }

    #[test]
    fn an_empty_mode_list_picks_nothing() {
        assert_eq!(pick_mode(&[]), None);
    }

    #[test]
    fn refresh_maps_millihertz_to_hertz() {
        assert!((refresh_hz(60_000) - 60.0).abs() < f32::EPSILON);
        assert!((refresh_hz(143_981) - 143.981).abs() < 0.001);
        assert!((refresh_hz(59_940) - 59.94).abs() < 0.001);
    }

    #[test]
    fn ordered_modes_put_the_best_first_and_keep_everything() {
        let modes = [
            KmsMode::interlaced((1920, 1080), 60_000),
            KmsMode::progressive((1280, 720), 60_000),
            KmsMode::progressive((1920, 1080), 60_000).preferred(),
            KmsMode::progressive((1920, 1080), 144_000),
        ];
        let ordered = ordered_modes(&modes);
        assert_eq!(ordered.len(), modes.len());
        assert!(ordered[0].preferred);
        assert!(!ordered[1].interlaced);
        assert_eq!(ordered[1].mode.refresh, 144_000);
        assert!(ordered.last().expect("last").interlaced);
    }

    #[test]
    fn outputs_are_placed_side_by_side_without_overlap() {
        let placed = place_side_by_side(&[(1920, 1080), (1280, 1024), (2560, 1440)]);
        assert_eq!(placed.len(), 3);
        assert_eq!((placed[0].x, placed[0].y), (0, 0));
        assert_eq!(placed[1].x, 1920);
        assert_eq!(placed[2].x, 1920 + 1280);
        assert!(layout_is_disjoint(&placed));
        assert_eq!(layout_width(&placed), 1920 + 1280 + 2560);
    }

    #[test]
    fn a_degenerate_output_still_gets_a_positive_size() {
        let placed = place_side_by_side(&[(0, 0), (1280, 720)]);
        assert_eq!((placed[0].width, placed[0].height), (1, 1));
        assert_eq!(placed[1].x, 1);
        assert!(layout_is_disjoint(&placed));
    }

    #[test]
    fn the_largest_output_sizes_the_workspace_ring() {
        let placed = place_side_by_side(&[(1366, 768), (1920, 1080)]);
        assert_eq!(largest_output(&placed), (1920, 1080));
        assert_eq!(largest_output(&[]), (1920, 1080));
    }

    #[test]
    fn hotplug_add_and_remove_recomputes_the_layout() {
        let mut layout = Layout::default();
        assert!(layout.connectors().is_empty());

        let placed = layout.upsert("DP-1", (1920, 1080));
        assert_eq!(placed.len(), 1);
        assert_eq!(layout.connectors(), vec!["DP-1"]);

        // Adding a second monitor pushes it to the right of the first.
        let placed = layout.upsert("HDMI-A-1", (1280, 1024));
        assert_eq!(placed.len(), 2);
        assert_eq!(placed[1].x, 1920);
        assert!(layout_is_disjoint(&placed));

        // Re-plugging the same connector keeps its slot instead of appending.
        let placed = layout.upsert("DP-1", (2560, 1440));
        assert_eq!(layout.connectors().len(), 2);
        assert_eq!(layout.connectors(), vec!["DP-1", "HDMI-A-1"]);
        assert_eq!(placed[1].x, 2560);

        // Unplugging the left monitor slides the right one back to zero.
        let placed = layout.remove("DP-1");
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].x, 0);
        assert_eq!(layout.connectors(), vec!["HDMI-A-1"]);

        // Removing everything leaves an empty, still-valid layout.
        assert!(layout.remove("HDMI-A-1").is_empty());
        assert!(layout.connectors().is_empty());
    }

    #[test]
    fn saved_positions_are_honored_and_auto_outputs_never_overlap() {
        let mut layout = Layout::default();
        layout.upsert("DP-1", (1920, 1080));
        layout.upsert("HDMI-A-1", (1280, 1024));
        // A saved layout pins the primary monitor at the origin.
        let placed = layout.set_position("DP-1", Some((0, 0)));
        assert_eq!((placed[0].x, placed[0].y), (0, 0));
        assert_eq!(placed[1].x, 1920);

        // Moving it right pushes the automatic monitor after it.
        let placed = layout.set_position("DP-1", Some((100, 50)));
        assert_eq!((placed[0].x, placed[0].y), (100, 50));
        assert_eq!(placed[1].x, 2020);
        assert!(layout_is_disjoint(&placed));

        // Clearing the position returns to side-by-side placement.
        let placed = layout.set_position("DP-1", None);
        assert_eq!(placed[0].x, 0);
        assert_eq!(placed[1].x, 1920);
    }

    #[test]
    fn a_saved_mode_must_match_an_advertised_one() {
        let modes = [
            KmsMode::progressive((2560, 1440), 143_981),
            KmsMode::progressive((2560, 1440), 60_000),
            KmsMode::progressive((1920, 1080), 60_000).preferred(),
        ];
        // Exact refresh wins even over a preferred mode of another size.
        let picked = mode_for_request(&modes, 2560, 1440, 143_981).expect("exact mode");
        assert_eq!(picked.mode.refresh, 143_981);
        // Zero refresh means "best mode of this size".
        let picked = mode_for_request(&modes, 1920, 1080, 0).expect("size mode");
        assert_eq!(picked.mode.size, (1920, 1080).into());
        // A refresh the panel never advertised is rejected instead of being
        // silently reprogrammed.
        assert_eq!(mode_for_request(&modes, 2560, 1440, 120_000), None);
        assert_eq!(mode_for_request(&modes, 3840, 2160, 60_000), None);
        assert_eq!(mode_for_request(&[], 1920, 1080, 60_000), None);
    }

    #[test]
    fn ctrl_alt_function_keys_select_a_virtual_terminal() {
        let f1 = Keysym::new(keysyms::KEY_F1);
        let f3 = Keysym::new(keysyms::KEY_F3);
        let f12 = Keysym::new(keysyms::KEY_F12);
        assert_eq!(vt_for_chord(true, true, f1), Some(1));
        assert_eq!(vt_for_chord(true, true, f3), Some(3));
        assert_eq!(vt_for_chord(true, true, f12), Some(12));
        // A single modifier must not switch away from the compositor.
        assert_eq!(vt_for_chord(false, true, f1), None);
        assert_eq!(vt_for_chord(true, false, f1), None);
        assert_eq!(vt_for_chord(false, false, f1), None);
        // Non-function keys are never VT switches.
        assert_eq!(vt_for_chord(true, true, Keysym::new(keysyms::KEY_a)), None);
        assert_eq!(
            vt_for_chord(true, true, Keysym::new(keysyms::KEY_Return)),
            None
        );
    }

    /// The stock `evdev` keymap rewrites `Ctrl+Alt+F2` to `XF86Switch_VT_2`
    /// and consumes the modifiers. That keysym must switch the VT on its own:
    /// requiring `ctrl && alt` here made the chord dead on every real TTY.
    #[test]
    fn the_switch_keysym_works_with_and_without_modifiers() {
        let switch = Keysym::new(keysyms::KEY_XF86Switch_VT_2);
        assert_eq!(vt_for_chord(true, true, switch), Some(2));
        assert_eq!(vt_for_chord(false, false, switch), Some(2));
        assert_eq!(vt_for_chord(false, true, switch), Some(2));
        assert_eq!(
            vt_for_chord(false, false, Keysym::new(keysyms::KEY_F2)),
            None,
            "a raw F2 without modifiers is an application key"
        );
        assert_eq!(
            vt_for_chord(true, true, Keysym::new(keysyms::KEY_F2)),
            Some(2),
            "a keymap that leaves F2 raw must still switch"
        );
        for (vt, sym) in [
            (1, keysyms::KEY_XF86Switch_VT_1),
            (3, keysyms::KEY_XF86Switch_VT_3),
            (12, keysyms::KEY_XF86Switch_VT_12),
        ] {
            assert_eq!(vt_for_chord(false, false, Keysym::new(sym)), Some(vt));
        }
    }

    /// The backend looks at the modified and the raw symbols: either one may
    /// carry the switch.
    #[test]
    fn vt_for_syms_accepts_either_spelling() {
        let raw = [Keysym::new(keysyms::KEY_F2), Keysym::new(keysyms::KEY_a)];
        assert_eq!(vt_for_syms(true, true, raw), Some(2));
        assert_eq!(vt_for_syms(false, false, raw), None);

        let modified = [Keysym::new(keysyms::KEY_XF86Switch_VT_2)];
        assert_eq!(vt_for_syms(false, false, modified), Some(2));
    }

    #[test]
    fn capability_flags_follow_the_plane_facts() {
        let full = capabilities(true, 2, 1, true, 12);
        assert!(full.atomic);
        assert!(full.hardware_cursor);
        assert!(full.cursor_without_redraw());
        assert!(full.can_scanout_fullscreen());
        assert!(full.summary().contains("modifiers=12"));

        // A legacy device gets no plane tricks.
        let legacy = capabilities(false, 0, 0, false, 0);
        assert!(!legacy.hardware_cursor);
        assert!(!legacy.cursor_without_redraw());
        assert!(!legacy.can_scanout_fullscreen());

        // A cursor plane whose format could not be negotiated falls back.
        let no_cursor_format = capabilities(true, 1, 1, false, 4);
        assert!(!no_cursor_format.hardware_cursor);
        assert!(!no_cursor_format.cursor_without_redraw());
        assert!(no_cursor_format.can_scanout_fullscreen());
    }
}
