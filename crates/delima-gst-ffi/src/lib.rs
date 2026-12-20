//! Minimal safe FFI shim for feeding DMA-BUF video frames into a GStreamer
//! VA-API pipeline (`appsrc ! vapostproc ! vah264enc ! h264parse ! mp4mux`).
//!
//! The DELIMA workspace forbids `unsafe_code`; all raw GStreamer pointer work
//! lives here behind safe Rust types. Pixel bytes are never mapped: each
//! pushed frame is represented by `GstMemory` objects created from the
//! caller-owned DMA-BUF fds with `GST_FD_MEMORY_FLAG_DONT_CLOSE`, plus a
//! `GstVideoMeta` carrying the plane offsets/strides.
//!
//! # FD ownership
//!
//! Plane fds are borrowed. The encoder never closes them; the caller keeps the
//! capture slot and its fds alive until the release probe reports the buffer
//! left `vapostproc` (where the input DMA-BUF is no longer referenced).

#![deny(unsafe_op_in_unsafe_fn)]
#![allow(non_camel_case_types)]

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const GST_STATE_NULL: c_int = 1;
const GST_STATE_PAUSED: c_int = 3;
const GST_STATE_PLAYING: c_int = 4;
const GST_STATE_CHANGE_FAILURE: c_int = 0;

const GST_MESSAGE_EOS: u32 = 1;
const GST_MESSAGE_ERROR: u32 = 2;

const GST_PAD_PROBE_TYPE_BUFFER: u32 = 1 << 4;
const GST_PAD_PROBE_OK: c_int = 1;

const GST_FD_MEMORY_FLAG_DONT_CLOSE: c_int = 1 << 2;

const GST_VIDEO_MAX_PLANES: usize = 4;

#[repr(C)]
struct GstMiniObject {
    type_: usize,
    refcount: c_int,
    lockstate: c_int,
    flags: c_uint,
    copy: *mut c_void,
    dispose: *mut c_void,
    free: *mut c_void,
    priv_uint: c_uint,
    priv_pointer: *mut c_void,
}

#[repr(C)]
struct GstBuffer {
    mini_object: GstMiniObject,
    pool: *mut c_void,
    pts: u64,
    dts: u64,
    duration: u64,
    offset: u64,
    offset_end: u64,
}

#[repr(C)]
struct GstMessage {
    mini_object: GstMiniObject,
    type_: c_int,
}

#[repr(C)]
struct GstPadProbeInfo {
    type_: c_int,
    id: c_ulong,
    data: *mut c_void,
}

#[repr(C)]
struct GError {
    domain: c_uint,
    code: c_int,
    message: *mut c_char,
}

enum GstElement {}
enum GstElementFactory {}
enum GstCaps {}
enum GstAllocator {}
enum GstMemory {}
enum GstSample {}
enum GstBus {}
enum GstPad {}

type GstPadProbeCallback =
    unsafe extern "C" fn(*mut GstPad, *mut GstPadProbeInfo, *mut c_void) -> c_int;

