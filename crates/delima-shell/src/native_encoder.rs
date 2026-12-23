//! Native DMA-BUF -> VA-API hardware encoder path for the recorder.
//!
//! This module keeps the transport seam from `recorder_transport` and builds
//! the GStreamer pipeline that consumes the capture buffers directly:
//!
//! `appsrc (memory:DMABuf, DMA_DRM) ! vapostproc ! vah264enc ! h264parse ! mp4mux`
//!
//! No `rawvideo` payload, CPU `hwupload`, or CPU `videoconvert`/`format=nv12`
//! step is involved. `vapostproc` performs the colour conversion on the GPU
//! into a VA-API surface, and `vah264enc` encodes it. Plane fds are borrowed
//! and remain owned by the capture transport until `vapostproc` has emitted
//! the converted buffer (signalled through a GStreamer pad probe).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use delima_gst_ffi::{DmabufPlane, DmabufSample, GstEncoder};
use delima_native_capture::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
};

use crate::recorder::{
    AudioMode, EncoderPreference, FFMPEG_STOP_TIMEOUT, FfmpegEnvironment, RecordingOptions,
};
use crate::recorder_transport::{
    DmabufFrameDescriptor, DmabufPlaneDescriptor, FrameLease, NativeDmabufTransport,
    NativeProbeInfo,
};

/// GStreamer's VA-API elements expose `device-path` as read-only in the
/// installed plugin and use the first DRM render node. Verify the capture
/// session chose the same node before claiming the native path is usable.
pub const GST_VA_DEFAULT_RENDER_NODE: &str = "/dev/dri/renderD128";
/// Encoder name reported in logs and recorder state.
pub const HARDWARE_ENCODER_NAME: &str = "vaapi";

const MIN_VAAPI_WIDTH: u32 = 128;
const MIN_VAAPI_HEIGHT: u32 = 128;
const MAX_VAAPI_WIDTH: u32 = 4096;
const MAX_VAAPI_HEIGHT: u32 = 4096;
const AUDIO_RATE: u32 = 48_000;
const AUDIO_CHANNELS: u32 = 2;
const AUDIO_BITRATE: u32 = 160_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativePipelineConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub output: PathBuf,
    pub system_audio: Option<String>,
    pub mic_audio: Option<String>,
}

impl NativePipelineConfig {
    pub fn has_audio(&self) -> bool {
        self.system_audio.is_some() || self.mic_audio.is_some()
    }

