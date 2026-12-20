//! Reusable native `ext-image-copy-capture-v1` DMA-BUF capture client.
//!
//! This crate contains the Wayland/GBM capture-session machinery shared by the
//! xdg-desktop-portal native ScreenCast backend and the DELIMA recorder. It
//! has no GTK, portal, PipeWire or unsafe FFI dependencies: it only negotiates
//! compositor constraints, allocates GBM DMA-BUF (or memfd `wl_shm`) buffers,
//! submits capture frames asynchronously and returns descriptors/events. No
//! pixel bytes are mapped or read here.
//!
//! Buffer ownership is explicit: the returned [`NativeBufferSlot`] keeps the
//! `wl_buffer`, GBM object and duplicated plane fds alive. Callers keep the
//! slot until the compositor has finished writing and, for encoder consumers,
//! until the frame has been encoded. Dropping the slot destroys the Wayland
//! buffer and closes the fds.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gbm::{BufferObjectFlags, Format as GbmFormat, Modifier as GbmModifier};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
    ext_image_copy_capture_session_v1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

/// DRM fourcc helpers.
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
pub const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;
pub const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;
/// `DRM_FORMAT_MOD_LINEAR`.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// `DRM_FORMAT_MOD_INVALID`.
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Error opening or driving a native capture session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeCaptureError {
    /// A required compositor interface is absent.
    Unsupported(String),
    /// The session failed or a protocol object is unusable.
    Failed(String),
    /// The compositor stopped the capture session.
    Stopped,
}

impl NativeCaptureError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unsupported(message) | Self::Failed(message) => message,
            Self::Stopped => "capture session stopped",
        }
    }
}

impl std::fmt::Display for NativeCaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for NativeCaptureError {}

/// Pixel encoding produced by the compositor for shm/GBM linear captures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureFormat {
    /// `DRM_FORMAT_ARGB8888` / `wl_shm` ARGB8888 / SPA `BGRA`.
    Bgra,
    /// `DRM_FORMAT_XRGB8888` / `wl_shm` XRGB8888 / SPA `BGRx`.
    Bgrx,
}

impl CaptureFormat {
    /// `wl_shm` format code.
    pub fn wl_format(self) -> u32 {
        match self {
            Self::Bgra => 0,
            Self::Bgrx => 1,
        }
    }

    /// The inverse of [`Self::wl_format`].
    pub fn from_wl_format(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Bgra),
            1 => Some(Self::Bgrx),
            _ => None,
        }
    }

    pub fn fourcc(self) -> u32 {
        match self {
            Self::Bgra => DRM_FORMAT_ARGB8888,
            Self::Bgrx => DRM_FORMAT_XRGB8888,
        }
    }
}

/// One dma-buf format advertised by the capture session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DmabufFormat {
    /// DRM fourcc code.
    pub fourcc: u32,
    /// DRM format modifiers.
    pub modifiers: Vec<u64>,
}

/// Chosen capture buffer kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferChoice {
    /// Zero-copy dma-buf.
    Dmabuf {
        /// DRM fourcc.
        fourcc: u32,
        /// DRM modifier.
        modifier: u64,
        /// Matching capture encoding when one maps to shm/SPA formats.
        encoding: Option<CaptureFormat>,
    },
    /// Shared-memory capture.
    Shm(CaptureFormat),
}

impl BufferChoice {
    pub fn fourcc(self) -> Option<u32> {
        match self {
            Self::Dmabuf { fourcc, .. } => Some(fourcc),
            Self::Shm(_) => None,
        }
    }

    pub fn modifier(self) -> Option<u64> {
        match self {
            Self::Dmabuf { modifier, .. } => Some(modifier),
            Self::Shm(_) => None,
        }
    }
}

/// Intersects the compositor's advertised constraints with local
/// capabilities. Linear modifier is preferred, then any concrete modifier,
/// with `wl_shm` as fallback.
pub fn choose_buffer(
    shm_formats: &[u32],
    dmabuf_formats: &[DmabufFormat],
    dmabuf_capable: bool,
) -> Option<BufferChoice> {
    if dmabuf_capable {
        for fourcc in [
            DRM_FORMAT_ARGB8888,
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_XBGR8888,
        ] {
            let Some(format) = dmabuf_formats.iter().find(|entry| entry.fourcc == fourcc) else {
                continue;
            };
            let modifier = if format.modifiers.contains(&DRM_FORMAT_MOD_LINEAR) {
                Some(DRM_FORMAT_MOD_LINEAR)
            } else {
                format
                    .modifiers
                    .iter()
                    .copied()
                    .find(|modifier| *modifier != DRM_FORMAT_MOD_INVALID)
            };
            if let Some(modifier) = modifier {
                let encoding = match fourcc {
                    DRM_FORMAT_ARGB8888 => Some(CaptureFormat::Bgra),
                    DRM_FORMAT_XRGB8888 => Some(CaptureFormat::Bgrx),
                    _ => None,
                };
                return Some(BufferChoice::Dmabuf {
                    fourcc,
                    modifier,
                    encoding,
                });
            }
        }
    }
    if shm_formats.contains(&CaptureFormat::Bgrx.wl_format()) {
        return Some(BufferChoice::Shm(CaptureFormat::Bgrx));
    }
    if shm_formats.contains(&CaptureFormat::Bgra.wl_format()) {
        return Some(BufferChoice::Shm(CaptureFormat::Bgra));
    }
    None
}

fn dmabuf_plane_info(
    fd: RawFd,
    offset: u32,
    stride: u32,
    height: u32,
) -> Result<PlaneInfo, String> {
    let size = stride
        .checked_mul(height)
        .filter(|size| *size != 0 && stride != 0)
        .ok_or_else(|| "empty stride or overflow".to_string())?;
    let maxsize = offset
        .checked_add(size)
        .ok_or_else(|| "plane layout overflows".to_string())?;
    Ok(PlaneInfo {
        fd,
        offset,
        stride: stride as i32,
        size,
        maxsize,
    })
}

