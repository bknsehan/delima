//! Visual `Alt+Tab` switcher HUD.
//!
//! The compositor owns Alt+Tab state and sends `AltTabOpen { windows, selected }`
//! on every selection change, `AltTabCommit` on Alt release and `AltTabCancel`
//! on Escape. This widget is purely presentational: a horizontal row of window
//! cards with icon, ellipsized title, workspace badge and a live thumbnail when
//! the compositor has already cached one.

use std::cell::RefCell;
use std::collections::HashMap;

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Label, Orientation, Overlay, Picture, PolicyType, ScrolledWindow};

use crate::desktop_apps::{self, DesktopApp, FALLBACK_WINDOW_ICON};
use crate::shell_ui::glass_box;
use crate::taskbar::RunningWindow;

/// Width and height of every card's preview area.
const PREVIEW_W: i32 = 176;
const PREVIEW_H: i32 = 99;
/// Horizontal padding inside each card (`8px` on each side).
const CARD_PADDING_W: i32 = 16;
/// Minimum card width, so titles stay legible even before thumbnails arrive.
const CARD_W: i32 = PREVIEW_W + CARD_PADDING_W;
/// Gap between adjacent cards.
const CARD_GAP: i32 = 10;
/// Maximum width of the HUD row before cards adapt / scroll.
const HUD_MAX_ROW_WIDTH: i32 = 1248;
/// Smallest legible card width when many app groups are shown.
const MIN_CARD_W: i32 = 96;

/// Adaptive geometry for one card at a given group count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CardMetrics {
    card_w: i32,
    preview_w: i32,
    preview_h: i32,
}

/// Scales cards down as the switcher grows so the row stays on-screen.
fn card_metrics(count: usize) -> CardMetrics {
    let count = count.max(1) as i32;
    let available = HUD_MAX_ROW_WIDTH - (count - 1) * CARD_GAP;
    let card_w = (available / count).clamp(MIN_CARD_W, CARD_W);
    let preview_w = (card_w - CARD_PADDING_W).max(64);
    let preview_h = ((preview_w * 9 + 8) / 16).clamp(48, PREVIEW_H);
    CardMetrics {
        card_w,
        preview_w,
        preview_h,
    }
}

/// One window shown in the switcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AltTabItem {
    /// Compositor window id.
    pub id: u32,
    /// Window title, already falling back to the app or window id.
    pub title: String,
    /// Icon name or absolute path.
    pub icon: String,
    /// `1`-based workspace the window lives on.
    pub workspace: usize,
    /// Number of windows in this app/parent group (`1` when standalone).
    pub window_count: usize,
}

/// Index of the topmost ancestor of `id` present in `windows`.
fn window_root_id(windows: &[RunningWindow], id: u32) -> Option<u32> {
    let by_id: HashMap<u32, usize> = windows
        .iter()
        .enumerate()
        .map(|(index, window)| (window.id, index))
        .collect();
    let mut current = *by_id.get(&id)?;
    let mut visited = vec![current];
    while let Some(parent) = windows[current].parent_id
        && let Some(&parent_index) = by_id.get(&parent)
    {
        if let Some(position) = visited.iter().position(|&index| index == parent_index) {
            // A malformed parent cycle resolves to the lowest id in the loop
            // so every member computes the same group root.
            let root_index = *visited[position..]
                .iter()
                .min_by_key(|&&index| windows[index].id)
                .unwrap_or(&current);
            return Some(windows[root_index].id);
        }
        visited.push(parent_index);
        current = parent_index;
    }
    Some(windows[current].id)
}

/// Counts windows in the same app/parent group as `target`.
///
/// Child/transient windows belong to their parent's root group; top-level
/// windows group by a matching non-empty app id. Empty app ids never merge
/// unrelated top-level windows.
fn group_window_count(windows: &[RunningWindow], target: &RunningWindow) -> usize {
    let by_id: HashMap<u32, usize> = windows
        .iter()
        .enumerate()
        .map(|(index, window)| (window.id, index))
        .collect();
    let target_root_id = window_root_id(windows, target.id).unwrap_or(target.id);
    let target_root = by_id
        .get(&target_root_id)
        .map_or(target, |&index| &windows[index]);
    let target_root_app = (!target_root.app_id.is_empty()).then_some(target_root.app_id.as_str());
    let target_app = (!target.app_id.is_empty()).then_some(target.app_id.as_str());
    let app_match = |left: &str, right: &str| {
        !left.is_empty() && !right.is_empty() && delima_ipc::app_ids_match(left, right)
    };
    let mut count = 0;
    for window in windows {
        let root_id = window_root_id(windows, window.id).unwrap_or(window.id);
        let root = by_id.get(&root_id).map_or(window, |&index| &windows[index]);
        let same_root = root_id == target_root_id;
        let same_app = target_root_app.is_some_and(|app| app_match(app, &window.app_id))
            || target_root_app.is_some_and(|app| app_match(app, &root.app_id))
            || target_app.is_some_and(|app| app_match(app, &window.app_id));
        if same_root || same_app {
            count += 1;
        }
    }
    count.max(1)
}