    pub fn has_both_audio(&self) -> bool {
        self.system_audio.is_some() && self.mic_audio.is_some()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeRecordingInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// Maps a DRM fourcc to GStreamer's DMA_DRM format string prefix.
pub fn gst_drm_fourcc(fourcc: u32) -> Option<&'static str> {
    match fourcc {
        DRM_FORMAT_ARGB8888 => Some("AR24"),
        DRM_FORMAT_XRGB8888 => Some("XR24"),
        DRM_FORMAT_ABGR8888 => Some("AB24"),
        DRM_FORMAT_XBGR8888 => Some("XB24"),
        _ => None,
    }
}

/// Formats the `drm-format` caps value, including a modifier when non-linear.
pub fn gst_drm_format(fourcc: u32, modifier: u64) -> Option<String> {
    let name = gst_drm_fourcc(fourcc)?;
    if modifier == 0 {
        Some(name.to_owned())
    } else {
        Some(format!("{name}:0x{modifier:x}"))
    }
}

/// Builds the `video/x-raw(memory:DMABuf)` caps string consumed by GStreamer.
pub fn native_video_caps(
    width: u32,
    height: u32,
    fps: u32,
    fourcc: u32,
    modifier: u64,
) -> Option<String> {
    let drm_format = gst_drm_format(fourcc, modifier)?;
    Some(format!(
        "video/x-raw(memory:DMABuf), format=(string)DMA_DRM, \
         drm-format=(string){drm_format}, width=(int){width}, height=(int){height}, \
         framerate=(fraction){}/1",
        fps.max(1)
    ))
}

/// Quotes a value for a `gst_parse_launch` property string.
pub fn gst_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' | '"' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Selects the system/mic Pulse sources exactly like the legacy ffmpeg path.
pub fn native_audio_sources(
    options: &RecordingOptions,
    environment: &FfmpegEnvironment,
) -> (Option<String>, Option<String>) {
    let system = matches!(options.audio, AudioMode::System | AudioMode::Both)
        .then(|| environment.system_audio.clone())
        .flatten();
    let mic = matches!(options.audio, AudioMode::Mic | AudioMode::Both)
        .then(|| environment.mic_audio.clone())
        .flatten();
    (system, mic)
}

/// Builds the complete `gst_parse_launch` description for native recording.
pub fn build_native_pipeline_description(config: &NativePipelineConfig) -> Result<String, String> {
    validate_video_format(config.width, config.height, config.fourcc, config.modifier)?;
    let caps = native_video_caps(
        config.width,
        config.height,
        config.fps,
        config.fourcc,
        config.modifier,
    )
    .ok_or_else(|| format!("unsupported DRM fourcc {:#x}", config.fourcc))?;
    let output = gst_quote(&config.output.to_string_lossy());
    // Keep conversion, encoding and mux I/O from serializing one another.
    // Only queue converted surfaces and encoded packets, never capture leases.
    let mut description = format!(
        "appsrc name=viewsrc format=time is-live=true do-timestamp=false caps=\"{caps}\" \
         ! vapostproc name=post ! queue max-size-buffers=2 ! vah264enc ! queue max-size-buffers=4 ! h264parse \
         ! video/x-h264,stream-format=avc,alignment=au \
         ! mp4mux name=mux ! filesink location={output}"
    );
    match (config.system_audio.as_deref(), config.mic_audio.as_deref()) {
        (Some(system), Some(mic)) => {
            let system = gst_quote(system);
            let mic = gst_quote(mic);
            description.push_str(&format!(
                " audiomixer name=amix sink_0::volume=0.5 sink_1::volume=0.5 ! avenc_aac bitrate={AUDIO_BITRATE} ! queue ! mux.audio_0 \
                 pulsesrc device={system} client-name=DELIMA-Desktop ! audioconvert ! audioresample \
                 ! audio/x-raw,rate={AUDIO_RATE},format=F32LE,channels={AUDIO_CHANNELS} ! amix. \
                 pulsesrc device={mic} client-name=DELIMA-Recorder ! audioconvert ! audioresample \
                 ! audio/x-raw,rate={AUDIO_RATE},format=F32LE,channels={AUDIO_CHANNELS} ! amix."
            ));
        }
        (Some(source), None) | (None, Some(source)) => {
            let source = gst_quote(source);
            description.push_str(&format!(
                " pulsesrc device={source} client-name=DELIMA-Recorder ! audioconvert ! audioresample \
                 ! audio/x-raw,rate={AUDIO_RATE},format=F32LE,channels={AUDIO_CHANNELS} \
                 ! avenc_aac bitrate={AUDIO_BITRATE} ! queue ! mux.audio_0"
            ));
        }
        (None, None) => {}
    }
    Ok(description)
}

fn validate_video_format(
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
) -> Result<(), String> {
    if width < MIN_VAAPI_WIDTH
        || height < MIN_VAAPI_HEIGHT
        || width > MAX_VAAPI_WIDTH
        || height > MAX_VAAPI_HEIGHT
    {
        return Err(format!(
            "native VA-API supports even dimensions {MIN_VAAPI_WIDTH}..={MAX_VAAPI_WIDTH}, got {width}x{height}"
        ));
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!(
            "native VA-API requires even dimensions, got {width}x{height}"
        ));
    }
    if gst_drm_fourcc(fourcc).is_none() {
        return Err(format!(
            "native VA-API cannot import DRM fourcc {fourcc:#x}"
        ));
    }
    if modifier != 0 {
        return Err(format!(
            "GStreamer VA-API pipeline cannot negotiate non-linear modifier {modifier:#x}"
        ));
    }
    Ok(())
}