#[allow(improper_ctypes)]
unsafe extern "C" {
    fn gst_init_check(
        argc: *mut c_int,
        argv: *mut *mut *mut c_char,
        error: *mut *mut GError,
    ) -> c_int;
    fn gst_is_initialized() -> c_int;

    fn gst_element_factory_find(name: *const c_char) -> *mut GstElementFactory;
    fn gst_parse_launch(
        pipeline_description: *const c_char,
        error: *mut *mut GError,
    ) -> *mut GstElement;
    fn gst_bin_get_by_name(bin: *mut GstElement, name: *const c_char) -> *mut GstElement;
    fn gst_element_get_static_pad(element: *mut GstElement, name: *const c_char) -> *mut GstPad;
    fn gst_pad_get_pad_template_caps(pad: *mut GstPad) -> *mut GstCaps;
    fn gst_pad_add_probe(
        pad: *mut GstPad,
        mask: u32,
        callback: GstPadProbeCallback,
        user_data: *mut c_void,
        destroy_data: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_ulong;
    fn gst_pad_remove_probe(pad: *mut GstPad, id: c_ulong);
    fn gst_element_get_bus(element: *mut GstElement) -> *mut GstBus;
    fn gst_bus_set_flushing(bus: *mut GstBus, flushing: c_int);
    fn gst_bus_pop_filtered(bus: *mut GstBus, types: u32) -> *mut GstMessage;
    fn gst_bus_timed_pop_filtered(bus: *mut GstBus, timeout: u64, types: u32) -> *mut GstMessage;
    fn gst_element_set_state(element: *mut GstElement, state: c_int) -> c_int;
    fn gst_element_get_state(
        element: *mut GstElement,
        state: *mut c_int,
        pending: *mut c_int,
        timeout: u64,
    ) -> c_int;
    fn gst_element_send_event(element: *mut GstElement, event: *mut c_void) -> c_int;
    fn gst_message_unref(message: *mut GstMessage);
    fn gst_message_parse_error(
        message: *mut GstMessage,
        error: *mut *mut GError,
        debug: *mut *mut c_char,
    );
    fn gst_clear_object(object: *mut *mut c_void);
    fn g_free(memory: *mut c_void);
    fn g_error_free(error: *mut GError);
    fn gst_event_new_eos() -> *mut c_void;

    fn gst_caps_from_string(string: *const c_char) -> *mut GstCaps;
    fn gst_caps_can_intersect(caps1: *mut GstCaps, caps2: *mut GstCaps) -> c_int;
    fn gst_caps_unref(caps: *mut GstCaps);

    fn gst_app_src_set_caps(appsrc: *mut GstElement, caps: *mut GstCaps);
    fn gst_app_src_push_sample(appsrc: *mut GstElement, sample: *mut GstSample) -> c_int;
    fn gst_app_src_end_of_stream(appsrc: *mut GstElement) -> c_int;
    fn gst_app_src_get_current_level_buffers(appsrc: *mut GstElement) -> u64;
    fn gst_app_src_set_max_bytes(appsrc: *mut GstElement, max: u64);
    fn gst_app_src_set_leaky_type(appsrc: *mut GstElement, leaky_type: c_int);

    fn gst_dmabuf_allocator_new() -> *mut GstAllocator;
    fn gst_dmabuf_allocator_alloc_with_flags(
        allocator: *mut GstAllocator,
        fd: c_int,
        size: usize,
        flags: c_int,
    ) -> *mut GstMemory;

    fn gst_buffer_new() -> *mut GstBuffer;
    fn gst_buffer_unref(buffer: *mut GstBuffer);
    fn gst_buffer_append_memory(buffer: *mut GstBuffer, memory: *mut GstMemory);
    fn gst_buffer_add_video_meta_full(
        buffer: *mut GstBuffer,
        flags: c_int,
        format: c_int,
        width: c_uint,
        height: c_uint,
        n_planes: c_uint,
        offset: *const usize,
        stride: *const c_int,
    ) -> *mut c_void;

    fn gst_sample_new(
        buffer: *mut GstBuffer,
        caps: *mut GstCaps,
        segment: *const c_void,
        info: *mut c_void,
    ) -> *mut GstSample;
    fn gst_sample_unref(sample: *mut GstSample);

    fn gst_video_dma_drm_fourcc_to_format(fourcc: u32) -> c_int;
}

static INIT: LazyLock<Result<(), String>> = LazyLock::new(|| {
    if unsafe { gst_is_initialized() } != 0 {
        return Ok(());
    }
    let mut error: *mut GError = ptr::null_mut();
    let initialized = unsafe { gst_init_check(ptr::null_mut(), ptr::null_mut(), &mut error) };
    if initialized != 0 {
        return Ok(());
    }
    if !error.is_null() {
        return Err(error_text(error));
    }
    Err("GStreamer initialization failed".to_string())
});

/// Encoder init availability.
pub fn init() -> Result<(), String> {
    INIT.clone()
}

fn error_text(error: *mut GError) -> String {
    if error.is_null() {
        return "unknown GStreamer error".to_string();
    }
    unsafe {
        let text = if (*error).message.is_null() {
            "unknown GStreamer error".to_string()
        } else {
            CStr::from_ptr((*error).message)
                .to_string_lossy()
                .into_owned()
        };
        g_error_free(error);
        text
    }
}

fn string_to_c(value: &str, what: &str) -> Result<CString, String> {
    CString::new(value).map_err(|_| format!("{what} contains a NUL byte"))
}

/// Whether a GStreamer element factory is installed.
pub fn element_available(name: &str) -> bool {
    if init().is_err() {
        return false;
    }
    let Ok(name) = string_to_c(name, "element name") else {
        return false;
    };
    let mut factory = unsafe { gst_element_factory_find(name.as_ptr()) };
    if factory.is_null() {
        return false;
    }
    unsafe {
        gst_clear_object(&mut factory as *mut *mut GstElementFactory as *mut *mut c_void);
    }
    true
}

/// Checks a pipeline description by parsing it, bringing it to PAUSED, waiting
/// for the transition, and surfacing any GStreamer error message.
pub fn probe_pipeline(description: &str, timeout: Duration) -> Result<(), String> {
    init()?;
    let description = string_to_c(description, "pipeline description")?;
    let mut error: *mut GError = ptr::null_mut();
    let pipeline = unsafe { gst_parse_launch(description.as_ptr(), &mut error) };
    if pipeline.is_null() {
        return Err(format!("GStreamer pipeline parse failed: {}", error_text(error)));
    }
    if !error.is_null() {
        let text = error_text(error);
        let mut pipeline_ptr = pipeline as *mut c_void;
        unsafe { gst_clear_object(&mut pipeline_ptr) };
        return Err(format!("GStreamer pipeline parse failed: {text}"));
    }
    let result = probe_pipeline_parsed(pipeline, timeout);
    let mut pipeline_ptr = pipeline as *mut c_void;
    unsafe { gst_clear_object(&mut pipeline_ptr) };
    result
}

fn probe_pipeline_parsed(pipeline: *mut GstElement, timeout: Duration) -> Result<(), String> {
    unsafe {
        let state = gst_element_set_state(pipeline, GST_STATE_PAUSED);
        if state == GST_STATE_CHANGE_FAILURE {
            return Err("GStreamer pipeline could not be paused".to_string());
        }
        let mut current = 0;
        let get = gst_element_get_state(
            pipeline,
            &mut current,
            ptr::null_mut(),
            timeout.as_nanos().min(u64::MAX as u128) as u64,
        );
        if get == GST_STATE_CHANGE_FAILURE {
            return Err("GStreamer pipeline failed during PAUSED transition".to_string());
        }
        let bus = gst_element_get_bus(pipeline);
        if bus.is_null() {
            gst_element_set_state(pipeline, GST_STATE_NULL);
            return Err("GStreamer pipeline has no bus".to_string());
        }
        let message = gst_bus_pop_filtered(bus, GST_MESSAGE_ERROR);
        gst_bus_set_flushing(bus, 1);
        let mut bus_ptr = bus as *mut c_void;
        gst_clear_object(&mut bus_ptr);
        let result = if message.is_null() {
            Ok(())
        } else {
            let mut error: *mut GError = ptr::null_mut();
            let mut debug: *mut c_char = ptr::null_mut();
            gst_message_parse_error(message, &mut error, &mut debug);
            let text = error_text(error);
            let debug_text = if debug.is_null() {
                String::new()
            } else {
                let text = CStr::from_ptr(debug).to_string_lossy().into_owned();
                g_free(debug as *mut c_void);
                text
            };
            gst_message_unref(message);
            Err(if debug_text.is_empty() {
                text
            } else {
                format!("{text} ({debug_text})")
            })
        };
        gst_element_set_state(pipeline, GST_STATE_NULL);
        let _ = gst_element_get_state(
            pipeline,
            ptr::null_mut(),
            ptr::null_mut(),
            timeout.as_nanos().min(u64::MAX as u128) as u64,
        );
        result
    }
}

/// One borrowed plane of a DMA-BUF capture frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DmabufPlane {
    pub fd: c_int,
    pub offset: u32,
    pub stride: i32,
    pub size: u32,
    pub maxsize: u32,
}