/// Resolves compositor window ids to display items using the latest snapshot.
///
/// Unknown ids stay in the list so the compositor's `selected` index always
/// points at the same card; they fall back to a generic icon and title.
#[must_use]
pub fn resolve_items(
    windows: &[RunningWindow],
    apps: &[DesktopApp],
    ids: &[u32],
    selected: usize,
) -> (Vec<AltTabItem>, usize) {
    let items: Vec<AltTabItem> = ids
        .iter()
        .map(|id| {
            let window = windows.iter().find(|window| window.id == *id);
            let identity = window.map(|window| desktop_apps::resolve_window_app(apps, &window.app_id));
            let title = window
                .map(|window| window.title.trim())
                .filter(|title| !title.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    identity
                        .as_ref()
                        .filter(|identity| identity.matched)
                        .map(|identity| identity.name.clone())
                })
                .unwrap_or_else(|| format!("Window {id}"));
            AltTabItem {
                id: *id,
                title,
                icon: identity
                    .map(|identity| identity.icon)
                    .unwrap_or_else(|| FALLBACK_WINDOW_ICON.to_string()),
                workspace: window.map_or(1, |window| window.workspace.max(1)),
                window_count: window.map_or(1, |window| group_window_count(windows, window)),
            }
        })
        .collect();
    let selected = if items.is_empty() {
        0
    } else {
        selected.min(items.len() - 1)
    };
    (items, selected)
}

/// Drops `skip_taskbar` windows from a compositor `Alt+Tab` id list and
/// remaps `selected` onto the surviving list.
///
/// Ids with no matching [`RunningWindow`] record stay: [`resolve_items`]
/// synthesises a generic card for them, so dropping them would change the
/// existing fallback behaviour. When the selected id is dropped, the index
/// falls back to the nearest surviving slot (clamped to the filtered list);
/// an empty filtered list returns `0` so callers can hide the HUD.
#[must_use]
pub fn filter_panel_visible_ids(
    windows: &[RunningWindow],
    ids: &[u32],
    selected: usize,
) -> (Vec<u32>, usize) {
    let mut filtered = Vec::with_capacity(ids.len());
    let mut selected_in_filtered = None;
    let mut kept_before_selected = 0;
    for (index, &id) in ids.iter().enumerate() {
        let keep = windows
            .iter()
            .find(|window| window.id == id)
            .is_none_or(|window| !window.skip_taskbar);
        if !keep {
            continue;
        }
        if index == selected {
            selected_in_filtered = Some(filtered.len());
        }
        if index < selected {
            kept_before_selected += 1;
        }
        filtered.push(id);
    }
    let Some(last) = filtered.len().checked_sub(1) else {
        return (filtered, 0);
    };
    let selected = selected_in_filtered.unwrap_or_else(|| kept_before_selected.min(last));
    (filtered, selected)
}

struct AltTabState {
    items: Vec<AltTabItem>,
    selected: usize,
}

/// The reusable Alt+Tab HUD widget.
pub struct AltTab {
    root: GtkBox,
    scroller: ScrolledWindow,
    row: GtkBox,
    state: RefCell<Option<AltTabState>>,
    thumbnails: RefCell<HashMap<u32, (u64, gtk::gdk::Texture)>>,
}