/// Validates planes of a captured descriptor before handing it to GStreamer.
pub fn validate_dmabuf_planes(
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    planes: &[DmabufPlaneDescriptor],
) -> Result<(), String> {
    validate_video_format(width, height, fourcc, modifier)?;
    if !(1..=MAX_GST_PLANES).contains(&planes.len()) {
        return Err(format!(
            "DMA-BUF frame has {} planes; expected 1..={MAX_GST_PLANES}",
            planes.len()
        ));
    }
    for (index, plane) in planes.iter().enumerate() {
        if plane.fd < 0 {
            return Err(format!("DMA-BUF plane {index} has a negative fd"));
        }
        if plane.stride <= 0 {
            return Err(format!("DMA-BUF plane {index} has an invalid stride"));
        }
        if plane.size == 0 || plane.maxsize == 0 {
            return Err(format!("DMA-BUF plane {index} has an empty size"));
        }
        if plane.maxsize < plane.size {
            return Err(format!(
                "DMA-BUF plane {index} maxsize {} is smaller than size {}",
                plane.maxsize, plane.size
            ));
        }
        let end = u64::from(plane.offset) + u64::from(plane.size);
        if end > u64::from(plane.maxsize) {
            return Err(format!(
                "DMA-BUF plane {index} exceeds its backing size ({end} > {})",
                plane.maxsize
            ));
        }
        if index == 0 && plane.stride as u64 * u64::from(height) < u64::from(plane.size) {
            return Err("DMA-BUF plane 0 stride is too small for the frame height".to_string());
        }
    }
    Ok(())
}

const MAX_GST_PLANES: usize = 4;

pub fn validate_frame_descriptor(
    frame: &DmabufFrameDescriptor,
    expected_width: u32,
    expected_height: u32,
    expected_fourcc: u32,
) -> Result<(), String> {
    if frame.width != expected_width || frame.height != expected_height {
        return Err(format!(
            "capture frame changed size to {}x{} (expected {expected_width}x{expected_height})",
            frame.width, frame.height
        ));
    }
    if frame.fourcc != expected_fourcc {
        return Err(format!(
            "capture frame changed format to {:#x} (expected {expected_fourcc:#x})",
            frame.fourcc
        ));
    }
    validate_dmabuf_planes(
        frame.width,
        frame.height,
        frame.fourcc,
        frame.modifier,
        &frame.planes,
    )
}

/// Probes native capture + hardware encoder capabilities, injecting capability
/// queries so fallback/selection can be unit-tested without live hardware.
#[allow(clippy::too_many_arguments)]
pub fn probe_hardware_encoder_with(
    options: &RecordingOptions,
    details: &NativeProbeInfo,
    environment: &FfmpegEnvironment,
    element_available: &dyn Fn(&str) -> bool,
    element_accepts_caps: &dyn Fn(&str, &str) -> Result<(), String>,
    probe_pipeline: &dyn Fn(&str) -> Result<(), String>,
) -> Result<String, String> {
    if options.encoder == EncoderPreference::Software {
        return Err("encoder preference is software".to_string());
    }
    validate_video_format(details.width, details.height, details.fourcc, details.modifier)?;
    if details.render_node != Path::new(GST_VA_DEFAULT_RENDER_NODE) {
        return Err(format!(
            "GStreamer VA-API uses {} but capture render node is {}",
            GST_VA_DEFAULT_RENDER_NODE,
            details.render_node.display()
        ));
    }
    for element in [
        "appsrc",
        "vapostproc",
        "queue",
        "vah264enc",
        "h264parse",
        "mp4mux",
        "filesink",
    ] {
        if !element_available(element) {
            return Err(format!("GStreamer element `{element}` is not installed"));
        }
    }
    let (system, mic) = native_audio_sources(options, environment);
    if system.is_some() || mic.is_some() {
        for element in ["pulsesrc", "audioconvert", "audioresample", "avenc_aac"] {
            if !element_available(element) {
                return Err(format!("GStreamer audio element `{element}` is not installed"));
            }
        }
        if system.is_some() && mic.is_some() && !element_available("audiomixer") {
            return Err("GStreamer audio element `audiomixer` is not installed".to_string());
        }
    }
    let caps = native_video_caps(
        details.width,
        details.height,
        options.fps,
        details.fourcc,
        details.modifier,
    )
    .ok_or_else(|| format!("unsupported DRM fourcc {:#x}", details.fourcc))?;
    element_accepts_caps("vapostproc", &caps)?;
    let probe = format!(
        "appsrc name=src caps=\"{caps}\" ! vapostproc ! vah264enc ! fakesink sync=false"
    );
    probe_pipeline(&probe).map_err(|error| format!("VA-API pipeline probe failed: {error}"))?;
    Ok(HARDWARE_ENCODER_NAME.to_string())
}