/// A frame to push into the encoder. `pts_ns` is also the caller's release
/// token; the encoder reports it through [`GstEncoder::take_released`] once
/// `vapostproc` has produced the converted output buffer.
#[derive(Clone, Copy, Debug)]
pub struct DmabufSample<'a> {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub pts_ns: u64,
    pub duration_ns: u64,
    pub planes: &'a [DmabufPlane],
}

struct ProbeData {
    released: Arc<Mutex<Vec<u64>>>,
}

unsafe extern "C" fn buffer_probe(
    _pad: *mut GstPad,
    info: *mut GstPadProbeInfo,
    user_data: *mut c_void,
) -> c_int {
    if info.is_null() || user_data.is_null() {
        return GST_PAD_PROBE_OK;
    }
    let data = unsafe { &*(user_data as *const ProbeData) };
    let buffer = unsafe { (*info).data as *mut GstBuffer };
    if !buffer.is_null() {
        let pts = unsafe { (*buffer).pts };
        if let Ok(mut released) = data.released.lock() {
            released.push(pts);
        }
    }
    GST_PAD_PROBE_OK
}

/// Running GStreamer pipeline for native DMA-BUF recording.
pub struct GstEncoder {
    pipeline: *mut GstElement,
    appsrc: *mut GstElement,
    caps: *mut GstCaps,
    allocator: *mut GstAllocator,
    bus: *mut GstBus,
    probe_pad: *mut GstPad,
    probe_id: c_ulong,
    probe_data: *mut ProbeData,
    released: Arc<Mutex<Vec<u64>>>,
    finished: bool,
}