impl AltTab {
    /// Builds the empty switcher HUD.
    #[must_use]
    pub fn new() -> Self {
        let root = glass_box(Orientation::Horizontal, 0, "tupai-alt-tab");
        root.set_halign(Align::Center);
        root.set_valign(Align::Center);
        let row = GtkBox::new(Orientation::Horizontal, CARD_GAP);
        row.add_css_class("tupai-alt-tab-row");
        row.set_halign(Align::Center);
        row.set_valign(Align::Center);
        let scroller = ScrolledWindow::new();
        scroller.add_css_class("tupai-alt-tab-scroller");
        scroller.set_policy(PolicyType::Automatic, PolicyType::Never);
        // A horizontal `Automatic` scroller reports 0 minimum/natural width
        // unless the child's natural width propagates; without this the HUD
        // collapses to its CSS padding inside its centered parent.
        scroller.set_propagate_natural_width(true);
        scroller.set_propagate_natural_height(true);
        scroller.set_max_content_width(HUD_MAX_ROW_WIDTH);
        scroller.set_child(Some(&row));
        root.append(&scroller);
        Self {
            root,
            scroller,
            row,
            state: RefCell::new(None),
            thumbnails: RefCell::new(HashMap::new()),
        }
    }

    /// The root widget mounted in the shell overlay.
    #[must_use]
    pub fn widget(&self) -> &GtkBox {
        &self.root
    }

    /// Whether the switcher is currently showing.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.state.borrow().is_some()
    }

    /// Number of cards currently rendered.
    #[must_use]
    #[cfg(test)]
    pub fn item_count(&self) -> usize {
        self.state
            .borrow()
            .as_ref()
            .map_or(0, |state| state.items.len())
    }

    /// Shows/updates the switcher from the compositor's MRU window list.
    ///
    /// `seed` provides already-cached thumbnails (for example from an open
    /// Workspace Overview); fresh compositor thumbnails arrive through
    /// [`Self::set_thumbnail`] while the HUD stays open.
    pub fn show(
        &self,
        items: Vec<AltTabItem>,
        selected: usize,
        seed: impl Fn(u32) -> Option<gtk::gdk::Texture>,
    ) {
        let fresh = self.state.borrow().is_none();
        {
            let mut thumbs = self.thumbnails.borrow_mut();
            if fresh {
                thumbs.clear();
            }
            for item in &items {
                if !thumbs.contains_key(&item.id)
                    && let Some(texture) = seed(item.id)
                {
                    thumbs.insert(item.id, (0, texture));
                }
            }
        }
        let selected = if items.is_empty() {
            0
        } else {
            selected.min(items.len() - 1)
        };
        *self.state.borrow_mut() = Some(AltTabState { items, selected });
        self.render();
    }

    /// Stores one live thumbnail and repaints when its card is on screen.
    pub fn set_thumbnail(&self, id: u32, generation: u64, texture: gtk::gdk::Texture) {
        if self.state.borrow().is_none() {
            return;
        }
        {
            let mut thumbs = self.thumbnails.borrow_mut();
            if thumbs
                .get(&id)
                .is_some_and(|(current, _)| *current > generation)
            {
                return;
            }
            thumbs.insert(id, (generation, texture));
        }
        let relevant = self
            .state
            .borrow()
            .as_ref()
            .is_some_and(|state| state.items.iter().any(|item| item.id == id));
        if relevant {
            self.render();
        }
    }

    /// Hides the HUD and releases its thumbnail references.
    pub fn hide(&self) {
        *self.state.borrow_mut() = None;
        self.thumbnails.borrow_mut().clear();
        while let Some(child) = self.row.first_child() {
            self.row.remove(&child);
        }
        self.scroller.set_min_content_width(0);
    }

    fn render(&self) {
        while let Some(child) = self.row.first_child() {
            self.row.remove(&child);
        }
        let state = self.state.borrow();
        let Some(state) = state.as_ref() else {
            return;
        };
        let thumbs = self.thumbnails.borrow();
        let metrics = card_metrics(state.items.len());
        // Keep the scroller's minimum width tied to the real card row so the
        // HUD never collapses below one card width, while capping at the HUD
        // budget so large groups scroll horizontally instead of growing past
        // the output.
        let column_count = state.items.len() as i32;
        let row_width = column_count * metrics.card_w + (column_count - 1).max(0) * CARD_GAP;
        self.scroller
            .set_min_content_width(if state.items.is_empty() {
                0
            } else {
                row_width.clamp(MIN_CARD_W, HUD_MAX_ROW_WIDTH)
            });
        let mut selected_card = None;
        for (index, item) in state.items.iter().enumerate() {
            let texture = thumbs.get(&item.id).map(|(_, texture)| texture);
            let card = alt_tab_card(item, texture, index == state.selected, metrics);
            if index == state.selected {
                selected_card = Some(card.clone());
            }
            self.row.append(&card);
        }
        drop(thumbs);
        if let Some(card) = selected_card {
            let scroller = self.scroller.clone();
            let row = self.row.clone();
            gtk::glib::idle_add_local_once(move || {
                let Some(bounds) = card.compute_bounds(&row) else {
                    return;
                };
                let adjustment = scroller.hadjustment();
                let page = adjustment.page_size();
                if page <= 0.0 {
                    return;
                }
                let left = f64::from(bounds.x());
                let right = left + f64::from(bounds.width());
                let value = adjustment.value();
                if left < value {
                    adjustment.set_value(left);
                } else if right > value + page {
                    adjustment.set_value((right - page).max(0.0));
                }
            });
        }
    }
}