/// Converts a monitor refresh in mHz to a bounded whole fps value.
pub fn refresh_mhz_to_fps(refresh_mhz: u32) -> u32 {
    let hz = if refresh_mhz == 0 {
        60
    } else if refresh_mhz.is_multiple_of(1000) {
        refresh_mhz / 1000
    } else {
        (refresh_mhz + 500) / 1000
    };
    hz.clamp(1, 240)
}

/// Caps a requested capture fps to the output refresh rate.
pub fn effective_capture_fps(requested_fps: u32, refresh_mhz: Option<u32>) -> u32 {
    let requested = requested_fps.clamp(1, 240);
    match refresh_mhz {
        Some(refresh) => requested.min(refresh_mhz_to_fps(refresh)),
        None => requested,
    }
}

/// Maps `cursor_mode` to the capture option: only `Embedded` (`2`) paints
/// the cursor into frames; `Hidden` (`1`) keeps the hardware cursor path.
pub fn cursor_option(cursor_mode: u32) -> ext_image_copy_capture_manager_v1::Options {
    if cursor_mode == 2 {
        ext_image_copy_capture_manager_v1::Options::PaintCursors
    } else {
        ext_image_copy_capture_manager_v1::Options::empty()
    }
}

/// Decodes the native-endian `dev_t` byte array from `dmabuf_device`.
pub fn decode_dev_t(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        8 => Some(u64::from_ne_bytes(bytes.try_into().ok()?)),
        4 => Some(u64::from(u32::from_ne_bytes(bytes.try_into().ok()?))),
        _ => None,
    }
}

/// glibc/Linux `dev_t` major component.
pub fn dev_major(device: u64) -> u32 {
    (((device >> 8) & 0xfff) | ((device >> 32) & !0xfff)) as u32
}

/// glibc/Linux `dev_t` minor component.
pub fn dev_minor(device: u64) -> u32 {
    ((device & 0xff) | ((device >> 12) & !0xff)) as u32
}

/// Finds the `renderD*` whose device id matches `device`.
pub fn find_render_node<'a>(
    device: u64,
    names: impl IntoIterator<Item = &'a str>,
    stat: impl Fn(&str) -> Option<(u32, u32)>,
) -> Option<String> {
    let wanted = (dev_major(device), dev_minor(device));
    let mut candidates: Vec<&str> = names
        .into_iter()
        .filter(|name| name.starts_with("renderD"))
        .collect();
    candidates.sort_unstable();
    candidates
        .into_iter()
        .find(|name| stat(name) == Some(wanted))
        .map(str::to_owned)
}

/// Resolves the render node for a `dmabuf_device` payload.
pub fn render_node_for_device(device: &[u8], dri_dir: &Path) -> Option<PathBuf> {
    let device = decode_dev_t(device)?;
    let names: Vec<String> = std::fs::read_dir(dri_dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect();
    let stat = |name: &str| -> Option<(u32, u32)> {
        let metadata = std::fs::metadata(dri_dir.join(name)).ok()?;
        let rdev = metadata.rdev();
        Some((dev_major(rdev), dev_minor(rdev)))
    };
    find_render_node(device, names.iter().map(String::as_str), stat).map(|name| dri_dir.join(name))
}

/// A damage rectangle in output-local physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRegion {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl DamageRegion {
    pub fn full(size: (u32, u32)) -> Self {
        Self {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        }
    }
}

pub fn clamp_region(region: DamageRegion, size: (u32, u32)) -> Option<DamageRegion> {
    if region.width == 0 || region.height == 0 || size.0 == 0 || size.1 == 0 {
        return None;
    }
    let x0 = i64::from(region.x).max(0);
    let y0 = i64::from(region.y).max(0);
    let x1 = (i64::from(region.x) + i64::from(region.width)).min(i64::from(size.0));
    let y1 = (i64::from(region.y) + i64::from(region.height)).min(i64::from(size.1));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(DamageRegion {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

/// Transform reported by the compositor for a completed frame.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FrameTransform {
    #[default]
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

fn presentation_time_ns(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) -> Option<u64> {
    let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|ns| ns.checked_add(u64::from(tv_nsec)))
}

impl FrameTransform {
    fn from_wl(transform: WEnum<wl_output::Transform>) -> Self {
        match transform {
            WEnum::Value(wl_output::Transform::_90) => Self::Rotate90,
            WEnum::Value(wl_output::Transform::_180) => Self::Rotate180,
            WEnum::Value(wl_output::Transform::_270) => Self::Rotate270,
            WEnum::Value(wl_output::Transform::Flipped) => Self::Flipped,
            WEnum::Value(wl_output::Transform::Flipped90) => Self::Flipped90,
            WEnum::Value(wl_output::Transform::Flipped180) => Self::Flipped180,
            WEnum::Value(wl_output::Transform::Flipped270) => Self::Flipped270,
            _ => Self::Normal,
        }
    }
}

/// Outcome of one `capture` request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameOutcome {
    Ready,
    FailedBufferConstraints,
    FailedStopped,
    FailedUnknown,
}

/// Complete protocol metadata for one finished frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameDetails {
    pub outcome: FrameOutcome,
    pub damage: Vec<DamageRegion>,
    pub transform: FrameTransform,
    /// Presentation timestamp in nanoseconds, when the compositor sent one.
    pub presentation_time_ns: Option<u64>,
}

/// One exported plane of a capture buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaneInfo {
    /// Borrowed fd valid while the owning [`NativeBufferSlot`] is alive.
    pub fd: RawFd,
    pub offset: u32,
    pub stride: i32,
    pub size: u32,
    pub maxsize: u32,
}