impl GstEncoder {
    /// Parses `description`, configures `appsrc_name` with `caps`, attaches a
    /// release probe to `probe_element`'s src pad, and starts the pipeline.
    pub fn start(
        description: &str,
        appsrc_name: &str,
        probe_element: &str,
        caps: &str,
    ) -> Result<Self, String> {
        init()?;
        let description = string_to_c(description, "pipeline description")?;
        let appsrc_name = string_to_c(appsrc_name, "appsrc name")?;
        let probe_element = string_to_c(probe_element, "probe element name")?;
        let caps_string = string_to_c(caps, "caps")?;
        let mut error: *mut GError = ptr::null_mut();
        let pipeline = unsafe { gst_parse_launch(description.as_ptr(), &mut error) };
        if pipeline.is_null() {
            return Err(format!("GStreamer pipeline parse failed: {}", error_text(error)));
        }
        if !error.is_null() {
            let text = error_text(error);
            let mut pipeline_ptr = pipeline as *mut c_void;
            unsafe { gst_clear_object(&mut pipeline_ptr) };
            return Err(format!("GStreamer pipeline parse failed: {text}"));
        }
        let mut encoder = Self {
            pipeline,
            appsrc: ptr::null_mut(),
            caps: ptr::null_mut(),
            allocator: ptr::null_mut(),
            bus: ptr::null_mut(),
            probe_pad: ptr::null_mut(),
            probe_id: 0,
            probe_data: ptr::null_mut(),
            released: Arc::new(Mutex::new(Vec::new())),
            finished: false,
        };
        let setup = (|| -> Result<(), String> {
            let appsrc = unsafe { gst_bin_get_by_name(encoder.pipeline, appsrc_name.as_ptr()) };
            if appsrc.is_null() {
                return Err(format!("GStreamer appsrc `{appsrc_name:?}` not found"));
            }
            encoder.appsrc = appsrc;
            let caps = unsafe { gst_caps_from_string(caps_string.as_ptr()) };
            if caps.is_null() {
                return Err("GStreamer could not parse encoder caps".to_string());
            }
            encoder.caps = caps;
            unsafe { gst_app_src_set_caps(appsrc, caps) };
            // Unbounded queue: the recorder paces pushes and skips repeated
            // frames when the queue is high; captured frames must never be
            // silently dropped because their slot damage is already committed.
            unsafe {
                gst_app_src_set_max_bytes(appsrc, 0);
                gst_app_src_set_leaky_type(appsrc, 0);
            }
            let probe_element =
                unsafe { gst_bin_get_by_name(encoder.pipeline, probe_element.as_ptr()) };
            if probe_element.is_null() {
                return Err("GStreamer probe/vapostproc element not found".to_string());
            }
            let src_name = CString::new("src").expect("static CString");
            let probe_pad = unsafe { gst_element_get_static_pad(probe_element, src_name.as_ptr()) };
            let mut probe_element_ptr = probe_element as *mut c_void;
            unsafe { gst_clear_object(&mut probe_element_ptr) };
            if probe_pad.is_null() {
                return Err("GStreamer probe element has no src pad".to_string());
            }
            encoder.probe_pad = probe_pad;
            encoder.probe_data = Box::into_raw(Box::new(ProbeData {
                released: encoder.released.clone(),
            }));
            encoder.probe_id = unsafe {
                gst_pad_add_probe(
                    probe_pad,
                    GST_PAD_PROBE_TYPE_BUFFER,
                    buffer_probe,
                    encoder.probe_data as *mut c_void,
                    None,
                )
            };
            let bus = unsafe { gst_element_get_bus(encoder.pipeline) };
            if bus.is_null() {
                return Err("GStreamer pipeline has no bus".to_string());
            }
            encoder.bus = bus;
            let allocator = unsafe { gst_dmabuf_allocator_new() };
            if allocator.is_null() {
                return Err("GStreamer dmabuf allocator unavailable".to_string());
            }
            encoder.allocator = allocator;
            let state = unsafe { gst_element_set_state(encoder.pipeline, GST_STATE_PLAYING) };
            if state == GST_STATE_CHANGE_FAILURE {
                return Err("GStreamer pipeline failed to start".to_string());
            }
            Ok(())
        })();
        if let Err(error) = setup {
            encoder.cleanup();
            return Err(error);
        }
        Ok(encoder)
    }