impl Default for AltTab {
    fn default() -> Self {
        Self::new()
    }
}

fn alt_tab_card(
    item: &AltTabItem,
    texture: Option<&gtk::gdk::Texture>,
    selected: bool,
    metrics: CardMetrics,
) -> GtkBox {
    let card = GtkBox::new(Orientation::Vertical, 7);
    card.add_css_class("tupai-alt-tab-item");
    card.set_size_request(metrics.card_w, -1);
    if selected {
        card.add_css_class("tupai-alt-tab-selected");
    }

    let preview = Overlay::new();
    preview.set_size_request(metrics.preview_w, metrics.preview_h);
    preview.add_css_class("tupai-alt-tab-preview");
    if let Some(texture) = texture {
        let spacer = GtkBox::new(Orientation::Vertical, 0);
        spacer.set_size_request(metrics.preview_w, metrics.preview_h);
        preview.set_child(Some(&spacer));
        let picture = Picture::for_paintable(texture);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_overflow(gtk::Overflow::Hidden);
        picture.add_css_class("tupai-alt-tab-thumb");
        preview.add_overlay(&picture);
        preview.set_measure_overlay(&picture, false);
        preview.set_clip_overlay(&picture, true);
    } else {
        let placeholder = GtkBox::new(Orientation::Vertical, 0);
        placeholder.set_size_request(metrics.preview_w, metrics.preview_h);
        placeholder.add_css_class("tupai-alt-tab-placeholder");
        let icon = crate::panel::app_icon(&item.icon, 44);
        icon.set_halign(Align::Center);
        icon.set_valign(Align::Center);
        icon.set_vexpand(true);
        placeholder.append(&icon);
        preview.set_child(Some(&placeholder));
    }
    card.append(&preview);

    let meta = GtkBox::new(Orientation::Horizontal, 6);
    meta.set_valign(Align::Center);
    let icon = crate::panel::app_icon(&item.icon, 16);
    icon.set_valign(Align::Center);
    meta.append(&icon);
    let title = Label::new(Some(&item.title));
    title.set_xalign(0.0);
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_max_width_chars(16);
    title.add_css_class("tupai-alt-tab-title");
    meta.append(&title);
    if item.window_count > 1 {
        let count = Label::new(Some(&format!("{} windows", item.window_count)));
        count.add_css_class("tupai-alt-tab-badge");
        count.add_css_class("tupai-alt-tab-count");
        count.set_valign(Align::Center);
        meta.append(&count);
    }
    let badge = Label::new(Some(&format!("WS {}", item.workspace)));
    badge.add_css_class("tupai-alt-tab-badge");
    badge.set_valign(Align::Center);
    meta.append(&badge);
    card.append(&meta);
    card
}

#[cfg(test)]
mod tests {
    use super::*;
    use delima_ipc::WindowGeometry;

    fn window(id: u32, app_id: &str, title: &str, workspace: usize) -> RunningWindow {
        RunningWindow {
            id,
            app_id: app_id.to_string(),
            title: title.to_string(),
            workspace,
            focused: false,
            minimized: false,
            visible: workspace == 1,
            geometry: WindowGeometry::default(),
            parent_id: None,
            skip_taskbar: false,
        }
    }

    fn app(id: &str, name: &str, icon: &str) -> DesktopApp {
        DesktopApp {
            id: id.to_string(),
            name: name.to_string(),
            icon: icon.to_string(),
            exec: name.to_string(),
            wm_class: None,
        }
    }

