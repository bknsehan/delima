//! Uniform window-surface abstraction over Wayland `xdg_toplevel` and X11.
//!
//! The compositor's window model (`MappedWindow`) is protocol-agnostic: a
//! window may be an `xdg_toplevel` or an XWayland `X11Surface`. `ManagedSurface`
//! exposes the handful of operations the state machine needs from either,
//! keeping backend-specific protocol calls behind one enum.
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::{SurfaceCachedState, ToplevelSurface};
use smithay::xwayland::X11Surface;
use smithay::xwayland::xwm::WmWindowType;

use crate::snapping::Rect;
use crate::state::toplevel_metadata;

/// A mapped toplevel surface, Wayland or X11.
#[derive(Clone)]
pub enum ManagedSurface {
    /// A Wayland `xdg_toplevel`.
    Wayland(ToplevelSurface),
    /// An XWayland-managed X11 top-level window.
    X11(X11Surface),
}

/// X11 decoration policy.
///
/// Smithay's `X11Surface::is_decorated()` is true for **client-side**
/// decorations: the window set `_MOTIF_WM_HINTS` with `decorations = 0`.
/// DELIMA draws the SSD titlebar when the window is not client-decorated.
/// An absent hint means the WM default, which is server-side decorations.
#[must_use]
pub fn x11_requests_server_decorations(client_side_decorated: bool) -> bool {
    !client_side_decorated
}

/// Whether an X11 window type may receive DELIMA SSD chrome.
///
/// Popup/menu/tooltip/notification/utility windows draw their own transient
/// chrome or are positioned by their client, so wrapping them in an SSD bar
/// duplicates their controls and shifts their geometry.
#[must_use]
pub fn x11_window_type_requests_server_decorations(window_type: Option<WmWindowType>) -> bool {
    !matches!(
        window_type,
        Some(
            WmWindowType::Splash
                | WmWindowType::Utility
                | WmWindowType::PopupMenu
                | WmWindowType::Menu
                | WmWindowType::DropdownMenu
                | WmWindowType::Tooltip
                | WmWindowType::Notification
        )
    )
}

/// Whether an X11 window must get a compositor-drawn titlebar from its type
/// and Motif hint alone.
///
/// Splashes, popup menus and utility surfaces are always borderless even when
/// their Motif hints still ask for decorations.
#[must_use]
pub fn x11_server_decorated(
    window_type: Option<WmWindowType>,
    client_side_decorated: bool,
) -> bool {
    x11_window_type_requests_server_decorations(window_type)
        && x11_requests_server_decorations(client_side_decorated)
}

/// Whether an X11 identity is a Steam/CEF window that draws its own titlebar.
///
/// Both the main Steam client (`steam`) and its CEF shell (`steamwebhelper`,
/// including the `Special Offers` popup) draw their own `— □ ×` controls while
/// still advertising Motif decoration hints. Proton games (`steam_app_*`) are
/// deliberately excluded and keep their normal borderless/fullscreen policy.
#[must_use]
pub fn x11_identity_is_steam_client(class: &str, instance: &str, title: &str) -> bool {
    let normalized = |value: &str| value.trim().to_ascii_lowercase();
    let class = normalized(class);
    let instance = normalized(instance);
    let is_steam = |value: &str| {
        if value.is_empty()
            || value.starts_with("steam_app_")
            || value.starts_with("steam_app-")
        {
            return false;
        }
        value == "steam" || value == "steamwebhelper" || value.starts_with("steamwebhelper-")
    };
    if is_steam(&class) || is_steam(&instance) {
        return true;
    }
    // Steam's Special Offers popup is a steamwebhelper/CEF surface, but some
    // builds expose only the title through WM_NAME.
    title.trim().eq_ignore_ascii_case("special offers")
        && !class.starts_with("steam_app_")
        && !instance.starts_with("steam_app_")
}