/// Production hardware encoder probe using the GStreamer FFI shim.
pub fn probe_hardware_encoder(
    options: &RecordingOptions,
    details: &NativeProbeInfo,
    environment: &FfmpegEnvironment,
) -> Result<String, String> {
    delima_gst_ffi::init()?;
    probe_hardware_encoder_with(
        options,
        details,
        environment,
        &delima_gst_ffi::element_available,
        &|element, caps| delima_gst_ffi::element_accepts_caps(element, caps),
        &|description| {
            delima_gst_ffi::probe_pipeline(description, Duration::from_secs(3))
        },
    )
}

/// The same monotonic clock drives real and repeated frames. If encoding
/// falls behind, advance the timestamp without queuing a burst of stale frames.
fn due_slot(elapsed: Duration, interval_ns: u64, next: u64) -> Option<u64> {
    let slot = elapsed.as_nanos() as u64 / interval_ns;
    (slot >= next).then_some(slot)
}

fn push_frame(
    encoder: &mut GstEncoder,
    leases: &mut HashMap<u64, FrameLease>,
    frame: &DmabufFrameDescriptor,
    pts_ns: u64,
    duration_ns: u64,
) -> Result<(), String> {
    let planes: Vec<DmabufPlane> = frame
        .planes
        .iter()
        .map(|plane| DmabufPlane {
            fd: plane.fd,
            offset: plane.offset,
            stride: plane.stride,
            size: plane.size,
            maxsize: plane.maxsize,
        })
        .collect();
    let lease = frame.lease();
    let sample = DmabufSample {
        width: frame.width,
        height: frame.height,
        fourcc: frame.fourcc,
        pts_ns,
        duration_ns,
        planes: &planes,
    };
    encoder.push_dmabuf(&sample)?;
    leases.insert(pts_ns, lease);
    Ok(())
}

/// Runs the native recorder worker. Startup status is reported through
/// `ready`; after the first frame has been handed to the hardware encoder the
/// channel receives `Ok` and the function loops until stop or error.
pub fn run_native_recording_worker(
    options: RecordingOptions,
    environment: FfmpegEnvironment,
    output: PathBuf,
    stop: Arc<AtomicBool>,
    ready: SyncSender<Result<NativeRecordingInfo, String>>,
) -> Result<(), String> {
    let mut ready_sent = false;
    let result = run_native_recording_inner(
        options,
        environment,
        output,
        stop,
        &ready,
        &mut ready_sent,
    );
    if !ready_sent {
        let message = result
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(|| "native recorder failed during startup".to_string());
        let _ = ready.send(Err(message));
    }
    result
}