    #[test]
    fn items_resolve_icons_titles_workspaces_and_clamp_selection() {
        let windows = vec![
            window(10, "org.example.Editor", "Notes", 2),
            window(11, "firefox", "", 3),
            window(12, "firefox", "Docs", 1),
        ];
        let apps = vec![
            app(
                "org.example.Editor",
                "Editor",
                "accessories-text-editor-symbolic",
            ),
            app("firefox", "Firefox", "firefox"),
        ];
        let (items, selected) = resolve_items(&windows, &apps, &[12, 10, 11], 99);
        assert_eq!(selected, 2);
        assert_eq!(items[0].id, 12);
        assert_eq!(items[0].title, "Docs");
        assert_eq!(items[0].workspace, 1);
        assert_eq!(items[0].icon, "firefox");
        assert_eq!(items[1].title, "Notes");
        assert_eq!(items[1].workspace, 2);
        assert_eq!(items[1].icon, "accessories-text-editor-symbolic");
        // Empty title falls back to the app name, not an empty label.
        assert_eq!(items[2].title, "Firefox");
        assert_eq!(items[2].workspace, 3);

        // Unknown ids keep their slot so the compositor's index stays valid.
        let (items, selected) = resolve_items(&windows, &apps, &[99, 12], 0);
        assert_eq!(items[0].title, "Window 99");
        assert_eq!(items[0].icon, FALLBACK_WINDOW_ICON);
        assert_ne!(items[0].icon, "application-x-executable-symbolic");
        assert_eq!(selected, 0);
    }

    #[test]
    fn unpinned_windows_resolve_installed_desktop_icons() {
        let windows = vec![
            window(1, "io.delima.DelimaSettings", "Settings", 1),
            window(2, "io.delima.DelimaFiles", "Files", 1),
            window(3, "dev.delima.Terminal", "Terminal", 1),
            window(4, "com.example.Unknown", "Mystery", 1),
        ];
        let apps = vec![
            app("delima-files", "File Manager", "delima-files"),
            app("delima-settings", "Settings", "delima-settings"),
            app("delima-terminal", "Terminal", "delima-terminal"),
        ];
        let (items, _) = resolve_items(&windows, &apps, &[1, 2, 3, 4], 0);
        assert_eq!(items[0].title, "Settings");
        assert_eq!(items[0].icon, "delima-settings");
        assert_eq!(items[1].title, "Files");
        assert_eq!(items[1].icon, "delima-files");
        assert_eq!(items[2].title, "Terminal");
        assert_eq!(items[2].icon, "delima-terminal");
        assert_eq!(items[3].icon, FALLBACK_WINDOW_ICON);
    }

    #[test]
    fn skipped_window_does_not_shift_the_selected_alt_tab_card() {
        let mut skipped = window(2, "cz.viceverse.serein", "Serein", 1);
        skipped.skip_taskbar = true;
        let windows = vec![
            window(1, "firefox", "Web", 1),
            skipped,
            window(3, "dev.delima.Terminal", "Terminal", 1),
        ];
        let (ids, selected) = filter_panel_visible_ids(&windows, &[1, 2, 3], 2);
        assert_eq!(ids, vec![1, 3]);
        assert_eq!(selected, 1);
        let (items, selected) = resolve_items(&windows, &[], &ids, selected);
        assert_eq!(
            items[selected].id, 3,
            "selection must stay on window 3 after the middle card is dropped"
        );
    }

    #[test]
    fn skipped_selection_falls_back_safely_and_an_empty_list_does_not_panic() {
        let mut skipped = window(2, "cz.viceverse.serein", "Serein", 1);
        skipped.skip_taskbar = true;
        let windows = vec![
            window(1, "firefox", "Web", 1),
            skipped.clone(),
            window(3, "dev.delima.Terminal", "Terminal", 1),
        ];

        // The selected window itself is skipped: the index still points at a
        // surviving card.
        let (ids, selected) = filter_panel_visible_ids(&windows, &[1, 2, 3], 1);
        assert_eq!(ids, vec![1, 3]);
        assert!(selected < ids.len());

        // The skipped window was the last entry: clamp to the final card.
        let (ids, selected) = filter_panel_visible_ids(&windows, &[1, 2], 1);
        assert_eq!(ids, vec![1]);
        assert_eq!(selected, 0);

        // Every entry is skipped: empty list, index 0, no panic.
        let (ids, selected) = filter_panel_visible_ids(&[skipped], &[2], 0);
        assert!(ids.is_empty());
        assert_eq!(selected, 0);
    }