/// PipeWire-facing layout of the primary plane in [`PlaneInfo`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaneLayout {
    pub offset: u32,
    pub stride: i32,
    pub size: u32,
    pub maxsize: u32,
}

impl PlaneLayout {
    fn from_plane(plane: PlaneInfo) -> Self {
        Self {
            offset: plane.offset,
            stride: plane.stride,
            size: plane.size,
            maxsize: plane.maxsize,
        }
    }
}

/// Buffer descriptions produced for one capture slot.
#[derive(Clone, Debug)]
pub enum SlotBuffers {
    Dmabuf(Vec<PlaneInfo>),
    MemFd(PlaneInfo),
}

enum SlotPayload {
    Dmabuf {
        _bo: gbm::BufferObject<()>,
        _fds: Vec<OwnedFd>,
    },
    MemFd {
        _file: File,
    },
}

/// One allocated capture buffer. Dropping it destroys the Wayland buffer and
/// releases the backing GBM object/fds or memfd.
pub struct NativeBufferSlot {
    buffer: wl_buffer::WlBuffer,
    payload: SlotPayload,
    pub size: (u32, u32),
    pub format: CaptureFormat,
    pub generation: u64,
    /// Allocated layout of the primary plane, preserved for publication.
    pub layout: PlaneLayout,
}

impl NativeBufferSlot {
    pub fn wl_buffer(&self) -> wl_buffer::WlBuffer {
        self.buffer.clone()
    }

    pub fn release(self) {
        drop(self);
    }
}

impl Drop for NativeBufferSlot {
    fn drop(&mut self) {
        self.buffer.destroy();
        let _ = &self.payload;
    }
}

struct GbmContext {
    device: gbm::Device<File>,
    node: PathBuf,
}

#[derive(Default)]
struct CaptureDispatch {
    outputs: HashMap<u32, OutputInfo>,
    xdg_names: HashMap<u32, String>,
    buffer_size: Option<(u32, u32)>,
    shm_formats: Vec<u32>,
    dmabuf_device: Option<Vec<u8>>,
    dmabuf_formats: Vec<DmabufFormat>,
    constraints_ready: bool,
    constraint_generation: u64,
    stopped: bool,
    frame: Option<FrameOutcome>,
    frame_damage: Vec<DamageRegion>,
    frame_transform: FrameTransform,
    presentation_time_ns: Option<u64>,
}