fn run_native_recording_inner(
    options: RecordingOptions,
    environment: FfmpegEnvironment,
    output: PathBuf,
    stop: Arc<AtomicBool>,
    ready: &SyncSender<Result<NativeRecordingInfo, String>>,
    ready_sent: &mut bool,
) -> Result<(), String> {
    let mut transport = NativeDmabufTransport::open(&options)?;
    let width = transport.width();
    let height = transport.height();
    let fps = transport.fps();
    let fourcc = transport
        .fourcc()
        .ok_or_else(|| "native capture session is not DMA-BUF".to_string())?;
    let modifier = transport.modifier().unwrap_or(0);
    validate_video_format(width, height, fourcc, modifier)?;
    let (system_audio, mic_audio) = native_audio_sources(&options, &environment);
    let config = NativePipelineConfig {
        width,
        height,
        fps,
        fourcc,
        modifier,
        output: output.clone(),
        system_audio,
        mic_audio,
    };
    let description = build_native_pipeline_description(&config)?;
    let caps = native_video_caps(width, height, fps, fourcc, modifier)
        .ok_or_else(|| format!("unsupported DRM fourcc {fourcc:#x}"))?;
    let mut encoder = GstEncoder::start(&description, "viewsrc", "post", &caps)?;

    let interval_ns = 1_000_000_000_u64 / u64::from(fps.max(1));
    let mut next_slot = 1_u64;
    let mut leases: HashMap<u64, FrameLease> = HashMap::new();

    let startup_deadline = Instant::now() + Duration::from_secs(5);
    let first = loop {
        if stop.load(Ordering::Acquire) {
            encoder.abort();
            return Err("native recording stopped during startup".to_string());
        }
        match transport.next_frame(Duration::from_millis(2)) {
            Ok(Some(frame)) => break frame,
            Ok(None) => {
                if Instant::now() >= startup_deadline {
                    encoder.abort();
                    return Err("timed out waiting for the first native capture frame".to_string());
                }
            }
            Err(error) => {
                encoder.abort();
                return Err(error);
            }
        }
    };
    if let Err(error) = validate_frame_descriptor(&first, width, height, fourcc) {
        encoder.abort();
        return Err(error);
    }
    let clock = Instant::now();
    let first_pts = 0;
    if let Err(error) = push_frame(&mut encoder, &mut leases, &first, first_pts, interval_ns) {
        encoder.abort();
        return Err(error);
    }
    if let Err(error) = encoder.wait_playing(Duration::from_secs(2)) {
        encoder.abort();
        return Err(error);
    }
    if let Err(error) = encoder.poll_error_timeout(Duration::from_millis(50)) {
        encoder.abort();
        return Err(error);
    }
    let mut last = first;
    if ready
        .send(Ok(NativeRecordingInfo { width, height, fps }))
        .is_err()
    {
        encoder.abort();
        return Ok(());
    }
    *ready_sent = true;

    let loop_result: Result<(), String> = loop {
        if stop.load(Ordering::Acquire) {
            break Ok(());
        }
        for pts in encoder.take_released() {
            leases.remove(&pts);
        }
        if let Err(error) = encoder.poll_error() {
            break Err(error);
        }
        let deadline = Duration::from_nanos(next_slot * interval_ns);
        let wait = deadline.saturating_sub(clock.elapsed());
        match transport.next_frame(wait) {
            Ok(Some(frame)) => {
                if let Err(error) = validate_frame_descriptor(&frame, width, height, fourcc) {
                    break Err(error);
                }
                last = frame;
            }
            Ok(None) => {}
            Err(error) => break Err(error),
        }
        let Some(slot) = due_slot(clock.elapsed(), interval_ns, next_slot) else {
            continue;
        };
        next_slot = slot + 1;
        if encoder.queue_buffers() <= 2
            && let Err(error) = push_frame(&mut encoder, &mut leases, &last, slot * interval_ns, interval_ns)
        {
            break Err(error);
        }
    };

    match loop_result {
        Ok(()) => {
            let finish_timeout = if config.has_audio() {
                FFMPEG_STOP_TIMEOUT.min(Duration::from_millis(750))
            } else {
                FFMPEG_STOP_TIMEOUT
            };
            let finish = encoder.finish(finish_timeout);
            leases.clear();
            drop(last);
            transport.stop();
            finish
        }
        Err(error) => {
            // Finalize the MP4 even on a capture/format error (for example an
            // output mode change that the native pipeline cannot renegotiate)
            // so the last playable file is not left with an unfinalized moov.
            let finish_timeout = if config.has_audio() {
                FFMPEG_STOP_TIMEOUT.min(Duration::from_millis(750))
            } else {
                FFMPEG_STOP_TIMEOUT
            };
            let _ = encoder.finish(finish_timeout);
            leases.clear();
            drop(last);
            transport.stop();
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::RecordTarget;

    #[test]
    fn late_damage_does_not_duplicate_a_repeat_or_shift_the_timeline() {
        let tick = 1_000_000_000 / 60;
        let at = |n| Duration::from_nanos(n);
        assert_eq!(due_slot(at(tick), tick, 1), Some(1));
        assert_eq!(due_slot(at(tick + 400_000), tick, 2), None);
        assert_eq!(due_slot(at(2 * tick), tick, 2), Some(2));
        assert_eq!(due_slot(at(8 * tick + 1), tick, 3), Some(8));
        assert_eq!(due_slot(at(8 * tick + 2), tick, 9), None);
    }

    fn recording_options(encoder: EncoderPreference, audio: AudioMode) -> RecordingOptions {
        RecordingOptions {
            target: RecordTarget::Full("DP-1".to_string()),
            fps: 60,
            include_cursor: true,
            audio,
            encoder,
        }
    }

    fn details() -> NativeProbeInfo {
        NativeProbeInfo {
            width: 1920,
            height: 1080,
            fourcc: DRM_FORMAT_ARGB8888,
            modifier: 0,
            render_node: PathBuf::from(GST_VA_DEFAULT_RENDER_NODE),
        }
    }

    fn base_config() -> NativePipelineConfig {
        NativePipelineConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            fourcc: DRM_FORMAT_ARGB8888,
            modifier: 0,
            output: PathBuf::from("/tmp/Recording test.mp4"),
            system_audio: None,
            mic_audio: None,
        }
    }

    #[test]
    fn format_mapping_matches_gstreamer_dma_drm_names() {
        assert_eq!(gst_drm_format(DRM_FORMAT_ARGB8888, 0).as_deref(), Some("AR24"));
        assert_eq!(gst_drm_format(DRM_FORMAT_XRGB8888, 0).as_deref(), Some("XR24"));
        assert_eq!(gst_drm_format(DRM_FORMAT_ABGR8888, 0).as_deref(), Some("AB24"));
        assert_eq!(gst_drm_format(DRM_FORMAT_XBGR8888, 0).as_deref(), Some("XB24"));
        assert_eq!(
            gst_drm_format(DRM_FORMAT_ARGB8888, 0x0100_0000_0000_0001).as_deref(),
            Some("AR24:0x100000000000001")
        );
        assert_eq!(gst_drm_format(0x1234, 0), None);
        let caps = native_video_caps(1920, 1080, 60, DRM_FORMAT_ARGB8888, 0).unwrap();
        assert!(caps.contains("memory:DMABuf"));
        assert!(caps.contains("format=(string)DMA_DRM"));
        assert!(caps.contains("drm-format=(string)AR24"));
        assert!(caps.contains("width=(int)1920"));
        assert!(caps.contains("framerate=(fraction)60/1"));
    }

    #[test]
    fn native_pipeline_description_is_dmabuf_only_and_escapes_paths() {
        let description = build_native_pipeline_description(&base_config()).unwrap();
        assert!(description.contains("appsrc name=viewsrc"));
        assert!(description.contains("format=time is-live=true"));
        assert!(description.contains("vapostproc name=post ! queue max-size-buffers=2"));
        assert!(description.contains("vah264enc ! queue max-size-buffers=4"));
        assert!(description.contains("vah264enc"));
        assert!(description.contains("h264parse"));
        assert!(description.contains("mp4mux name=mux"));
        assert!(description.contains("filesink location=\"/tmp/Recording test.mp4\""));
        for forbidden in ["rawvideo", "hwupload", "videoconvert", "format=nv12"] {
            assert!(
                !description.contains(forbidden),
                "native pipeline must not contain CPU step `{forbidden}`"
            );
        }
        assert_eq!(gst_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }

    #[test]
    fn native_pipeline_wires_audio_modes_equivalent_to_ffmpeg() {
        let none = build_native_pipeline_description(&base_config()).unwrap();
        assert!(!none.contains("pulsesrc"));
        assert!(!none.contains("mux.audio_0"));

        let mut system = base_config();
        system.system_audio = Some("alsa_output.sink.monitor".to_string());
        let description = build_native_pipeline_description(&system).unwrap();
        assert_eq!(description.matches("pulsesrc device=").count(), 1);
        assert!(description.contains("pulsesrc device=\"alsa_output.sink.monitor\""));
        assert!(description.contains("mux.audio_0"));
        assert!(description.contains("avenc_aac"));
        assert!(!description.contains("audiomixer"));

        let mut both = system.clone();
        both.mic_audio = Some("alsa_input.mic \"1\"".to_string());
        let description = build_native_pipeline_description(&both).unwrap();
        assert_eq!(description.matches("pulsesrc device=").count(), 2);
        assert!(description.contains("audiomixer name=amix sink_0::volume=0.5 sink_1::volume=0.5"));
        assert!(description.contains("pulsesrc device=\"alsa_input.mic \\\"1\\\"\""));
        assert!(description.contains("amix."));
        assert!(description.contains("mux.audio_0"));
    }

    #[test]
    fn native_audio_source_selection_mirrors_ffmpeg_modes() {
        let environment = FfmpegEnvironment {
            vaapi_available: false,
            vaapi_device: PathBuf::from("/dev/dri/renderD128"),
            system_audio: Some("monitor".to_string()),
            mic_audio: Some("mic".to_string()),
        };
        assert_eq!(
            native_audio_sources(&recording_options(EncoderPreference::Auto, AudioMode::None), &environment),
            (None, None)
        );
        assert_eq!(
            native_audio_sources(&recording_options(EncoderPreference::Auto, AudioMode::System), &environment),
            (Some("monitor".to_string()), None)
        );
        assert_eq!(
            native_audio_sources(&recording_options(EncoderPreference::Auto, AudioMode::Mic), &environment),
            (None, Some("mic".to_string()))
        );
        let partial = FfmpegEnvironment {
            system_audio: Some("monitor".to_string()),
            mic_audio: None,
            ..environment
        };
        assert_eq!(
            native_audio_sources(&recording_options(EncoderPreference::Auto, AudioMode::Both), &partial),
            (Some("monitor".to_string()), None)
        );
    }

    #[test]
    fn dmabuf_plane_validation_rejects_bad_layouts() {
        let valid = DmabufPlaneDescriptor {
            fd: 3,
            offset: 0,
            stride: 1920 * 4,
            size: 1920 * 4 * 1080,
            maxsize: 1920 * 4 * 1080,
        };
        assert!(validate_dmabuf_planes(1920, 1080, DRM_FORMAT_ARGB8888, 0, &[valid]).is_ok());
        assert!(validate_dmabuf_planes(1920, 1080, DRM_FORMAT_ARGB8888, 0, &[]).is_err());
        let bad_fd = DmabufPlaneDescriptor { fd: -1, ..valid };
        assert!(validate_dmabuf_planes(1920, 1080, DRM_FORMAT_ARGB8888, 0, &[bad_fd]).is_err());
        let bad_stride = DmabufPlaneDescriptor { stride: 0, ..valid };
        assert!(validate_dmabuf_planes(1920, 1080, DRM_FORMAT_ARGB8888, 0, &[bad_stride]).is_err());
        let bad_size = DmabufPlaneDescriptor {
            maxsize: valid.size - 1,
            ..valid
        };
        assert!(validate_dmabuf_planes(1920, 1080, DRM_FORMAT_ARGB8888, 0, &[bad_size]).is_err());
        let bad_offset = DmabufPlaneDescriptor {
            offset: 4,
            maxsize: valid.size,
            ..valid
        };
        assert!(validate_dmabuf_planes(1920, 1080, DRM_FORMAT_ARGB8888, 0, &[bad_offset]).is_err());
        assert!(validate_dmabuf_planes(64, 64, DRM_FORMAT_ARGB8888, 0, &[valid]).is_err());
        assert!(validate_dmabuf_planes(1921, 1080, DRM_FORMAT_ARGB8888, 0, &[valid]).is_err());
        assert!(validate_dmabuf_planes(1920, 1080, 0x1234, 0, &[valid]).is_err());
        assert!(validate_dmabuf_planes(1920, 1080, DRM_FORMAT_ARGB8888, 1, &[valid]).is_err());
    }

    #[test]
    fn hardware_probe_matrix_reports_clear_fallbacks() {
        let environment = FfmpegEnvironment::default();
        let options = recording_options(EncoderPreference::Auto, AudioMode::None);
        let details = details();
        let available = |_name: &str| true;
        let accepts = |_element: &str, _caps: &str| Ok(());
        let probe = |_description: &str| Ok(());

        assert_eq!(
            probe_hardware_encoder_with(
                &options,
                &details,
                &environment,
                &available,
                &accepts,
                &probe,
            ),
            Ok("vaapi".to_string())
        );

        let software = recording_options(EncoderPreference::Software, AudioMode::None);
        assert!(
            probe_hardware_encoder_with(
                &software,
                &details,
                &environment,
                &available,
                &accepts,
                &probe,
            )
            .unwrap_err()
            .contains("software")
        );

        let missing_element = |name: &str| name != "vah264enc";
        assert!(
            probe_hardware_encoder_with(
                &options,
                &details,
                &environment,
                &missing_element,
                &accepts,
                &probe,
            )
            .unwrap_err()
            .contains("vah264enc")
        );

        let bad_modifier = NativeProbeInfo {
            modifier: 0x0100_0000_0000_0001,
            ..details.clone()
        };
        assert!(
            probe_hardware_encoder_with(
                &options,
                &bad_modifier,
                &environment,
                &available,
                &accepts,
                &probe,
            )
            .unwrap_err()
            .contains("modifier")
        );

        let rejected_caps = |_element: &str, _caps: &str| Err("format mismatch".to_string());
        assert!(
            probe_hardware_encoder_with(
                &options,
                &details,
                &environment,
                &available,
                &rejected_caps,
                &probe,
            )
            .unwrap_err()
            .contains("format mismatch")
        );

        let bad_pipeline = |_description: &str| Err("driver missing".to_string());
        assert!(
            probe_hardware_encoder_with(
                &options,
                &details,
                &environment,
                &available,
                &accepts,
                &bad_pipeline,
            )
            .unwrap_err()
            .contains("driver missing")
        );

        let wrong_node = NativeProbeInfo {
            render_node: PathBuf::from("/dev/dri/renderD129"),
            ..details.clone()
        };
        assert!(
            probe_hardware_encoder_with(
                &options,
                &wrong_node,
                &environment,
                &available,
                &accepts,
                &probe,
            )
            .unwrap_err()
            .contains("render node")
        );

        let both_audio = recording_options(EncoderPreference::Auto, AudioMode::Both);
        let audio_env = FfmpegEnvironment {
            system_audio: Some("monitor".to_string()),
            mic_audio: Some("mic".to_string()),
            ..environment
        };
        let missing_mixer = |name: &str| name != "audiomixer";
        assert!(
            probe_hardware_encoder_with(
                &both_audio,
                &details,
                &audio_env,
                &missing_mixer,
                &accepts,
                &probe,
            )
            .unwrap_err()
            .contains("audiomixer")
        );
    }
}