    /// Waits for the pipeline to reach PLAYING (or report failure).
    pub fn wait_playing(&mut self, timeout: Duration) -> Result<(), String> {
        if self.finished || self.pipeline.is_null() {
            return Ok(());
        }
        let mut state = 0;
        let result = unsafe {
            gst_element_get_state(
                self.pipeline,
                &mut state,
                ptr::null_mut(),
                timeout.as_nanos().min(u64::MAX as u128) as u64,
            )
        };
        if result == GST_STATE_CHANGE_FAILURE {
            return Err("GStreamer pipeline failed during PLAYING transition".to_string());
        }
        if state != GST_STATE_PLAYING {
            return Err(format!("GStreamer pipeline stalled in state {state}"));
        }
        Ok(())
    }

    /// Pushes one DMA-BUF sample without mapping its pixels.
    pub fn push_dmabuf(&mut self, sample: &DmabufSample<'_>) -> Result<(), String> {
        if self.finished {
            return Err("GStreamer encoder is already finished".to_string());
        }
        if sample.planes.is_empty() || sample.planes.len() > GST_VIDEO_MAX_PLANES {
            return Err("DMA-BUF sample has an invalid plane count".to_string());
        }
        let format = unsafe { gst_video_dma_drm_fourcc_to_format(sample.fourcc) };
        if format <= 1 {
            return Err(format!(
                "GStreamer cannot map DRM fourcc {:#x} to a video format",
                sample.fourcc
            ));
        }
        let buffer = unsafe { gst_buffer_new() };
        if buffer.is_null() {
            return Err("GStreamer buffer allocation failed".to_string());
        }
        for plane in sample.planes {
            if plane.fd < 0 || plane.stride <= 0 || plane.size == 0 || plane.maxsize == 0 {
                unsafe { gst_buffer_unref(buffer) };
                return Err("DMA-BUF plane descriptor is invalid".to_string());
            }
            let memory = unsafe {
                gst_dmabuf_allocator_alloc_with_flags(
                    self.allocator,
                    plane.fd,
                    plane.maxsize as usize,
                    GST_FD_MEMORY_FLAG_DONT_CLOSE,
                )
            };
            if memory.is_null() {
                unsafe { gst_buffer_unref(buffer) };
                return Err(format!("GStreamer dmabuf import failed for fd {}", plane.fd));
            }
            unsafe { gst_buffer_append_memory(buffer, memory) };
        }
        let mut offsets = [0usize; GST_VIDEO_MAX_PLANES];
        let mut strides = [0i32; GST_VIDEO_MAX_PLANES];
        for (index, plane) in sample.planes.iter().enumerate() {
            offsets[index] = plane.offset as usize;
            strides[index] = plane.stride;
        }
        let meta = unsafe {
            gst_buffer_add_video_meta_full(
                buffer,
                0,
                format,
                sample.width,
                sample.height,
                sample.planes.len() as c_uint,
                offsets.as_ptr(),
                strides.as_ptr(),
            )
        };
        if meta.is_null() {
            unsafe { gst_buffer_unref(buffer) };
            return Err("GStreamer video meta allocation failed".to_string());
        }
        unsafe {
            (*buffer).pts = sample.pts_ns;
            (*buffer).duration = sample.duration_ns;
        }
        let gst_sample = unsafe { gst_sample_new(buffer, self.caps, ptr::null(), ptr::null_mut()) };
        if gst_sample.is_null() {
            unsafe { gst_buffer_unref(buffer) };
            return Err("GStreamer sample allocation failed".to_string());
        }
        let flow = unsafe { gst_app_src_push_sample(self.appsrc, gst_sample) };
        unsafe {
            gst_sample_unref(gst_sample);
            gst_buffer_unref(buffer);
        }
        if flow != 0 {
            return Err(format!("GStreamer appsrc rejected frame (flow={flow})"));
        }
        Ok(())
    }

