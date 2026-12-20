//! Screen tearing control (`wp_tearing_control_v1`) and explicit GPU sync
//! (`linux-drm-syncobj-v1`) helpers.
//!
//! Tearing control is small enough to live directly on top of
//! `wayland_protocols` (Smithay 0.7 ships no wrapper): a per-surface
//! double-buffered hint that a clean fullscreen window may use asynchronous
//! page flips. The explicit-sync half installs a pre-commit hook that turns a
//! client's `acquire_point` into a transaction blocker so a commit is not
//! applied until the GPU has finished producing its buffer.

use std::cell::RefCell;

use smithay::backend::renderer::sync::Fence;
use smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::{
    wp_tearing_control_manager_v1, wp_tearing_control_v1,
};
use smithay::reexports::wayland_server::backend::GlobalId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak as WlWeak,
};
use smithay::wayland::compositor::CompositorHandler;
use smithay::wayland::compositor::{
    self, Cacheable, SurfaceData, TraversalAction, add_blocker, add_pre_commit_hook, with_states,
    with_surface_tree_downward,
};
use smithay::wayland::drm_syncobj::DrmSyncobjCachedState;

/// Per-surface presentation hint requested by the client.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PresentationHint {
    /// Tear-free presentation synchronized to VBlank (the protocol default).
    #[default]
    Vsync,
    /// Minimal latency; tearing is acceptable.
    Async,
}

/// Double-buffered tearing hint state stored in a surface's cache.
#[derive(Clone, Copy, Debug, Default)]
pub struct TearingControlState {
    /// Hint that becomes current on the next commit.
    pending: PresentationHint,
    /// Hint currently in effect.
    current: PresentationHint,
}

impl Cacheable for TearingControlState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        Self {
            pending: self.pending,
            current: self.pending,
        }
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        into.current = self.current;
    }
}

/// `wp_tearing_control_manager_v1` global state.
#[derive(Debug)]
pub struct TearingControlManagerState {
    _global: GlobalId,
}

impl TearingControlManagerState {
    /// Registers the global on `display`.
    #[must_use]
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>
            + Dispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>
            + Dispatch<wp_tearing_control_v1::WpTearingControlV1, WlWeak<WlSurface>>
            + 'static,
    {
        let _global = display
            .create_global::<D, wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>(
                1,
                (),
            );
        Self { _global }
    }
}

fn tearing_control_exists(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<RefCell<Option<WlWeak<WlSurface>>>>()
            .is_some_and(|slot| slot.borrow().is_some())
    })
}

/// Whether any surface in the tree rooted at `surface` currently requests
/// `Async` presentation.
///
/// A game usually sets the hint on its toplevel; walking the tree also lets a
/// fullscreen subsurface opt in.
#[must_use]
pub fn surface_tree_wants_tearing(surface: &WlSurface) -> bool {
    let async_hint = std::cell::Cell::new(false);
    with_surface_tree_downward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_surface, states, _| {
            let hint = states
                .cached_state
                .get::<TearingControlState>()
                .current()
                .current;
            if hint == PresentationHint::Async {
                async_hint.set(true);
            }
        },
        |_, _, _| !async_hint.get(),
    );
    async_hint.get()
}

impl<D> GlobalDispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, (), D>
    for TearingControlManagerState
where
    D: GlobalDispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>
        + Dispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>
        + Dispatch<wp_tearing_control_v1::WpTearingControlV1, WlWeak<WlSurface>>,
{
    fn bind(
        _state: &mut D,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wp_tearing_control_manager_v1::WpTearingControlManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }
}

impl<D> Dispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, (), D>
    for TearingControlManagerState
where
    D: GlobalDispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>
        + Dispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>
        + Dispatch<wp_tearing_control_v1::WpTearingControlV1, WlWeak<WlSurface>>,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        resource: &wp_tearing_control_manager_v1::WpTearingControlManagerV1,
        request: wp_tearing_control_manager_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            wp_tearing_control_manager_v1::Request::GetTearingControl { id, surface } => {
                if tearing_control_exists(&surface) {
                    resource.post_error(
                        wp_tearing_control_manager_v1::Error::TearingControlExists as u32,
                        "the surface already has a tearing control object associated".to_string(),
                    );
                    return;
                }
                let control: wp_tearing_control_v1::WpTearingControlV1 =
                    data_init.init(id, surface.downgrade());
                with_states(&surface, |states| {
                    states
                        .data_map
                        .insert_if_missing(|| RefCell::new(Some(control.downgrade())));
                });
            }
            wp_tearing_control_manager_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl<D> Dispatch<wp_tearing_control_v1::WpTearingControlV1, WlWeak<WlSurface>, D>
    for TearingControlManagerState