#[derive(Clone, Debug, Default)]
struct OutputInfo {
    name: Option<String>,
    refresh_mhz: u32,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for CaptureDispatch {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for CaptureDispatch {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        let id = output.id().protocol_id();
        match event {
            wl_output::Event::Name { name } => {
                state.outputs.entry(id).or_default().name = Some(name);
            }
            wl_output::Event::Mode { refresh, .. } => {
                if refresh > 0 {
                    state.outputs.entry(id).or_default().refresh_mhz = refresh as u32;
                }
            }
            _ => {
                state.outputs.entry(id).or_default();
            }
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for CaptureDispatch {
    fn event(
        state: &mut Self,
        _output: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        parent: &u32,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::Name { name } = event {
            state.xdg_names.insert(*parent, name);
        }
    }
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, ()>
    for CaptureDispatch
{
    fn event(
        state: &mut Self,
        _session: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        match event {
            Event::BufferSize { width, height } => {
                state.buffer_size = Some((width, height));
            }
            Event::ShmFormat { format } => {
                let raw = match format {
                    WEnum::Value(format) => format as u32,
                    WEnum::Unknown(raw) => raw,
                };
                if !state.shm_formats.contains(&raw) {
                    state.shm_formats.push(raw);
                }
            }
            Event::DmabufDevice { device } => {
                state.dmabuf_device = Some(device);
            }
            Event::DmabufFormat { format, modifiers } => {
                let modifiers = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|bytes| u64::from_ne_bytes(*bytes))
                    .collect();
                state.dmabuf_formats.push(DmabufFormat {
                    fourcc: format,
                    modifiers,
                });
            }
            Event::Done => {
                state.constraints_ready = true;
                state.constraint_generation = state.constraint_generation.wrapping_add(1);
            }
            Event::Stopped => {
                state.stopped = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, ()> for CaptureDispatch {
    fn event(
        state: &mut Self,
        _frame: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::{Event, FailureReason};
        match event {
            Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                if x >= 0
                    && y >= 0
                    && width > 0
                    && height > 0
                    && let Some(region) = clamp_region(
                        DamageRegion {
                            x,
                            y,
                            width: width as u32,
                            height: height as u32,
                        },
                        state.buffer_size.unwrap_or((u32::MAX, u32::MAX)),
                    )
                {
                    state.frame_damage.push(region);
                }
            }
            Event::Transform { transform } => {
                state.frame_transform = FrameTransform::from_wl(transform);
            }
            Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                state.presentation_time_ns = presentation_time_ns(tv_sec_hi, tv_sec_lo, tv_nsec);
            }
            Event::Ready => state.frame = Some(FrameOutcome::Ready),
            Event::Failed { reason } => {
                state.frame = Some(match reason {
                    WEnum::Value(FailureReason::BufferConstraints) => {
                        FrameOutcome::FailedBufferConstraints
                    }
                    WEnum::Value(FailureReason::Stopped) => FrameOutcome::FailedStopped,
                    _ => FrameOutcome::FailedUnknown,
                });
            }
            _ => {}
        }
    }
}

delegate_noop!(CaptureDispatch: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(CaptureDispatch: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);
delegate_noop!(CaptureDispatch: ignore zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1);
delegate_noop!(CaptureDispatch: ignore wl_shm::WlShm);
delegate_noop!(CaptureDispatch: ignore wl_shm_pool::WlShmPool);
delegate_noop!(CaptureDispatch: ignore wl_buffer::WlBuffer);
delegate_noop!(
    CaptureDispatch: ignore ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1
);
delegate_noop!(CaptureDispatch: ignore ext_image_capture_source_v1::ExtImageCaptureSourceV1);
delegate_noop!(
    CaptureDispatch: ignore ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1
);

/// One open native capture session.
pub struct NativeCaptureSession {
    connection: Connection,
    queue: EventQueue<CaptureDispatch>,
    qh: QueueHandle<CaptureDispatch>,
    shm: wl_shm::WlShm,
    session: ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    dispatch: CaptureDispatch,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    gbm: Option<GbmContext>,
    choice: BufferChoice,
    stopped: bool,
    preferred: CaptureFormat,
    selected_output: u32,
    frame: Option<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1>,
}

impl NativeCaptureSession {
    /// Opens a capture session for `monitor` and waits for constraints.
    pub fn open(monitor: &str, include_cursor: bool) -> Result<Self, NativeCaptureError> {
        let connection = connect_display()?;
        let (globals, mut queue) = registry_queue_init::<CaptureDispatch>(&connection)
            .map_err(|error| NativeCaptureError::Unsupported(format!("Wayland registry: {error}")))?;
        let qh = queue.handle();

        let advertised: Vec<(String, u32, u32)> = globals.contents().with_list(|list| {
            list.iter()
                .map(|global| (global.interface.clone(), global.name, global.version))
                .collect()
        });
        let has_interface =
            |name: &str| advertised.iter().any(|(interface, _, _)| interface == name);
        let required = [
            "wl_output",
            "wl_shm",
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1::interface()
                .name,
            ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1::interface().name,
        ];
        for interface in required {
            if !has_interface(interface) {
                return Err(NativeCaptureError::Unsupported(format!(
                    "{interface} is not advertised"
                )));
            }
        }

        let shm = globals
            .bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ())
            .map_err(|error| NativeCaptureError::Failed(format!("bind wl_shm: {error}")))?;
        let source_manager = globals
            .bind::<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1, _, _>(
                &qh,
                1..=1,
                (),
            )
            .map_err(|error| {
                NativeCaptureError::Failed(format!("bind capture source manager: {error}"))
            })?;
        let capture_manager = globals
            .bind::<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, _, _>(
                &qh,
                1..=1,
                (),
            )
            .map_err(|error| {
                NativeCaptureError::Failed(format!("bind image copy capture: {error}"))
            })?;
        let xdg_manager =
            if has_interface(zxdg_output_manager_v1::ZxdgOutputManagerV1::interface().name) {
                globals
                    .bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(&qh, 1..=3, ())
                    .ok()
            } else {
                None
            };
        let dmabuf = if has_interface(zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1::interface().name) {
            globals
                .bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(&qh, 3..=5, ())
                .ok()
        } else {
            None
        };

        let outputs: Vec<(u32, u32, wl_output::WlOutput)> = advertised
            .iter()
            .filter(|(interface, _, _)| interface == "wl_output")
            .map(|(_, name, version)| {
                let output = globals.registry().bind::<wl_output::WlOutput, (), _>(
                    *name,
                    (*version).min(4),
                    &qh,
                    (),
                );
                (*name, *version, output)
            })
            .collect();
        let mut dispatch = CaptureDispatch::default();
        queue
            .roundtrip(&mut dispatch)
            .map_err(|error| NativeCaptureError::Failed(format!("enumerate outputs: {error}")))?;

        if let Some(manager) = &xdg_manager {
            for (_, _, output) in &outputs {
                let _ = manager.get_xdg_output(output, &qh, output.id().protocol_id());
            }
            let _ = queue.roundtrip(&mut dispatch);
        }

        let selected = outputs
            .iter()
            .find(|(_, _, output)| {
                let id = output.id().protocol_id();
                dispatch
                    .outputs
                    .get(&id)
                    .and_then(|info| info.name.as_deref())
                    .or_else(|| dispatch.xdg_names.get(&id).map(String::as_str))
                    == Some(monitor)
            })
            .or_else(|| (outputs.len() == 1).then(|| &outputs[0]))
            .ok_or_else(|| {
                NativeCaptureError::Failed(format!("output `{monitor}` is not advertised"))
            })?;

        let selected_output = selected.2.id().protocol_id();
        let source = source_manager.create_source(&selected.2, &qh, ());
        let options = cursor_option(if include_cursor { 2 } else { 1 });
        let session = capture_manager.create_session(&source, options, &qh, ());
        for _ in 0..300 {
            queue
                .roundtrip(&mut dispatch)
                .map_err(|error| {
                    NativeCaptureError::Failed(format!("capture constraints: {error}"))
                })?;
            if dispatch.constraints_ready || dispatch.stopped {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if dispatch.stopped {
            return Err(NativeCaptureError::Failed(
                "capture session stopped before constraints arrived".to_string(),
            ));
        }
        if !dispatch.constraints_ready {
            return Err(NativeCaptureError::Failed(
                "capture session did not advertise constraints".to_string(),
            ));
        }
        let gbm = dmabuf
            .as_ref()
            .and(dispatch.dmabuf_device.as_deref())
            .and_then(open_gbm);
        let mut choice = choose_buffer(
            &dispatch.shm_formats,
            &dispatch.dmabuf_formats,
            gbm.is_some(),
        )
        .ok_or_else(|| {
            NativeCaptureError::Failed("capture session advertises no usable format".to_string())
        })?;
        if let BufferChoice::Dmabuf {
            fourcc, modifier, ..
        } = choice
            && !gbm
                .as_ref()
                .is_some_and(|gbm| dmabuf_supported(gbm, fourcc, modifier))
        {
            choice = choose_buffer(&dispatch.shm_formats, &dispatch.dmabuf_formats, false)
                .ok_or_else(|| {
                    NativeCaptureError::Failed(
                        "capture session advertises no usable shm fallback".to_string(),
                    )
                })?;
        }
        let preferred = match choice {
            BufferChoice::Shm(format) => format,
            BufferChoice::Dmabuf {
                encoding: Some(encoding),
                ..
            } => encoding,
            BufferChoice::Dmabuf { .. } => CaptureFormat::Bgrx,
        };
        match choice {
            BufferChoice::Dmabuf {
                fourcc, modifier, ..
            } => eprintln!(
                "xdg-desktop-portal-delima: capture session is zero-copy (fourcc={fourcc:#x}, modifier={modifier:#x}, render node={})",
                gbm.as_ref().map_or_else(
                    || "unknown".to_string(),
                    |gbm| gbm.node.display().to_string()
                )
            ),
            BufferChoice::Shm(format) => {
                let reason = if dispatch.dmabuf_formats.is_empty() {
                    "compositor advertises no DMA-BUF formats"
                } else if dmabuf.is_none() {
                    "zwp_linux_dmabuf_v1 is not advertised"
                } else if gbm.is_none() {
                    "no usable DRM render node for dmabuf_device"
                } else {
                    "no compatible (fourcc, modifier) for the render node"
                };
                eprintln!(
                    "xdg-desktop-portal-delima: using shm capture ({reason}, format={:?})",
                    format
                );
            }
        }

        Ok(Self {
            connection,
            queue,
            qh,
            shm,
            session,
            dispatch,
            dmabuf,
            gbm,
            choice,
            stopped: false,
            preferred,
            selected_output,
            frame: None,
        })
    }

    pub fn choice(&self) -> BufferChoice {
        self.choice
    }

    pub fn preferred_format(&self) -> CaptureFormat {
        self.preferred
    }

    /// Shm formats advertised by the compositor encoded as `wl_shm` values.
    pub fn shm_formats(&self) -> &[u32] {
        &self.dispatch.shm_formats
    }

    pub fn connection_fd(&self) -> RawFd {
        self.connection.as_fd().as_raw_fd()
    }

    pub fn buffer_size(&self) -> Option<(u32, u32)> {
        self.dispatch.buffer_size
    }

    /// DRM render node selected for the capture session's GBM device.
    pub fn render_node_path(&self) -> Option<PathBuf> {
        self.gbm.as_ref().map(|gbm| gbm.node.clone())
    }

    pub fn output_refresh_mhz(&self) -> Option<u32> {
        self.dispatch
            .outputs
            .get(&self.selected_output)
            .map(|output| output.refresh_mhz)
            .filter(|refresh| *refresh > 0)
    }

    pub fn width(&self) -> u32 {
        self.dispatch.buffer_size.map_or(0, |size| size.0)
    }

    pub fn height(&self) -> u32 {
        self.dispatch.buffer_size.map_or(0, |size| size.1)
    }

    pub fn constraint_generation(&self) -> u64 {
        self.dispatch.constraint_generation
    }

    pub fn is_stopped(&self) -> bool {
        self.dispatch.stopped || self.stopped
    }

    pub fn mark_stopped(&mut self) {
        self.stopped = true;
    }

    pub fn is_dmabuf(&self) -> bool {
        matches!(self.choice, BufferChoice::Dmabuf { .. })
    }

    /// Waits up to `timeout` for Wayland socket readiness, then dispatches
    /// pending events. Never blocks longer than the timeout.
    pub fn pump_read_timeout(&mut self, timeout: Duration) -> Result<bool, String> {
        let borrowed = self.connection.as_fd();
        let mut fds = [rustix::event::PollFd::new(
            &borrowed,
            rustix::event::PollFlags::IN,
        )];
        let timespec = rustix::event::Timespec {
            tv_sec: timeout.as_secs().min(i64::MAX as u64) as _,
            tv_nsec: timeout.subsec_nanos() as _,
        };
        let ready = rustix::event::poll(&mut fds, Some(&timespec))
            .map_err(|error| format!("Wayland poll: {error}"))?;
        if ready == 0 {
            return Ok(false);
        }
        self.pump_read()?;
        Ok(true)
    }

    /// Reads and dispatches available Wayland events without blocking.
    pub fn pump_read(&mut self) -> Result<(), String> {
        if let Some(guard) = self.connection.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(format!("Wayland read: {error}")),
            }
        }
        self.queue
            .dispatch_pending(&mut self.dispatch)
            .map_err(|error| format!("Wayland dispatch: {error}"))?;
        self.connection
            .flush()
            .map_err(|error| format!("Wayland flush: {error}"))?;
        if self.dispatch.stopped {
            self.stopped = true;
        }
        Ok(())
    }

    /// Allocates Wayland + GBM/memfd resources for one capture buffer.
    pub fn allocate_slot(
        &mut self,
        size: (u32, u32),
        generation: u64,
        dmabuf_offered: bool,
        negotiated: Option<CaptureFormat>,
    ) -> Result<(NativeBufferSlot, SlotBuffers), String> {
        if size.0 == 0 || size.1 == 0 {
            return Err("capture size is empty".to_string());
        }
        if let BufferChoice::Dmabuf {
            fourcc,
            modifier,
            encoding,
        } = self.choice
            && dmabuf_offered
        {
            let format = match (negotiated, encoding) {
                (Some(negotiated), Some(expected)) if negotiated == expected => negotiated,
                _ => {
                    return Err(format!(
                        "negotiated {negotiated:?} does not match the dmabuf fourcc {fourcc:#x}"
                    ));
                }
            };
            let (slot, planes) =
                self.allocate_dmabuf(size, generation, fourcc, modifier, format)?;
            return Ok((slot, SlotBuffers::Dmabuf(planes)));
        }
        let format = negotiated
            .filter(|format| {
                self.dispatch
                    .shm_formats
                    .contains(&format.wl_format())
            })
            .or_else(|| self.shm_format())
            .ok_or("compositor offers no wl_shm format for the shared-memory fallback")?;
        let (slot, plane) = self.allocate_memfd(size, generation, format)?;
        Ok((slot, SlotBuffers::MemFd(plane)))
    }

    /// Allocates one DMA-BUF slot using the negotiated fourcc/modifier. Used
    /// by the recorder transport, which does not negotiate PipeWire formats.
    pub fn allocate_dmabuf_slot(
        &mut self,
        size: (u32, u32),
        generation: u64,
    ) -> Result<(NativeBufferSlot, Vec<PlaneInfo>), String> {
        let BufferChoice::Dmabuf {
            fourcc,
            modifier,
            encoding,
        } = self.choice
        else {
            return Err("capture session is not using DMA-BUF".to_string());
        };
        self.allocate_dmabuf(
            size,
            generation,
            fourcc,
            modifier,
            encoding.unwrap_or(self.preferred),
        )
    }

    fn shm_format(&self) -> Option<CaptureFormat> {
        if self
            .dispatch
            .shm_formats
            .contains(&self.preferred.wl_format())
        {
            return Some(self.preferred);
        }
        let other = match self.preferred {
            CaptureFormat::Bgrx => CaptureFormat::Bgra,
            CaptureFormat::Bgra => CaptureFormat::Bgrx,
        };
        self.dispatch
            .shm_formats
            .contains(&other.wl_format())
            .then_some(other)
    }

    fn allocate_dmabuf(
        &mut self,
        size: (u32, u32),
        generation: u64,
        fourcc: u32,
        modifier: u64,
        capture_format: CaptureFormat,
    ) -> Result<(NativeBufferSlot, Vec<PlaneInfo>), String> {
        let gbm = self.gbm.as_ref().ok_or("GBM device unavailable")?;
        let dmabuf = self
            .dmabuf
            .as_ref()
            .ok_or("zwp_linux_dmabuf_v1 unavailable")?;
        let format = GbmFormat::try_from(fourcc)
            .map_err(|error| format!("unsupported fourcc {fourcc:#x}: {error}"))?;
        let flags = BufferObjectFlags::empty();
        let modifiers = || std::iter::once(GbmModifier::from(modifier));
        let bo = match gbm.device.create_buffer_object_with_modifiers2::<()>(
            size.0,
            size.1,
            format,
            modifiers(),
            flags,
        ) {
            Ok(bo) => bo,
            Err(first) if modifier == DRM_FORMAT_MOD_LINEAR => gbm
                .device
                .create_buffer_object::<()>(size.0, size.1, format, flags)
                .map_err(|second| {
                    format!(
                        "allocate {}x{} dmabuf (modifier={modifier:#x}): {first}; plain: {second}",
                        size.0, size.1
                    )
                })?,
            Err(error) => {
                return Err(format!(
                    "allocate {}x{} dmabuf with modifier {modifier:#x}: {error}",
                    size.0, size.1
                ));
            }
        };
        let actual_modifier: u64 = bo.modifier().into();
        if actual_modifier != modifier {
            return Err(format!(
                "gbm returned modifier {actual_modifier:#x}, negotiated {modifier:#x}"
            ));
        }
        let plane_count = bo.plane_count();
        if plane_count == 0 || plane_count > 4 {
            return Err(format!("gbm exported {plane_count} planes"));
        }
        let params = dmabuf.create_params(&self.qh, ());
        let mut fds = Vec::with_capacity(plane_count as usize);
        let mut planes = Vec::with_capacity(plane_count as usize);
        for plane in 0..plane_count {
            let fd = bo
                .fd_for_plane(plane as i32)
                .map_err(|_| format!("export dmabuf plane {plane}"))?;
            let stride = bo.stride_for_plane(plane as i32);
            let offset = bo.offset(plane as i32);
            let info = dmabuf_plane_info(fd.as_raw_fd(), offset, stride, size.1)
                .map_err(|error| format!("plane {plane}: {error}"))?;
            params.add(
                fd.as_fd(),
                plane,
                info.offset,
                stride,
                (actual_modifier >> 32) as u32,
                actual_modifier as u32,
            );
            planes.push(info);
            fds.push(fd);
        }
        let buffer = params.create_immed(
            size.0 as i32,
            size.1 as i32,
            fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
            &self.qh,
            (),
        );
        params.destroy();
        self.connection
            .flush()
            .map_err(|error| format!("Wayland flush: {error}"))?;
        let primary = planes
            .first()
            .copied()
            .ok_or_else(|| "gbm exported no planes".to_string())?;
        let layout = PlaneLayout::from_plane(primary);
        Ok((
            NativeBufferSlot {
                buffer,
                payload: SlotPayload::Dmabuf { _bo: bo, _fds: fds },
                size,
                format: capture_format,
                generation,
                layout,
            },
            planes,
        ))
    }

    fn allocate_memfd(
        &mut self,
        size: (u32, u32),
        generation: u64,
        format: CaptureFormat,
    ) -> Result<(NativeBufferSlot, PlaneInfo), String> {
        let bytes = usize::try_from(size.0)
            .ok()
            .and_then(|width| width.checked_mul(usize::try_from(size.1).ok()?))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| "frame size overflows".to_string())?;
        let fd = rustix::fs::memfd_create("delima-screencast", rustix::fs::MemfdFlags::CLOEXEC)
            .map_err(|error| format!("memfd_create: {error}"))?;
        let file = File::from(fd);
        file.set_len(bytes as u64)
            .map_err(|error| format!("size capture memfd: {error}"))?;
        let raw_fd = file.as_raw_fd();
        let pool = self
            .shm
            .create_pool(file.as_fd(), bytes as i32, &self.qh, ());
        let wl_format = match format {
            CaptureFormat::Bgra => wl_shm::Format::Argb8888,
            CaptureFormat::Bgrx => wl_shm::Format::Xrgb8888,
        };
        let stride = size.0 as i32 * 4;
        let buffer = pool.create_buffer(
            0,
            size.0 as i32,
            size.1 as i32,
            stride,
            wl_format,
            &self.qh,
            (),
        );
        pool.destroy();
        let plane = PlaneInfo {
            fd: raw_fd,
            offset: 0,
            stride,
            size: bytes as u32,
            maxsize: bytes as u32,
        };
        Ok((
            NativeBufferSlot {
                buffer,
                payload: SlotPayload::MemFd { _file: file },
                size,
                format,
                generation,
                layout: PlaneLayout::from_plane(plane),
            },
            plane,
        ))
    }

    /// Starts one asynchronous capture frame into `buffer`.
    pub fn start_frame(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
        damage: &[DamageRegion],
    ) -> Result<(), NativeCaptureError> {
        if self.dispatch.stopped || self.stopped {
            self.stopped = true;
            return Err(NativeCaptureError::Stopped);
        }
        if self.frame.is_some() {
            return Err(NativeCaptureError::Failed(
                "a capture frame is already in flight".to_string(),
            ));
        }
        let frame = self.session.create_frame(&self.qh, ());
        frame.attach_buffer(buffer);
        for region in damage {
            let width = i32::try_from(region.width).unwrap_or(i32::MAX).max(1);
            let height = i32::try_from(region.height).unwrap_or(i32::MAX).max(1);
            frame.damage_buffer(region.x, region.y, width, height);
        }
        self.dispatch.frame = None;
        self.dispatch.frame_damage.clear();
        self.dispatch.frame_transform = FrameTransform::Normal;
        self.dispatch.presentation_time_ns = None;
        frame.capture();
        if let Err(error) = self.connection.flush() {
            frame.destroy();
            return Err(NativeCaptureError::Failed(format!(
                "Wayland flush: {error}"
            )));
        }
        self.frame = Some(frame);
        Ok(())
    }

    /// Takes the completed frame and its metadata, destroying the protocol
    /// frame object.
    pub fn take_outcome_details(&mut self) -> Option<FrameDetails> {
        let outcome = self.dispatch.frame.take()?;
        if let Some(frame) = self.frame.take() {
            frame.destroy();
            let _ = self.connection.flush();
        }
        Some(FrameDetails {
            outcome,
            damage: std::mem::take(&mut self.dispatch.frame_damage),
            transform: self.dispatch.frame_transform,
            presentation_time_ns: self.dispatch.presentation_time_ns.take(),
        })
    }

    /// Convenience wrapper preserving the portal's `(outcome, damage)` API.
    pub fn take_outcome(&mut self) -> Option<(FrameOutcome, Vec<DamageRegion>)> {
        let details = self.take_outcome_details()?;
        Some((details.outcome, details.damage))
    }

    pub fn cancel_frame(&mut self) {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
            let _ = self.connection.flush();
        }
        self.dispatch.frame = None;
        self.dispatch.frame_damage.clear();
        self.dispatch.presentation_time_ns = None;
    }
}

impl Drop for NativeCaptureSession {
    fn drop(&mut self) {
        self.cancel_frame();
        self.session.destroy();
        let _ = self.connection.flush();
    }
}

fn open_gbm(device: &[u8]) -> Option<GbmContext> {
    let node = render_node_for_device(device, Path::new("/dev/dri"))?;
    let file = OpenOptions::new().read(true).write(true).open(&node).ok()?;
    let device = gbm::Device::new(file).ok()?;
    Some(GbmContext { device, node })
}

fn dmabuf_supported(gbm: &GbmContext, fourcc: u32, modifier: u64) -> bool {
    let Ok(format) = GbmFormat::try_from(fourcc) else {
        return false;
    };
    gbm.device
        .format_modifier_plane_count(format, GbmModifier::from(modifier))
        .is_some_and(|planes| planes > 0)
}

fn runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(dir);
        if !dir.as_os_str().is_empty() {
            return dir;
        }
    }
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("Uid:")?;
                rest.split_whitespace().next()?.parse::<u32>().ok()
            })
        })
        .unwrap_or(1000);
    PathBuf::from(format!("/run/user/{uid}"))
}