    #[test]
    fn unknown_alt_tab_ids_survive_skip_filtering() {
        let mut skipped = window(2, "cz.viceverse.serein", "Serein", 1);
        skipped.skip_taskbar = true;
        let windows = vec![skipped];
        let (ids, selected) = filter_panel_visible_ids(&windows, &[99, 2, 100], 2);
        assert_eq!(ids, vec![99, 100]);
        assert_eq!(selected, 1);
        let (items, selected) = resolve_items(&windows, &[], &ids, selected);
        assert_eq!(items[selected].id, 100);
        assert_eq!(items[selected].title, "Window 100");
    }

    #[test]
    fn window_counts_group_same_app_and_parent_child_windows() {
        let mut dialog = window(11, "", "Open", 1);
        dialog.parent_id = Some(10);
        let mut sheet = window(12, "dialog", "Save", 1);
        sheet.parent_id = Some(11);
        let windows = vec![
            window(10, "io.delima.DelimaFiles", "Files", 1),
            dialog,
            sheet,
            window(20, "io.delima.DelimaFiles", "Files 2", 2),
            window(30, "firefox", "Web", 1),
        ];
        let apps = vec![
            app("io.delima.DelimaFiles", "Files", "folder-symbolic"),
            app("firefox", "Firefox", "firefox"),
        ];
        let (items, _) = resolve_items(&windows, &apps, &[10, 11, 30], 0);
        // Parent + dialog child + grandchild + second top-level same-app window.
        assert_eq!(items[0].window_count, 4);
        // A child representative resolves the same app/parent group.
        assert_eq!(items[1].window_count, 4);
        assert_eq!(items[2].window_count, 1);

        // Empty app ids must not merge unrelated top-level windows, and a
        // parent cycle must terminate instead of looping.
        let mut cycle_a = window(40, "", "A", 1);
        cycle_a.parent_id = Some(41);
        let mut cycle_b = window(41, "", "B", 1);
        cycle_b.parent_id = Some(40);
        let windows = vec![cycle_a, cycle_b, window(42, "", "C", 1)];
        let (items, _) = resolve_items(&windows, &[], &[40, 42], 0);
        assert_eq!(items[0].window_count, 2);
        assert_eq!(items[1].window_count, 1);
    }

    #[test]
    fn card_metrics_scale_down_and_never_exceed_the_hud_budget() {
        let default = card_metrics(6);
        assert_eq!(default.card_w, CARD_W);
        assert_eq!(default.preview_w, PREVIEW_W);
        assert_eq!(default.preview_h, PREVIEW_H);

        let dense = card_metrics(7);
        assert!(dense.card_w < CARD_W);
        let total = 7 * dense.card_w + 6 * CARD_GAP;
        assert!(total <= HUD_MAX_ROW_WIDTH);
        assert!(dense.preview_w > 0 && dense.preview_h > 0);

        // Beyond the minimum, the scrolled window takes over instead of
        // shrinking text to zero.
        let many = card_metrics(40);
        assert_eq!(many.card_w, MIN_CARD_W);
        assert_eq!(many.preview_w, MIN_CARD_W - CARD_PADDING_W);
    }

    #[gtk::test]
    fn grouped_card_shows_a_window_count_badge() {
        let _gtk = crate::gtk_test_lock::lock();
        let alt = AltTab::new();
        alt.show(
            vec![AltTabItem {
                id: 1,
                title: "Files".into(),
                icon: "x".into(),
                workspace: 1,
                window_count: 3,
            }],
            0,
            |_| None,
        );
        let card = alt.row.first_child().expect("rendered card");
        let mut labels = Vec::new();
        collect_labels(&card, &mut labels);
        assert!(
            labels.iter().any(|label| label == "3 windows"),
            "expected grouped badge, got {labels:?}"
        );
        alt.hide();
        assert!(alt.row.first_child().is_none());
    }

