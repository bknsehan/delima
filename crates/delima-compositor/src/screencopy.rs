//! Server side of `zwlr_screencopy_manager_v1` (version 3).
//!
//! Clients request a frame for an output (optionally a logical region and with
//! the cursor composited), attach a `wl_shm` buffer with `copy` or
//! `copy_with_damage`, and receive `flags` + `ready` once the offscreen
//! readback has been copied into that buffer. The compositor services pending
//! frames from its render tick, where the GL renderer and scene live; no capture
//! work happens when there are no pending frames.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use smithay::backend::renderer::gles::GlesRenderer;
use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::{
    zwlr_screencopy_frame_v1::{self, Flags, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_shm::Format;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Logical, Physical, Point, Rectangle, Size};
use smithay::wayland::shm::{BufferData, with_buffer_contents_mut};
use tracing::{debug, warn};

use crate::capture_pipeline::{CaptureKey, CapturePipeline, CpuPixels};
use crate::scene::Scene;
use crate::state::State;

/// A frame target snapshotted when the client creates the screencopy frame.
#[derive(Clone, Debug)]
struct CaptureTarget {
    /// Output name used in the shared capture compatibility key.
    output: String,
    /// Global logical origin of the output.
    origin: Point<i32, Logical>,
    /// Physical output size.
    size: Size<i32, Physical>,
    /// Fractional output scale.
    scale: f64,
    /// Clamped output-local physical capture region.
    region: Rectangle<i32, Physical>,
}

/// Mutable state shared with the frame object's protocol data.
struct FrameRequestState {
    /// A `copy`/`copy_with_damage` request has been received.
    started: bool,
    /// Buffer attached by that request, taken once the frame is serviced.
    buffer: Option<WlBuffer>,
    /// Whether to wait for scene/cursor damage before copying.
    with_damage: bool,
    /// Scene epoch observed when the request arrived.
    wait_scene_epoch: u64,
    /// Cursor epoch observed when the request arrived.
    wait_cursor_epoch: u64,
}

struct FrameShared {
    inner: Mutex<FrameRequestState>,
}

impl FrameShared {
    fn new() -> Self {
        Self {
            inner: Mutex::new(FrameRequestState {
                started: false,
                buffer: None,
                with_damage: false,
                wait_scene_epoch: 0,
                wait_cursor_epoch: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, FrameRequestState> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// One frame waiting for its `copy` request to be serviced.
struct PendingFrame {
    frame: ZwlrScreencopyFrameV1,
    shared: Arc<FrameShared>,
    target: Option<CaptureTarget>,
    include_cursor: bool,
}

/// Pending screencopy frames owned by the compositor state.
#[derive(Default)]
pub struct ScreencopyState {
    pending: Vec<PendingFrame>,
}

impl ScreencopyState {
    fn remove_frame(&mut self, id: &ObjectId) {
        self.pending.retain(|entry| entry.frame.id() != *id);
    }

    /// Number of live pending frames, for the capture-cost guard.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Whether any pending frame already received its copy request.
    #[cfg(test)]
    pub(crate) fn pending_started(&self) -> bool {
        self.pending.iter().any(|entry| entry.shared.lock().started)
    }

    /// Fails every pending frame; used when the session locks so an in-flight
    /// capture can never expose the desktop after the lock transition.
    pub(crate) fn fail_all(&mut self) {
        for entry in self.pending.drain(..) {
            if entry.frame.is_alive() {
                entry.frame.failed();
            }
        }
    }
}

/// Registers `zwlr_screencopy_manager_v1` version 3 on the display.
#[must_use]
pub fn create_global(dh: &DisplayHandle) -> smithay::reexports::wayland_server::backend::GlobalId {
    dh.create_global::<State, ZwlrScreencopyManagerV1, ()>(3, ())
}

impl GlobalDispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ZwlrScreencopyManagerV1,
        request: <ZwlrScreencopyManagerV1 as Resource>::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_screencopy_manager_v1::Request;
        match request {
            Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                create_frame(state, frame, data_init, overlay_cursor, output, None);
            }
            Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => {
                create_frame(
                    state,
                    frame,
                    data_init,
                    overlay_cursor,
                    output,
                    Some((x, y, width, height)),
                );
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, Arc<FrameShared>> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwlrScreencopyFrameV1,
        request: <ZwlrScreencopyFrameV1 as Resource>::Request,
        data: &Arc<FrameShared>,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_screencopy_frame_v1::Request;
        match request {
            Request::Copy { buffer } => {
                request_copy(state, resource, data, buffer, false);
            }
            Request::CopyWithDamage { buffer } => {
                request_copy(state, resource, data, buffer, true);
            }
            Request::Destroy => {
                state.screencopy.remove_frame(&resource.id());
            }
            _ => {}
        }
    }
}

fn request_copy(
    state: &mut State,
    resource: &ZwlrScreencopyFrameV1,
    data: &Arc<FrameShared>,
    buffer: WlBuffer,
    with_damage: bool,
) {
    if state.session_lock_active() {
        let mut inner = data.lock();
        inner.started = true;
        drop(inner);
        state.screencopy.remove_frame(&resource.id());
        resource.failed();
        return;
    }
    let mut inner = data.lock();
    if inner.started {
        drop(inner);
        resource.post_error(
            zwlr_screencopy_frame_v1::Error::AlreadyUsed,
            "the frame has already been used",
        );
        return;
    }
    inner.started = true;
    inner.buffer = Some(buffer);
    inner.with_damage = with_damage;
    inner.wait_scene_epoch = state.scene_epoch();
    inner.wait_cursor_epoch = state.cursor_epoch();
    drop(inner);
    // A pending copy must wake the render loop so the next tick services it.
    state.mark_capture_redraw();
}

fn create_frame(
    state: &mut State,
    resource: New<ZwlrScreencopyFrameV1>,
    data_init: &mut DataInit<'_, State>,
    overlay_cursor: i32,
    output: WlOutput,
    logical_region: Option<(i32, i32, i32, i32)>,
) {
    let target = target_from_output(&output, logical_region);
    let (width, height) = target.as_ref().map_or((0, 0), |target| {
        (
            target.region.size.w.max(0) as u32,
            target.region.size.h.max(0) as u32,
        )
    });
    let shared = Arc::new(FrameShared::new());
    let frame = data_init.init(resource, shared.clone());
    frame.buffer(Format::Argb8888, width, height, width.saturating_mul(4));
    if frame.version() >= 3 {
        frame.buffer_done();
    }
    state.screencopy.pending.push(PendingFrame {
        frame,
        shared,
        target,
        include_cursor: overlay_cursor != 0,
    });
}

fn target_from_output(
    output: &WlOutput,
    logical_region: Option<(i32, i32, i32, i32)>,
) -> Option<CaptureTarget> {
    let output = Output::from_resource(output)?;
    let mode = output.current_mode()?;
    if mode.size.w <= 0 || mode.size.h <= 0 {
        return None;
    }
    let size = Size::<i32, Physical>::from((mode.size.w, mode.size.h));
    let raw_scale = output.current_scale().fractional_scale();
    let scale = if raw_scale.is_finite() && raw_scale > 0.0 {
        raw_scale
    } else {
        1.0
    };
    let region = match logical_region {
        None => Rectangle::from_size(size),
        Some((x, y, width, height)) => {
            logical_to_physical_region(x, y, width, height, size, scale)?
        }
    };
    Some(CaptureTarget {
        output: output.name(),
        origin: output.current_location(),
        size,
        scale,
        region,
    })
}

/// Converts an output-local logical region to physical pixels and clips it.
fn logical_to_physical_region(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    output: Size<i32, Physical>,
    scale: f64,
) -> Option<Rectangle<i32, Physical>> {
    if width <= 0 || height <= 0 || output.w <= 0 || output.h <= 0 {
        return None;
    }
    let (logical_w, logical_h) = crate::monitors::logical_size(output.w, output.h, scale);
    let x0 = i64::from(x).clamp(0, i64::from(logical_w));
    let y0 = i64::from(y).clamp(0, i64::from(logical_h));
    let x1 = (i64::from(x) + i64::from(width)).clamp(0, i64::from(logical_w));
    let y1 = (i64::from(y) + i64::from(height)).clamp(0, i64::from(logical_h));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let px0 = ((x0 as f64 * scale).round() as i64).clamp(0, i64::from(output.w));
    let py0 = ((y0 as f64 * scale).round() as i64).clamp(0, i64::from(output.h));
    let px1 = ((x1 as f64 * scale).round() as i64).clamp(0, i64::from(output.w));
    let py1 = ((y1 as f64 * scale).round() as i64).clamp(0, i64::from(output.h));
    if px1 <= px0 || py1 <= py0 {
        return None;
    }
    Some(Rectangle::new(
        Point::<i32, Physical>::from((px0 as i32, py0 as i32)),
        Size::<i32, Physical>::from(((px1 - px0) as i32, (py1 - py0) as i32)),
    ))
}

enum ServiceDecision {
    Wait,
    Fail,
    Serve { buffer: WlBuffer, with_damage: bool },
}

/// Services pending screencopy frames for one render tick and returns the
/// GPU-to-CPU bytes read back.
///
/// Must be called after the backend consumed its redraw flags, so
/// [`State::scene_epoch`] and [`State::cursor_epoch`] reflect the damage from
/// this tick. Performs no capture work when no frame is pending.
pub(crate) fn service_pending(
    state: &mut State,
    renderer: &mut GlesRenderer,
    scene: &mut Scene,
    pipeline: &mut CapturePipeline,
) -> u64 {
    if state.screencopy.pending.is_empty() {
        return 0;
    }
    if state.session_lock_active() {
        state.screencopy.fail_all();
        return 0;
    }
    let mut pending = std::mem::take(&mut state.screencopy.pending);
    let scene_epoch = state.scene_epoch();
    let cursor_epoch = state.cursor_epoch();
    let mut keep = Vec::with_capacity(pending.len());
    let mut next_wake: Option<std::time::Duration> = None;
    for entry in pending.drain(..) {
        if !entry.frame.is_alive() {
            continue;
        }
        let decision = {
            let mut inner = entry.shared.lock();
            if !inner.started {
                ServiceDecision::Wait
            } else {
                let damaged = scene_epoch != inner.wait_scene_epoch
                    || (entry.include_cursor && cursor_epoch != inner.wait_cursor_epoch);
                if inner.with_damage && !damaged {
                    ServiceDecision::Wait
                } else if let Some(buffer) = inner.buffer.take() {
                    ServiceDecision::Serve {
                        buffer,
                        with_damage: inner.with_damage,
                    }
                } else {
                    ServiceDecision::Fail
                }
            }
        };
        match decision {
            ServiceDecision::Wait => keep.push(entry),
            ServiceDecision::Fail => {
                entry.frame.failed();
            }
            ServiceDecision::Serve {
                buffer,
                with_damage,
            } => {
                if !buffer.is_alive() {
                    entry.frame.failed();
                    continue;
                }
                let Some(target) = entry.target.clone() else {
                    entry.frame.failed();
                    continue;
                };
                let key = CaptureKey::from_state(
                    state,
                    &target.output,
                    target.origin,
                    target.size,
                    target.scale,
                    entry.include_cursor,
                );
                pipeline.mark_active(&key);
                if let Err(error) = pipeline.ensure_render(&key, state, renderer, scene) {
                    warn!(%error, "screencopy shared capture failed");
                    entry.frame.failed();
                    continue;
                }
                let pixels = match pipeline.cpu_pixels(&key, renderer) {
                    Ok(CpuPixels::Ready(pixels)) => pixels,
                    Ok(CpuPixels::Pending(delay)) => {
                        entry.shared.lock().buffer = Some(buffer);
                        next_wake = Some(next_wake.map_or(delay, |current| current.min(delay)));
                        keep.push(entry);
                        continue;
                    }
                    Err(error) => {
                        warn!(%error, "screencopy shared readback failed");
                        entry.frame.failed();
                        continue;
                    }
                };
                let width = target.region.size.w.max(0) as u32;
                let height = target.region.size.h.max(0) as u32;
                match write_argb8888_crop_from_full(
                    &buffer,
                    width,
                    height,
                    pixels.width.max(0) as u32,
                    pixels.height.max(0) as u32,
                    &pixels.pixels,
                    target.region,
                    false,
                ) {
                    Ok(()) => {
                        if with_damage {
                            entry.frame.damage(0, 0, width, height);
                        }
                        entry.frame.flags(Flags::empty());
                        send_ready(&entry.frame);
                        pipeline.record_delivery();
                    }
                    Err(error) => {
                        debug!(%error, "screencopy buffer rejected");
                        entry.frame.failed();
                    }
                }
            }
        }
    }
    state.screencopy.pending = keep;
    if let Some(delay) = next_wake {
        crate::capture_stream::arm_wakeup(state, delay);
    }
    0
}

fn send_ready(frame: &ZwlrScreencopyFrameV1) {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = elapsed.as_secs();
    frame.ready(
        (seconds >> 32) as u32,
        seconds as u32,
        elapsed.subsec_nanos(),
    );
}

/// Validates the attached shm buffer metadata against the expected frame size.
fn validate_buffer_layout(
    data: &BufferData,
    width: u32,
    height: u32,
    allow_xrgb: bool,
) -> Result<(usize, usize), String> {
    let format_ok = data.format == Format::Argb8888
        || (allow_xrgb && data.format == Format::Xrgb8888);
    if !format_ok {
        return Err(format!("unsupported format {:?}", data.format));
    }
    let expected_stride = width
        .checked_mul(4)
        .ok_or_else(|| "frame width overflows stride".to_owned())?;
    if data.width != width as i32 || data.height != height as i32 {
        return Err(format!(
            "buffer size {}x{} does not match frame {width}x{height}",
            data.width, data.height
        ));
    }
    if data.stride != expected_stride as i32 {
        return Err(format!(
            "buffer stride {} does not match expected {expected_stride}",
            data.stride
        ));
    }
    if data.offset < 0 {
        return Err("buffer offset is negative".to_owned());
    }
    let total = (expected_stride as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "frame size overflows buffer".to_owned())?;
    Ok((data.offset as usize, total))
}

/// Writes damaged regions from a shared top-down RGBA8 frame into an
/// `Argb8888`/`Xrgb8888` shm buffer.
pub(crate) fn write_argb8888_regions_from_full(
    buffer: &WlBuffer,
    full_width: u32,
    full_height: u32,
    full_pixels: &[u8],
    regions: &[Rectangle<i32, Physical>],
    allow_xrgb: bool,
) -> Result<(), String> {
    let full_expected = (full_width as usize)
        .checked_mul(full_height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "shared frame dimensions overflow".to_owned())?;
    if full_pixels.len() != full_expected {
        return Err(format!(
            "shared frame is {} bytes, expected {full_expected}",
            full_pixels.len()
        ));
    }
    for region in regions {
        if region.loc.x < 0
            || region.loc.y < 0
            || region.size.w <= 0
            || region.size.h <= 0
            || region.loc.x.saturating_add(region.size.w) > full_width as i32
            || region.loc.y.saturating_add(region.size.h) > full_height as i32
        {
            return Err(format!(
                "damage region {region:?} is outside {full_width}x{full_height}"
            ));
        }
    }
    match with_buffer_contents_mut(buffer, |ptr, len, data| -> Result<(), String> {
        let (offset, total) = validate_buffer_layout(&data, full_width, full_height, allow_xrgb)?;
        let end = offset
            .checked_add(total)
            .ok_or_else(|| "buffer range overflows".to_owned())?;
        if end > len {
            return Err(format!(
                "buffer too small: need {end} bytes, pool has {len}"
            ));
        }
        // SAFETY: `with_buffer_contents_mut` guarantees `ptr` is valid for
        // `len` writable bytes for the duration of this closure, and the
        // bounds check above keeps `offset..offset+total` inside that region.
        let destination = unsafe { std::slice::from_raw_parts_mut(ptr.add(offset), total) };
        let stride = full_width as usize * 4;
        for region in regions {
            let row_bytes = region.size.w as usize * 4;
            let x = region.loc.x as usize * 4;
            let y = region.loc.y as usize;
            for row in 0..region.size.h as usize {
                let source_start = (y + row) * stride + x;
                let destination_start = (y + row) * stride + x;
                write_argb8888_row(
                    &full_pixels[source_start..source_start + row_bytes],
                    &mut destination[destination_start..destination_start + row_bytes],
                );
            }
        }
        Ok(())
    }) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(format!("shm buffer access failed: {error}")),
    }
}

/// Writes one region cropped from a shared top-down RGBA8 frame into a
/// region-sized `Argb8888`/`Xrgb8888` shm buffer.
#[expect(clippy::too_many_arguments)]
pub(crate) fn write_argb8888_crop_from_full(
    buffer: &WlBuffer,
    out_width: u32,
    out_height: u32,
    full_width: u32,
    full_height: u32,
    full_pixels: &[u8],
    region: Rectangle<i32, Physical>,
    allow_xrgb: bool,
) -> Result<(), String> {
    let full_expected = (full_width as usize)
        .checked_mul(full_height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "shared frame dimensions overflow".to_owned())?;
    if full_pixels.len() != full_expected {
        return Err(format!(
            "shared frame is {} bytes, expected {full_expected}",
            full_pixels.len()
        ));
    }
    if region.loc.x < 0
        || region.loc.y < 0
        || region.size.w <= 0
        || region.size.h <= 0
        || region.size.w as u32 != out_width
        || region.size.h as u32 != out_height
        || region.loc.x.saturating_add(region.size.w) > full_width as i32
        || region.loc.y.saturating_add(region.size.h) > full_height as i32
    {
        return Err(format!(
            "crop region {region:?} does not match {out_width}x{out_height}"
        ));
    }
    match with_buffer_contents_mut(buffer, |ptr, len, data| -> Result<(), String> {
        let (offset, total) =
            validate_buffer_layout(&data, out_width, out_height, allow_xrgb)?;
        let end = offset
            .checked_add(total)
            .ok_or_else(|| "buffer range overflows".to_owned())?;
        if end > len {
            return Err(format!(
                "buffer too small: need {end} bytes, pool has {len}"
            ));
        }
        // SAFETY: `with_buffer_contents_mut` guarantees `ptr` is valid for
        // `len` writable bytes for the duration of this closure.
        let destination = unsafe { std::slice::from_raw_parts_mut(ptr.add(offset), total) };
        let out_stride = out_width as usize * 4;
        let full_stride = full_width as usize * 4;
        for row in 0..out_height as usize {
            let source_start =
                (region.loc.y as usize + row) * full_stride + region.loc.x as usize * 4;
            let destination_start = row * out_stride;
            write_argb8888_row(
                &full_pixels[source_start..source_start + out_stride],
                &mut destination[destination_start..destination_start + out_stride],
            );
        }
        Ok(())
    }) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(format!("shm buffer access failed: {error}")),
    }
}

/// Converts one row of RGBA8 pixels to `Argb8888`'s in-memory BGRA order.
pub(crate) fn write_argb8888_row(rgba: &[u8], bgra: &mut [u8]) {
    for (source, destination) in rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(bgra.as_chunks_mut::<4>().0)
    {
        destination[0] = source[2];
        destination[1] = source[1];
        destination[2] = source[0];
        destination[3] = source[3];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::wayland_server::protocol::wl_shm::Format as ShmFormat;

    #[test]
    fn logical_regions_clip_and_scale_to_physical_pixels() {
        let output = Size::<i32, Physical>::from((1920, 1080));
        // 1920x1080 at 1.5x is a 1280x720 logical output.
        let region = logical_to_physical_region(-10, -20, 100, 50, output, 1.5)
            .expect("partially visible region clamps");
        assert_eq!(region.loc, Point::from((0, 0)));
        assert_eq!(region.size, Size::from((135, 45)));
        assert_eq!(
            logical_to_physical_region(1280, 0, 10, 10, output, 1.5),
            None
        );
        assert_eq!(logical_to_physical_region(0, 0, 0, 10, output, 1.5), None);
    }

    #[test]
    fn rgba_rows_convert_to_argb8888_bgra() {
        let rgba = [10, 20, 30, 40, 1, 2, 3, 4];
        let mut bgra = [0u8; 8];
        write_argb8888_row(&rgba, &mut bgra);
        assert_eq!(bgra, [30, 20, 10, 40, 3, 2, 1, 4]);
    }

    #[test]
    fn buffer_layout_rejects_wrong_format_stride_and_size() {
        let valid = BufferData {
            offset: 0,
            width: 4,
            height: 2,
            stride: 16,
            format: ShmFormat::Argb8888,
        };
        assert_eq!(validate_buffer_layout(&valid, 4, 2, false), Ok((0, 32)));
        assert_eq!(
            validate_buffer_layout(&valid, 4, 2, true),
            Ok((0, 32)),
            "the capture path opts in to Xrgb8888"
        );

        let wrong_format = BufferData {
            format: ShmFormat::Xrgb8888,
            ..valid
        };
        assert!(validate_buffer_layout(&wrong_format, 4, 2, false).is_err());
        assert!(
            validate_buffer_layout(&wrong_format, 4, 2, true).is_ok(),
            "Xrgb8888 is valid when the caller allows it"
        );
        let unsupported = BufferData {
            format: ShmFormat::Rgb565,
            ..valid
        };
        assert!(validate_buffer_layout(&unsupported, 4, 2, true).is_err());

        let wrong_stride = BufferData {
            stride: 20,
            ..valid
        };
        assert!(validate_buffer_layout(&wrong_stride, 4, 2, false).is_err());

        let wrong_size = BufferData { width: 8, ..valid };
        assert!(validate_buffer_layout(&wrong_size, 4, 2, false).is_err());
    }

    /// In-process Wayland client for the real manager global.
    mod in_process {
        use super::*;
        use std::os::fd::AsFd as _;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
        use smithay::reexports::wayland_protocols_wlr::screencopy::v1::client::{
            zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
            zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        };
        use smithay::reexports::wayland_server::Display;
        use smithay::utils::Transform;
        use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
        use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

        use crate::state::{ClientState, State};

        #[derive(Default)]
        struct Client {
            shm: Option<wl_shm::WlShm>,
            output: Option<wl_output::WlOutput>,
            manager: Option<ZwlrScreencopyManagerV1>,
            manager_version: u32,
            buffer_event: Option<(wl_shm::Format, u32, u32, u32)>,
            buffer_done: bool,
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for Client {
            fn event(
                state: &mut Self,
                registry: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _data: &(),
                _conn: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                if let wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } = event
                {
                    match interface.as_str() {
                        "wl_shm" => {
                            state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                        }
                        "wl_output" => {
                            state.output = Some(registry.bind(name, version.min(1), qh, ()));
                        }
                        "zwlr_screencopy_manager_v1" => {
                            state.manager_version = version;
                            state.manager = Some(registry.bind(name, version.min(3), qh, ()));
                        }
                        _ => {}
                    }
                }
            }
        }

        impl Dispatch<ZwlrScreencopyFrameV1, ()> for Client {
            fn event(
                state: &mut Self,
                _proxy: &ZwlrScreencopyFrameV1,
                event: zwlr_screencopy_frame_v1::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                match event {
                    zwlr_screencopy_frame_v1::Event::Buffer {
                        format: WEnum::Value(format),
                        width,
                        height,
                        stride,
                    } => {
                        state.buffer_event = Some((format, width, height, stride));
                    }
                    zwlr_screencopy_frame_v1::Event::BufferDone => {
                        state.buffer_done = true;
                    }
                    _ => {}
                }
            }
        }

        wayland_client::delegate_noop!(Client: ignore wl_shm::WlShm);
        wayland_client::delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
        wayland_client::delegate_noop!(Client: ignore wl_buffer::WlBuffer);
        wayland_client::delegate_noop!(Client: ignore wl_output::WlOutput);
        wayland_client::delegate_noop!(Client: ignore ZwlrScreencopyManagerV1);

        #[test]
        fn manager_advertises_shm_frame_events_and_copy_marks_redraw() {
            let mut display: Display<State> = Display::new().expect("wayland display");
            let output = Output::new(
                "SCREEN-1".into(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "DELIMA".into(),
                    model: "CaptureTest".into(),
                },
            );
            output.change_current_state(
                Some(Mode {
                    size: (640, 480).into(),
                    refresh: 60_000,
                }),
                Some(Transform::Normal),
                Some(Scale::Integer(1)),
                Some((0, 0).into()),
            );
            output.create_global::<State>(&display.handle());
            let mut state = State::new_for_tests(&display.handle(), output);
            let _ = state.take_needs_redraw();

            let socket_path = std::env::temp_dir().join(format!(
                "delima-screencopy-test-{}-{:?}.sock",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let listener = UnixListener::bind(&socket_path).expect("bind");
            let client_path = socket_path.clone();
            let (copy_started_tx, copy_started_rx) = mpsc::channel();
            let (destroy_requested_tx, destroy_requested_rx) = mpsc::channel();
            let (cleanup_done_tx, cleanup_done_rx) = mpsc::channel();
            let (result_tx, result_rx) = mpsc::channel();
            let client = std::thread::spawn(move || {
                let stream = UnixStream::connect(&client_path).expect("connect");
                stream.set_nonblocking(true).expect("nonblocking");
                let conn = Connection::from_socket(stream).expect("client");
                let mut queue = conn.new_event_queue();
                let qh = queue.handle();
                conn.display().get_registry(&qh, ());
                let pump = |conn: &Connection,
                            queue: &mut wayland_client::EventQueue<Client>,
                            client: &mut Client| {
                    let _ = conn.flush();
                    if let Some(guard) = conn.prepare_read() {
                        let _ = guard.read();
                    }
                    let _ = queue.dispatch_pending(client);
                };
                let mut client = Client::default();
                let deadline = Instant::now() + Duration::from_secs(10);
                while (client.manager.is_none() || client.output.is_none() || client.shm.is_none())
                    && Instant::now() < deadline
                {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let manager = client.manager.clone().expect("manager global");
                let output = client.output.clone().expect("wl_output global");
                let shm = client.shm.clone().expect("wl_shm global");
                let frame = manager.capture_output(0, &output, &qh, ());
                while !client.buffer_done && Instant::now() < deadline {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let (format, width, height, stride) =
                    client.buffer_event.expect("shm buffer advertisement");
                let bytes = (stride as usize) * (height as usize);
                let shm_path = std::env::temp_dir().join(format!(
                    "delima-screencopy-test-{}-{:?}.shm",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                ));
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&shm_path)
                    .expect("shm file");
                file.set_len(bytes as u64).expect("shm length");
                let pool = shm.create_pool(file.as_fd(), bytes as i32, &qh, ());
                let buffer = pool.create_buffer(
                    0,
                    width as i32,
                    height as i32,
                    stride as i32,
                    format,
                    &qh,
                    (),
                );
                frame.copy(&buffer);
                let _ = conn.flush();
                let _ = copy_started_tx.send(());
                let wait_until = Instant::now() + Duration::from_secs(10);
                while destroy_requested_rx.try_recv().is_err() && Instant::now() < wait_until {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                frame.destroy();
                buffer.destroy();
                pool.destroy();
                let _ = conn.flush();
                let _ = result_tx.send((
                    client.manager_version,
                    client.buffer_done,
                    client.buffer_event,
                ));
                let wait_until = Instant::now() + Duration::from_secs(2);
                while cleanup_done_rx.try_recv().is_err() && Instant::now() < wait_until {
                    pump(&conn, &mut queue, &mut client);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let _ = std::fs::remove_file(&shm_path);
            });

            let stream = listener.accept().expect("accept").0;
            stream.set_nonblocking(true).expect("nonblocking server");
            display
                .handle()
                .insert_client(stream, std::sync::Arc::new(ClientState::default()))
                .expect("insert client");
            let deadline = Instant::now() + Duration::from_secs(10);
            while copy_started_rx.try_recv().is_err() && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(2));
            }
            while !state.screencopy.pending_started() && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(state.screencopy.pending_count(), 1);
            assert!(state.screencopy.pending_started());
            assert!(
                state.take_needs_redraw(),
                "copy must request a render-loop pass"
            );
            let _ = destroy_requested_tx.send(());
            while state.screencopy.pending_count() > 0 && Instant::now() < deadline {
                let _ = display.dispatch_clients(&mut state);
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = cleanup_done_tx.send(());
            assert_eq!(
                state.screencopy.pending_count(),
                0,
                "frame destroy must clean the pending capture"
            );
            let (manager_version, buffer_done, buffer_event) = result_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("client result");
            assert_eq!(manager_version, 3);
            assert!(buffer_done, "version 3 frame must send buffer_done");
            assert_eq!(
                buffer_event,
                Some((
                    wayland_client::protocol::wl_shm::Format::Argb8888,
                    640,
                    480,
                    640 * 4
                ))
            );
            client.join().expect("client thread");
            let _ = std::fs::remove_file(&socket_path);
        }
    }
}