fn display_path(runtime: &Path, name: &str) -> PathBuf {
    let path = Path::new(name);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        runtime.join(OsStr::new(name))
    }
}

fn wayland_display_candidates(
    runtime_dir: Option<&Path>,
    env_display: Option<&OsStr>,
) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut push = |name: &str| {
        let trimmed = name.trim();
        if !trimmed.is_empty() && !candidates.iter().any(|existing| existing == trimmed) {
            candidates.push(trimmed.to_owned());
        }
    };
    if let Some(display) = env_display.and_then(OsStr::to_str) {
        push(display);
    }
    if let Some(dir) = runtime_dir
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        let mut scanned = Vec::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !name.starts_with("wayland-") {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_socket() {
                scanned.push(name.to_owned());
            }
        }
        scanned.sort_by_key(|name| {
            let suffix = name
                .strip_prefix("wayland-")
                .and_then(|rest| rest.parse::<u32>().ok());
            (suffix.unwrap_or(u32::MAX), name.clone())
        });
        for name in scanned {
            push(&name);
        }
    }
    candidates
}

fn connect_display() -> Result<Connection, NativeCaptureError> {
    let runtime = runtime_dir();
    let env_display = std::env::var_os("WAYLAND_DISPLAY");
    let candidates = wayland_display_candidates(Some(&runtime), env_display.as_deref());
    if candidates.is_empty() {
        return Err(NativeCaptureError::Unsupported(
            "no Wayland display socket found".to_string(),
        ));
    }
    let mut last_error = String::new();
    for name in candidates {
        let path = display_path(&runtime, &name);
        let stream = match UnixStream::connect(&path) {
            Ok(stream) => stream,
            Err(error) => {
                last_error = format!("{}: {error}", path.display());
                continue;
            }
        };
        match Connection::from_socket(stream) {
            Ok(connection) => return Ok(connection),
            Err(error) => last_error = format!("{}: {error}", path.display()),
        }
    }
    Err(NativeCaptureError::Unsupported(format!(
        "could not connect to the Wayland display ({last_error})"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dev(major: u32, minor: u32) -> u64 {
        (u64::from(major & 0xfff) << 8)
            | u64::from(minor & 0xff)
            | (u64::from(major & !0xfff) << 32)
            | (u64::from(minor & !0xff) << 12)
    }

    #[test]
    fn dmabuf_format_choice_and_modifier_preference() {
        let dmabuf = vec![
            DmabufFormat {
                fourcc: DRM_FORMAT_XRGB8888,
                modifiers: vec![DRM_FORMAT_MOD_INVALID],
            },
            DmabufFormat {
                fourcc: DRM_FORMAT_ARGB8888,
                modifiers: vec![4, DRM_FORMAT_MOD_LINEAR],
            },
        ];
        assert_eq!(
            choose_buffer(&[0, 1], &dmabuf, true),
            Some(BufferChoice::Dmabuf {
                fourcc: DRM_FORMAT_ARGB8888,
                modifier: DRM_FORMAT_MOD_LINEAR,
                encoding: Some(CaptureFormat::Bgra),
            })
        );
        assert_eq!(
            choose_buffer(&[0, 1], &dmabuf, false),
            Some(BufferChoice::Shm(CaptureFormat::Bgrx))
        );
        assert_eq!(
            choose_buffer(&[0], &[], false),
            Some(BufferChoice::Shm(CaptureFormat::Bgra))
        );
        assert_eq!(choose_buffer(&[], &[], false), None);
    }

    #[test]
    fn render_node_lookup_matches_device_id() {
        let device = test_dev(226, 129);
        assert_eq!(dev_major(device), 226);
        assert_eq!(dev_minor(device), 129);
        assert_eq!(decode_dev_t(&device.to_ne_bytes()), Some(device));
        assert_eq!(decode_dev_t(&[0u8; 3]), None);
        assert_eq!(
            find_render_node(
                device,
                ["card0", "renderD129"],
                |name| (name == "renderD129").then_some((226, 129)),
            ),
            Some("renderD129".to_owned())
        );
    }

    #[test]
    fn dmabuf_plane_info_and_slot_layout_preserve_padded_geometry() {
        let padded = dmabuf_plane_info(3, 0, 5632, 768).expect("padded plane");
        assert_eq!(
            (padded.fd, padded.offset, padded.stride, padded.size, padded.maxsize),
            (3, 0, 5632, 5632 * 768, 5632 * 768)
        );
        assert_eq!(
            PlaneLayout::from_plane(padded),
            PlaneLayout {
                offset: 0,
                stride: 5632,
                size: 5632 * 768,
                maxsize: 5632 * 768,
            }
        );

        let offset_plane = dmabuf_plane_info(4, 4096, 128, 2).expect("offset plane");
        assert_eq!(
            (
                offset_plane.offset,
                offset_plane.stride,
                offset_plane.size,
                offset_plane.maxsize
            ),
            (4096, 128, 256, 4352)
        );
        assert_eq!(
            PlaneLayout::from_plane(offset_plane),
            PlaneLayout {
                offset: 4096,
                stride: 128,
                size: 256,
                maxsize: 4352,
            }
        );
        assert!(dmabuf_plane_info(5, 0, 0, 768).is_err());
        assert!(dmabuf_plane_info(5, u32::MAX, 1, 2).is_err());
    }

    #[test]
    fn frame_metadata_parses_presentation_time_and_transform() {
        assert_eq!(
            presentation_time_ns(1, 2, 500),
            Some((1u64 << 32 | 2) * 1_000_000_000 + 500)
        );
        assert_eq!(presentation_time_ns(u32::MAX, u32::MAX, 0), None);
        let normal = FrameTransform::from_wl(WEnum::Value(wl_output::Transform::Normal));
        assert_eq!(normal, FrameTransform::Normal);
        let rotated = FrameTransform::from_wl(WEnum::Value(wl_output::Transform::_90));
        assert_eq!(rotated, FrameTransform::Rotate90);
        let flipped = FrameTransform::from_wl(WEnum::Value(wl_output::Transform::Flipped180));
        assert_eq!(flipped, FrameTransform::Flipped180);
    }

    #[test]
    fn refresh_rate_maps_to_bounded_fps_and_caps_requests() {
        assert_eq!(refresh_mhz_to_fps(60_000), 60);
        assert_eq!(refresh_mhz_to_fps(59_940), 60);
        assert_eq!(refresh_mhz_to_fps(144_000), 144);
        assert_eq!(refresh_mhz_to_fps(0), 60);
        assert_eq!(effective_capture_fps(120, Some(60_000)), 60);
        assert_eq!(effective_capture_fps(30, Some(144_000)), 30);
    }

    #[test]
    fn damage_is_clamped_to_buffer() {
        assert_eq!(
            clamp_region(
                DamageRegion {
                    x: -5,
                    y: -2,
                    width: 20,
                    height: 10,
                },
                (10, 10),
            ),
            Some(DamageRegion {
                x: 0,
                y: 0,
                width: 10,
                height: 8,
            })
        );
        assert_eq!(clamp_region(DamageRegion::full((0, 10)), (0, 10)), None);
    }
}