    fn collect_labels(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Ok(label) = widget.clone().downcast::<Label>() {
            out.push(label.label().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            collect_labels(&current, out);
            child = current.next_sibling();
        }
    }

    #[gtk::test]
    fn show_hide_and_selection_class_track_compositor_state() {
        let _gtk = crate::gtk_test_lock::lock();
        let alt = AltTab::new();
        assert!(!alt.is_open());
        let items = vec![
            AltTabItem {
                id: 1,
                title: "First".into(),
                icon: "x".into(),
                workspace: 1,
                window_count: 1,
            },
            AltTabItem {
                id: 2,
                title: "Second".into(),
                icon: "x".into(),
                workspace: 2,
                window_count: 1,
            },
        ];
        alt.show(items.clone(), 1, |_| None);
        assert!(alt.is_open());
        assert_eq!(alt.item_count(), 2);
        let mut selected = Vec::new();
        let mut child = alt.row.first_child();
        while let Some(card) = child {
            selected.push(card.has_css_class("tupai-alt-tab-selected"));
            child = card.next_sibling();
        }
        assert_eq!(selected, vec![false, true]);

        alt.show(items, 0, |_| None);
        let mut selected = Vec::new();
        let mut child = alt.row.first_child();
        while let Some(card) = child {
            selected.push(card.has_css_class("tupai-alt-tab-selected"));
            child = card.next_sibling();
        }
        assert_eq!(selected, vec![true, false]);

        alt.hide();
        assert!(!alt.is_open());
        assert_eq!(alt.item_count(), 0);
    }

    #[gtk::test]
    fn fast_open_update_hide_reopen_leaves_a_clean_state() {
        let _gtk = crate::gtk_test_lock::lock();
        let alt = AltTab::new();
        let item = |id, title: &str| AltTabItem {
            id,
            title: title.into(),
            icon: "x".into(),
            workspace: 1,
            window_count: 1,
        };
        alt.show(vec![item(1, "One")], 0, |_| None);
        alt.show(vec![item(1, "One"), item(2, "Two")], 1, |_| None);
        alt.hide();
        alt.show(vec![item(2, "Two")], 0, |_| None);
        assert!(alt.is_open());
        assert_eq!(alt.item_count(), 1);
        let card = alt.row.first_child().expect("card after reopen");
        assert!(card.has_css_class("tupai-alt-tab-selected"));
        alt.hide();
        assert!(!alt.is_open());
        assert_eq!(alt.item_count(), 0);
    }

    #[gtk::test]
    fn shown_hud_measures_and_allocates_at_least_two_card_widths() {
        let _gtk = crate::gtk_test_lock::lock();
        let alt = AltTab::new();
        assert!(alt.scroller.propagates_natural_width());
        let items = vec![
            AltTabItem {
                id: 1,
                title: "First".into(),
                icon: "x".into(),
                workspace: 1,
                window_count: 1,
            },
            AltTabItem {
                id: 2,
                title: "Second".into(),
                icon: "x".into(),
                workspace: 2,
                window_count: 1,
            },
            AltTabItem {
                id: 3,
                title: "Third".into(),
                icon: "x".into(),
                workspace: 1,
                window_count: 1,
            },
        ];
        alt.show(items, 1, |_| None);

        let (_, root_nat, _, _) = alt.widget().measure(Orientation::Horizontal, -1);
        let (_, scroller_nat, _, _) = alt.scroller.measure(Orientation::Horizontal, -1);
        let (_, row_nat, _, _) = alt.row.measure(Orientation::Horizontal, -1);
        assert!(
            root_nat >= CARD_W * 2,
            "root natural width collapsed to {root_nat}px"
        );
        assert!(
            scroller_nat >= CARD_W * 2,
            "scroller natural width collapsed to {scroller_nat}px"
        );
        assert!(
            row_nat >= CARD_W * 2,
            "card row natural width collapsed to {row_nat}px"
        );
        assert_eq!(
            alt.scroller.min_content_width(),
            HUD_MAX_ROW_WIDTH.min(3 * card_metrics(3).card_w + 2 * CARD_GAP)
        );

        // The real allocation in a centered overlay must match the
        // non-collapsed measured width, not the ~20px CSS padding capsule.
        let overlay = Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        let backdrop = GtkBox::new(Orientation::Vertical, 0);
        backdrop.set_hexpand(true);
        backdrop.set_vexpand(true);
        overlay.set_child(Some(&backdrop));
        alt.widget().set_halign(Align::Center);
        alt.widget().set_valign(Align::Center);
        overlay.add_overlay(alt.widget());
        let window = gtk::Window::new();
        window.set_default_size(1280, 720);
        window.set_child(Some(&overlay));
        window.present();
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while alt.widget().width() < CARD_W * 2 && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            alt.widget().width() >= CARD_W * 2,
            "allocated HUD width was {}px",
            alt.widget().width()
        );
        assert!(
            alt.scroller.width() >= CARD_W * 2,
            "allocated scroller width was {}px",
            alt.scroller.width()
        );
        alt.hide();
    }
}