/// Full X11 decoration policy including client-drawn CSD identities.
///
/// Steam and `steamwebhelper` advertise Motif decorations yet render their own
/// VGUI/CEF titlebar controls; DELIMA must not wrap them in a second SSD bar.
/// Ordinary X11 applications (`firefox`, `nautilus`, …) still follow their
/// Motif hint and get SSD; `steam_app_*` games are unaffected.
#[must_use]
pub fn x11_server_decorated_with_identity(
    window_type: Option<WmWindowType>,
    client_side_decorated: bool,
    class: &str,
    instance: &str,
    title: &str,
) -> bool {
    x11_server_decorated(window_type, client_side_decorated)
        && !x11_identity_is_steam_client(class, instance, title)
}

/// Decoration policy for a live Smithay X11 surface.
#[must_use]
pub fn x11_surface_server_decorated(surface: &X11Surface) -> bool {
    x11_server_decorated_with_identity(
        surface.window_type(),
        surface.is_decorated(),
        &surface.class(),
        &surface.instance(),
        &surface.title(),
    )
}

/// Fixed content size requested by an X11 window (`min_size == max_size`).
///
/// Splash screens and dialogs commonly advertise an exact size through
/// `WM_NORMAL_HINTS`; treating their geometry as the suggested default would
/// stretch and tile the client's pixmap inside a much larger frame.
#[must_use]
pub fn x11_fixed_size(
    min_size: Option<(i32, i32)>,
    max_size: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    let (min_w, min_h) = min_size?;
    let (max_w, max_h) = max_size?;
    (min_w > 0 && min_h > 0 && min_w == max_w && min_h == max_h).then_some((min_w, min_h))
}

impl ManagedSurface {
    /// Root `wl_surface`, once an X11 window has been associated.
    #[must_use]
    pub fn wl_surface(&self) -> Option<WlSurface> {
        match self {
            Self::Wayland(toplevel) => Some(toplevel.wl_surface().clone()),
            Self::X11(x11) => x11.wl_surface(),
        }
    }

    /// Underlying Wayland toplevel, if this is a Wayland window.
    #[must_use]
    pub fn toplevel(&self) -> Option<&ToplevelSurface> {
        match self {
            Self::Wayland(toplevel) => Some(toplevel),
            Self::X11(_) => None,
        }
    }

    /// Underlying X11 surface, if this is an XWayland window.
    #[must_use]
    pub fn x11(&self) -> Option<&X11Surface> {
        match self {
            Self::Wayland(_) => None,
            Self::X11(x11) => Some(x11),
        }
    }

    /// Whether this window is an XWayland window.
    #[must_use]
    pub fn is_x11(&self) -> bool {
        matches!(self, Self::X11(_))
    }

    /// Application identity: `xdg_toplevel.app_id` or the X11 class/instance.
    #[must_use]
    pub fn app_id(&self) -> String {
        match self {
            Self::Wayland(toplevel) => toplevel_metadata(toplevel.wl_surface()).0,
            Self::X11(x11) => {
                let class = x11.class();
                if class.is_empty() {
                    x11.instance()
                } else {
                    class
                }
            }
        }
    }

    /// Window class (`app_id` for Wayland, X11 `WM_CLASS` for X11).
    #[allow(dead_code)]
    #[must_use]
    pub fn class(&self) -> String {
        self.app_id()
    }

    /// Window title as last reported by the client.
    #[must_use]
    pub fn title(&self) -> String {
        match self {
            Self::Wayland(toplevel) => toplevel_metadata(toplevel.wl_surface()).1,
            Self::X11(x11) => x11.title(),
        }
    }