where
    D: GlobalDispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>
        + Dispatch<wp_tearing_control_manager_v1::WpTearingControlManagerV1, ()>
        + Dispatch<wp_tearing_control_v1::WpTearingControlV1, WlWeak<WlSurface>>,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        resource: &wp_tearing_control_v1::WpTearingControlV1,
        request: wp_tearing_control_v1::Request,
        data: &WlWeak<WlSurface>,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let Ok(surface) = data.upgrade() else {
            let _ = resource;
            return;
        };
        match request {
            wp_tearing_control_v1::Request::SetPresentationHint { hint } => {
                let hint = match hint {
                    WEnum::Value(wp_tearing_control_v1::PresentationHint::Async) => {
                        PresentationHint::Async
                    }
                    WEnum::Value(_) | WEnum::Unknown(_) => PresentationHint::Vsync,
                };
                with_states(&surface, |states| {
                    let mut cached = states.cached_state.get::<TearingControlState>();
                    cached.pending().pending = hint;
                });
            }
            wp_tearing_control_v1::Request::Destroy => {
                with_states(&surface, |states| {
                    if let Some(slot) = states.data_map.get::<RefCell<Option<WlWeak<WlSurface>>>>()
                    {
                        slot.borrow_mut().take();
                    }
                    let mut cached = states.cached_state.get::<TearingControlState>();
                    cached.pending().pending = PresentationHint::Vsync;
                });
            }
            _ => unreachable!(),
        }
    }
}

/// Installs the explicit-sync pre-commit hook on `surface`.
///
/// A commit carrying a DRM syncobj acquire point is blocked until the timeline
/// point is signaled. The eventfd is polled through a `calloop` source that
/// clears the transaction once the GPU is done, so rendering never stalls on a
/// synchronous wait.
pub fn install_explicit_sync_hook(surface: &WlSurface) {
    add_pre_commit_hook::<crate::state::State, _>(surface, |state, dh, surface| {
        let acquire = with_states(surface, |states| {
            states
                .cached_state
                .get::<DrmSyncobjCachedState>()
                .pending()
                .acquire_point
                .clone()
        });
        let Some(acquire) = acquire else {
            return;
        };
        if compositor::is_sync_subsurface(surface) || acquire.is_signaled() {
            return;
        }
        // Without an event loop (bare State in tests) there is no way to wake
        // when the GPU finishes, so leave the commit unblocked rather than
        // wedging it forever.
        let Some(handle) = state.loop_handle() else {
            return;
        };
        let Some(client) = surface.client() else {
            return;
        };
        let Ok((blocker, source)) = acquire.generate_blocker() else {
            return;
        };
        let dh = dh.clone();
        // Install the wakeup before adding the blocker: if the loop is already
        // gone, inserting the source fails and we must leave the commit
        // unblocked rather than wedging it forever.
        if handle
            .insert_source(
                source,
                move |(), _, state: &mut crate::state::State| -> Result<(), std::io::Error> {
                    let client_state =
                        <crate::state::State as CompositorHandler>::client_compositor_state(
                            state, &client,
                        );
                    client_state.blocker_cleared(state, &dh);
                    // The blocked commit just became applicable; render it on
                    // this loop pass instead of waiting for an unrelated event.
                    state.mark_needs_redraw();
                    Ok(())
                },
            )
            .is_err()
        {
            return;
        }
        add_blocker(surface, blocker);
    });
}

#[allow(missing_docs)]
#[macro_export]
macro_rules! delegate_tearing_control {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::wp_tearing_control_manager_v1::WpTearingControlManagerV1: ()
        ] => crate::tearing::TearingControlManagerState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::wp_tearing_control_manager_v1::WpTearingControlManagerV1: ()
        ] => crate::tearing::TearingControlManagerState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::wp_tearing_control_v1::WpTearingControlV1: smithay::reexports::wayland_server::Weak<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>
        ] => crate::tearing::TearingControlManagerState);
    };
}

/// Publishes the preferred fractional scale to `surface` and its subsurface
/// tree, if the client created a `wp_fractional_scale_v1` object.
pub fn publish_fractional_scale(surface: &WlSurface, scale: f64) {
    with_surface_tree_downward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_surface, states: &SurfaceData, _| {
            smithay::wayland::fractional_scale::with_fractional_scale(states, |fractional| {
                fractional.set_preferred_scale(scale);
            });
        },
        |_, _, _| true,
    );
}