    /// Returns PTS tokens whose buffers left `vapostproc` and may release
    /// their capture slots.
    pub fn take_released(&self) -> Vec<u64> {
        let mut released = self
            .released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *released)
    }

    /// Current appsrc queue depth in buffers.
    pub fn queue_buffers(&self) -> u64 {
        if self.finished || self.appsrc.is_null() {
            return 0;
        }
        unsafe { gst_app_src_get_current_level_buffers(self.appsrc) }
    }

    /// Non-blocking check for an error posted on the pipeline bus.
    pub fn poll_error(&self) -> Result<(), String> {
        self.poll_error_timeout(Duration::ZERO)
    }

    /// Checks the pipeline bus for an error, waiting up to `timeout`.
    pub fn poll_error_timeout(&self, timeout: Duration) -> Result<(), String> {
        if self.finished || self.bus.is_null() {
            return Ok(());
        }
        let message = if timeout.is_zero() {
            unsafe { gst_bus_pop_filtered(self.bus, GST_MESSAGE_ERROR) }
        } else {
            unsafe {
                gst_bus_timed_pop_filtered(
                    self.bus,
                    timeout.as_nanos().min(u64::MAX as u128) as u64,
                    GST_MESSAGE_ERROR,
                )
            }
        };
        if message.is_null() {
            return Ok(());
        }
        let mut error: *mut GError = ptr::null_mut();
        let mut debug: *mut c_char = ptr::null_mut();
        unsafe { gst_message_parse_error(message, &mut error, &mut debug) };
        let text = error_text(error);
        let debug_text = if debug.is_null() {
            String::new()
        } else {
            unsafe {
                let text = CStr::from_ptr(debug).to_string_lossy().into_owned();
                g_free(debug as *mut c_void);
                text
            }
        };
        unsafe { gst_message_unref(message) };
        Err(if debug_text.is_empty() {
            format!("GStreamer pipeline error: {text}")
        } else {
            format!("GStreamer pipeline error: {text} ({debug_text})")
        })
    }

    /// Sends EOS, drains/finalizes the muxer within `timeout`, and stops the
    /// pipeline. Returns a pipeline error if one was posted.
    pub fn finish(mut self, timeout: Duration) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let started = Instant::now();
        let remaining = || {
            timeout
                .saturating_sub(started.elapsed())
                .as_nanos()
                .min(u64::MAX as u128) as u64
        };
        unsafe {
            let _ = gst_app_src_end_of_stream(self.appsrc);
            let event = gst_event_new_eos();
            if !event.is_null() {
                let _ = gst_element_send_event(self.pipeline, event);
            }
        }
        let mut error_result = None;
        let message = unsafe {
            gst_bus_timed_pop_filtered(
                self.bus,
                remaining(),
                GST_MESSAGE_EOS | GST_MESSAGE_ERROR,
            )
        };
        if !message.is_null() {
            let message_type = unsafe { (*message).type_ as u32 };
            if message_type & GST_MESSAGE_ERROR != 0 {
                let mut error: *mut GError = ptr::null_mut();
                let mut debug: *mut c_char = ptr::null_mut();
                unsafe { gst_message_parse_error(message, &mut error, &mut debug) };
                let text = error_text(error);
                if !debug.is_null() {
                    unsafe { g_free(debug as *mut c_void) };
                }
                error_result = Some(format!("GStreamer pipeline error during stop: {text}"));
            }
            unsafe { gst_message_unref(message) };
        }
        unsafe {
            let state = gst_element_set_state(self.pipeline, GST_STATE_NULL);
            if state == GST_STATE_CHANGE_FAILURE {
                error_result.get_or_insert_with(|| {
                    "GStreamer pipeline could not be stopped".to_string()
                });
            }
            let _ = gst_element_get_state(
                self.pipeline,
                ptr::null_mut(),
                ptr::null_mut(),
                remaining(),
            );
        }
        self.cleanup();
        match error_result {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Aborts the pipeline without waiting for EOS (used after a capture or
    /// push error).
    pub fn abort(mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if !self.pipeline.is_null() {
            unsafe {
                let _ = gst_element_set_state(self.pipeline, GST_STATE_NULL);
                let _ = gst_element_get_state(
                    self.pipeline,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    Duration::from_millis(500).as_nanos() as u64,
                );
            }
        }
        self.cleanup();
    }

    fn cleanup(&mut self) {
        if !self.pipeline.is_null() {
            unsafe {
                let _ = gst_element_set_state(self.pipeline, GST_STATE_NULL);
                let _ = gst_element_get_state(
                    self.pipeline,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    Duration::from_millis(250).as_nanos() as u64,
                );
            }
        }
        if !self.probe_pad.is_null() {
            if self.probe_id != 0 {
                unsafe { gst_pad_remove_probe(self.probe_pad, self.probe_id) };
            }
            let mut pad = self.probe_pad as *mut c_void;
            unsafe { gst_clear_object(&mut pad) };
            self.probe_pad = ptr::null_mut();
            self.probe_id = 0;
        }
        if !self.probe_data.is_null() {
            unsafe { drop(Box::from_raw(self.probe_data)) };
            self.probe_data = ptr::null_mut();
        }
        if !self.appsrc.is_null() {
            let mut appsrc = self.appsrc as *mut c_void;
            unsafe { gst_clear_object(&mut appsrc) };
            self.appsrc = ptr::null_mut();
        }
        if !self.caps.is_null() {
            unsafe { gst_caps_unref(self.caps) };
            self.caps = ptr::null_mut();
        }
        if !self.allocator.is_null() {
            let mut allocator = self.allocator as *mut c_void;
            unsafe { gst_clear_object(&mut allocator) };
            self.allocator = ptr::null_mut();
        }
        if !self.bus.is_null() {
            unsafe { gst_bus_set_flushing(self.bus, 1) };
            let mut bus = self.bus as *mut c_void;
            unsafe { gst_clear_object(&mut bus) };
            self.bus = ptr::null_mut();
        }
        if !self.pipeline.is_null() {
            let mut pipeline = self.pipeline as *mut c_void;
            unsafe { gst_clear_object(&mut pipeline) };
            self.pipeline = ptr::null_mut();
        }
    }
}

impl Drop for GstEncoder {
    fn drop(&mut self) {
        self.finished = true;
        self.cleanup();
    }
}

/// Checks whether an element's sink template intersects `caps`.
pub fn element_accepts_caps(element: &str, caps: &str) -> Result<(), String> {
    init()?;
    let caps_string = string_to_c(caps, "caps")?;
    let mut error: *mut GError = ptr::null_mut();
    let parse = format!("{element} name=probe");
    let parse_c = string_to_c(&parse, "probe pipeline")?;
    let probe = unsafe { gst_parse_launch(parse_c.as_ptr(), &mut error) };
    if probe.is_null() {
        return Err(format!(
            "GStreamer element `{element}` cannot be created: {}",
            error_text(error)
        ));
    }
    if !error.is_null() {
        let text = error_text(error);
        let mut probe_ptr = probe as *mut c_void;
        unsafe { gst_clear_object(&mut probe_ptr) };
        return Err(format!("GStreamer element `{element}` cannot be created: {text}"));
    }
    let sink_name = CString::new("sink").expect("static CString");
    let pad = unsafe { gst_element_get_static_pad(probe, sink_name.as_ptr()) };
    if pad.is_null() {
        let mut probe_ptr = probe as *mut c_void;
        unsafe { gst_clear_object(&mut probe_ptr) };
        return Err(format!("GStreamer element `{element}` has no sink pad"));
    }
    let template = unsafe { gst_pad_get_pad_template_caps(pad) };
    let caps_ptr = unsafe { gst_caps_from_string(caps_string.as_ptr()) };
    let intersects = if template.is_null() || caps_ptr.is_null() {
        false
    } else {
        unsafe { gst_caps_can_intersect(template, caps_ptr) != 0 }
    };
    if !caps_ptr.is_null() {
        unsafe { gst_caps_unref(caps_ptr) };
    }
    if !template.is_null() {
        unsafe { gst_caps_unref(template) };
    }
    let mut pad_ptr = pad as *mut c_void;
    unsafe { gst_clear_object(&mut pad_ptr) };
    let mut probe_ptr = probe as *mut c_void;
    unsafe { gst_clear_object(&mut probe_ptr) };
    if intersects {
        Ok(())
    } else {
        Err(format!(
            "GStreamer `{element}` does not accept DMA-BUF caps `{caps}`"
        ))
    }
}