    /// Marks the window focused/unfocused.
    pub fn set_activated(&self, active: bool) {
        match self {
            Self::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    if active {
                        state.states.set(xdg_toplevel::State::Activated);
                    } else {
                        state.states.unset(xdg_toplevel::State::Activated);
                    }
                });
                toplevel.send_configure();
            }
            Self::X11(x11) => {
                let _ = x11.set_activated(active);
            }
        }
    }

    /// Marks the window maximized/unmaximized.
    pub fn set_maximized(&self, maximized: bool) {
        match self {
            Self::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    if maximized {
                        state.states.set(xdg_toplevel::State::Maximized);
                    } else {
                        state.states.unset(xdg_toplevel::State::Maximized);
                    }
                });
                toplevel.send_configure();
            }
            Self::X11(x11) => {
                let _ = x11.set_maximized(maximized);
            }
        }
    }

    /// Marks the window fullscreen/windowed.
    pub fn set_fullscreen(&self, fullscreen: bool) {
        match self {
            Self::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    if fullscreen {
                        state.states.set(xdg_toplevel::State::Fullscreen);
                    } else {
                        state.states.unset(xdg_toplevel::State::Fullscreen);
                    }
                });
                toplevel.send_configure();
            }
            Self::X11(x11) => {
                let _ = x11.set_fullscreen(fullscreen);
            }
        }
    }

    /// Marks the window suspended (minimized) or resumed.
    pub fn set_suspended(&self, suspended: bool) {
        match self {
            Self::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    if suspended {
                        state.states.set(xdg_toplevel::State::Suspended);
                    } else {
                        state.states.unset(xdg_toplevel::State::Suspended);
                    }
                });
                toplevel.send_configure();
            }
            Self::X11(x11) => {
                let _ = x11.set_suspended(suspended);
            }
        }
    }

    /// Asks the client to close the window.
    pub fn send_close(&self) {
        match self {
            Self::Wayland(toplevel) => toplevel.send_close(),
            Self::X11(x11) => {
                let _ = x11.close();
            }
        }
    }

    /// Sends an advisory maximum size (Wayland `configure_bounds`).
    ///
    /// Kept as part of the uniform surface API; `configure_window` batches
    /// the Wayland configure into one call instead of invoking this directly.
    #[allow(dead_code)]
    pub fn configure_bounds(&self, size: (i32, i32)) {
        if let Self::Wayland(toplevel) = self {
            toplevel.with_pending_state(|state| {
                state.bounds = Some(size.into());
            });
            toplevel.send_configure();
        }
    }

    /// Configures the content size, preserving position for X11.
    ///
    /// Kept as part of the uniform surface API; callers that know the window
    /// geometry use `configure_rect` instead.
    #[allow(dead_code)]
    pub fn configure_size(&self, size: (i32, i32)) {
        match self {
            Self::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    state.size = Some(size.into());
                });
                toplevel.send_configure();
            }
            Self::X11(x11) => {
                let geometry = x11.geometry();
                let _ = x11.configure(Some(Rectangle::new(geometry.loc, size.into())));
            }
        }
    }

    /// Configures a workspace-local content rectangle.
    pub fn configure_rect(&self, rect: Rect) {
        match self {
            Self::Wayland(toplevel) => {
                toplevel.with_pending_state(|state| {
                    state.size = Some((rect.width, rect.height).into());
                });
                toplevel.send_configure();
            }
            Self::X11(x11) => {
                let _ = x11.configure(Some(Rectangle::new(
                    Point::from((rect.x, rect.y)),
                    Size::from((rect.width, rect.height)),
                )));
            }
        }
    }

    /// Minimum content size requested by the client, if any.
    #[must_use]
    pub fn min_size(&self) -> Option<(i32, i32)> {
        match self {
            Self::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
                let size = states
                    .cached_state
                    .get::<SurfaceCachedState>()
                    .current()
                    .min_size;
                (size.w > 0 || size.h > 0).then_some((size.w, size.h))
            }),
            Self::X11(x11) => x11.min_size().map(|size| (size.w, size.h)),
        }
    }

    /// Maximum content size requested by the client, if any.
    #[must_use]
    pub fn max_size(&self) -> Option<(i32, i32)> {
        match self {
            Self::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
                let size = states
                    .cached_state
                    .get::<SurfaceCachedState>()
                    .current()
                    .max_size;
                (size.w > 0 || size.h > 0).then_some((size.w, size.h))
            }),
            Self::X11(x11) => x11.max_size().map(|size| (size.w, size.h)),
        }
    }

    /// Whether this is an X11 override-redirect window (menus, tooltips).
    #[must_use]
    pub fn is_override_redirect(&self) -> bool {
        match self {
            Self::Wayland(_) => false,
            Self::X11(x11) => x11.is_override_redirect(),
        }
    }

    /// X11 window id, if this is an X11 window.
    #[must_use]
    pub fn x11_window_id(&self) -> Option<u32> {
        match self {
            Self::Wayland(_) => None,
            Self::X11(x11) => Some(x11.window_id()),
        }
    }

    /// Logical content size in the compositor's coordinate space.
    #[must_use]
    pub fn geometry_size(&self) -> Size<i32, Logical> {
        match self {
            Self::Wayland(toplevel) => {
                let geometry = with_states(toplevel.wl_surface(), |states| {
                    states
                        .cached_state
                        .get::<SurfaceCachedState>()
                        .current()
                        .geometry
                        .unwrap_or_default()
                });
                geometry.size
            }
            Self::X11(x11) => x11.geometry().size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_decoration_polarity_matches_chrome_policy() {
        // Smithay reports client-side decorations: decorations=0 is CSD, while
        // an absent hint or decorations=1 asks the WM for a titlebar.
        assert!(!x11_requests_server_decorations(true));
        assert!(x11_requests_server_decorations(false));
        assert!(!x11_server_decorated(Some(WmWindowType::Splash), true));
        assert!(!x11_server_decorated(Some(WmWindowType::Splash), false));
        assert!(!x11_server_decorated(Some(WmWindowType::Utility), true));
        assert!(!x11_server_decorated(Some(WmWindowType::PopupMenu), true));
        assert!(!x11_server_decorated(Some(WmWindowType::Menu), true));
        assert!(x11_server_decorated(Some(WmWindowType::Normal), false));
        assert!(!x11_server_decorated(Some(WmWindowType::Normal), true));
    }

    #[test]
    fn steam_and_cef_windows_keep_client_decorations_without_duplicate_ssd() {
        // Main Steam and steamwebhelper advertise Motif decorations (an SSD
        // request or no hint at all) but draw their own VGUI/CEF controls.
        assert!(!x11_server_decorated_with_identity(
            Some(WmWindowType::Normal),
            false,
            "steam",
            "steam",
            "Steam"
        ));
        assert!(!x11_server_decorated_with_identity(
            Some(WmWindowType::Normal),
            false,
            "steamwebhelper",
            "steamwebhelper",
            "Steam"
        ));
        assert!(!x11_server_decorated_with_identity(
            Some(WmWindowType::Normal),
            false,
            "steamwebhelper",
            "steamwebhelper",
            "Special Offers"
        ));
        assert!(!x11_server_decorated_with_identity(
            None,
            false,
            "",
            "",
            "Special Offers"
        ));
        // Ordinary X11 applications that ask for SSD (or omit the hint).
        assert!(x11_server_decorated_with_identity(
            Some(WmWindowType::Normal),
            false,
            "firefox",
            "Navigator",
            "Mozilla Firefox"
        ));
        assert!(x11_server_decorated_with_identity(
            Some(WmWindowType::Normal),
            false,
            "Nautilus",
            "nautilus",
            "Home"
        ));
        // Proton/Steam games must keep the normal Motif/fullscreen policy.
        assert!(x11_server_decorated_with_identity(
            Some(WmWindowType::Normal),
            false,
            "steam_app_123456",
            "steam_app_123456",
            "Some Game"
        ));
        // A client-side decoration request still wins for any app.
        assert!(!x11_server_decorated_with_identity(
            Some(WmWindowType::Normal),
            true,
            "firefox",
            "Navigator",
            "Mozilla Firefox"
        ));
    }

    #[test]
    fn x11_fixed_size_requires_identical_positive_bounds() {
        assert_eq!(
            x11_fixed_size(Some((320, 180)), Some((320, 180))),
            Some((320, 180))
        );
        assert_eq!(x11_fixed_size(Some((320, 180)), Some((640, 180))), None);
        assert_eq!(x11_fixed_size(Some((0, 180)), Some((0, 180))), None);
        assert_eq!(x11_fixed_size(None, Some((320, 180))), None);
        assert_eq!(x11_fixed_size(Some((320, 180)), None), None);
    }
}
