//! Native screen recording: the compositor capture-socket client, the
//! `ffmpeg` pipeline, recording naming/output helpers, and the shared
//! `delima-recorder.sock` control/state seam.
//!
//! The recorder talks to the compositor's `delima-capture.sock`:
//!
//! * `LIST\n` returns the available outputs.
//! * `STREAM output=... region=... cursor=... fps=...\n` starts a stream and
//!   answers `OK <w> <h> rgba8 <fps>`, followed by `CHFR`-tagged RGBA frames.
//! * Recording options and live state are shared between `delima-shell` and
//!   the standalone `delima-capture` app through `delima-recorder.sock` and an
//!   atomically-replaced state file.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Capture daemon socket name under the runtime directory.
pub const CAPTURE_SOCKET_NAME: &str = "delima-capture.sock";
/// Shared recorder control socket name under the runtime directory.
pub const RECORDER_SOCKET_NAME: &str = "delima-recorder.sock";
/// Atomic status state file name under the runtime directory.
pub const RECORDER_STATE_NAME: &str = "delima-recorder.state";

/// Smallest legal video edge for YUV420p / H.264 compatibility.
pub const MIN_VIDEO_DIMENSION: u32 = 16;
/// How long the frame reader waits before re-sending the last frame.
pub const IDLE_FRAME_RESEND: Duration = Duration::from_millis(100);
/// Grace period for `ffmpeg` to finalize the MP4 after stdin closes.
pub const FFMPEG_STOP_TIMEOUT: Duration = Duration::from_secs(4);
/// Error returned when a recording start is cancelled before it becomes ready.
pub const RECORDING_START_CANCELLED: &str = "Recording start was cancelled.";

/// Audio source selection for a recording.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AudioMode {
    #[default]
    None,
    System,
    Mic,
    Both,
}

impl AudioMode {
    /// Stable key used by the socket/state protocols.
    #[must_use]
    pub fn as_key(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::System => "system",
            Self::Mic => "mic",
            Self::Both => "both",
        }
    }

    /// Human label for the standalone app.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Off",
            Self::System => "System Audio",
            Self::Mic => "Microphone",
            Self::Both => "System + Mic",
        }
    }

    /// Parses a key or a display label.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "muted" => Some(Self::None),
            "system" | "system-audio" | "system audio" | "sink" | "desktop" => Some(Self::System),
            "mic" | "microphone" | "source" | "input" => Some(Self::Mic),
            "both" | "system+mic" | "system + mic" | "all" => Some(Self::Both),
            _ => None,
        }
    }

    pub const ALL: [Self; 4] = [Self::None, Self::System, Self::Mic, Self::Both];
}

/// Video encoder preference.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EncoderPreference {
    #[default]
    Auto,
    Vaapi,
    Software,
}

impl EncoderPreference {
    #[must_use]
    pub fn as_key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vaapi => "vaapi",
            Self::Software => "software",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (VA-API)",
            Self::Vaapi => "VA-API (H.264)",
            Self::Software => "Software (x264)",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "auto (va-api)" | "auto (vaapi)" => Some(Self::Auto),
            "vaapi" | "va-api" | "hardware" | "hw" | "vaapi (h.264)" => Some(Self::Vaapi),
            "software" | "x264" | "libx264" | "software (x264)" => Some(Self::Software),
            _ => None,
        }
    }

    pub const ALL: [Self; 3] = [Self::Auto, Self::Vaapi, Self::Software];
}

/// What the capture stream records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecordTarget {
    /// A whole output by name.
    Full(String),
    /// A source-pixel rectangle on an output.
    Region {
        output: String,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

impl RecordTarget {
    /// The output name targeted by this capture.
    #[must_use]
    pub fn output(&self) -> &str {
        match self {
            Self::Full(output) | Self::Region { output, .. } => output,
        }
    }

    /// The normalized source rectangle, if this is a region capture.
    #[must_use]
    pub fn region(&self) -> Option<(i32, i32, u32, u32)> {
        match self {
            Self::Full(_) => None,
            Self::Region {
                x,
                y,
                width,
                height,
                ..
            } => {
                let (width, height) = even_dimensions(*width, *height);
                Some(((*x).max(0), (*y).max(0), width, height))
            }
        }
    }

    /// Clamps a region request to even, >=16x16 dimensions.
    #[must_use]
    pub fn normalized(&self) -> Self {
        match self {
            Self::Full(output) => Self::Full(output.clone()),
            Self::Region {
                output,
                x,
                y,
                width,
                height,
            } => {
                let (width, height) = even_dimensions(*width, *height);
                Self::Region {
                    output: output.clone(),
                    x: (*x).max(0),
                    y: (*y).max(0),
                    width,
                    height,
                }
            }
        }
    }
}

/// Complete options for one recording.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordingOptions {
    pub target: RecordTarget,
    pub fps: u32,
    pub include_cursor: bool,
    pub audio: AudioMode,
    pub encoder: EncoderPreference,
}

impl Default for RecordingOptions {
    fn default() -> Self {
        Self {
            target: RecordTarget::Full("default".to_string()),
            fps: 60,
            include_cursor: true,
            audio: AudioMode::None,
            encoder: EncoderPreference::Auto,
        }
    }
}

impl RecordingOptions {
    /// Returns options with a supported frame rate and even region dimensions.
    #[must_use]
    pub fn normalized(&self) -> Self {
        let mut options = self.clone();
        options.fps = normalize_fps(options.fps);
        options.target = options.target.normalized();
        options
    }
}

/// Alternate name used by callers that omit the `Recording` suffix.
pub type RecordOptions = RecordingOptions;
/// Alternate name for the target enum.
pub type RecordingTarget = RecordTarget;
/// Alternate name for the target enum.
pub type CaptureTarget = RecordTarget;

/// Normalizes a requested frame rate to the supported 30/60 set.
#[must_use]
pub fn normalize_fps(fps: u32) -> u32 {
    if fps >= 45 { 60 } else { 30 }
}

/// Enforces even dimensions and a minimum edge of 16 pixels.
#[must_use]
pub fn even_dimensions(width: u32, height: u32) -> (u32, u32) {
    (
        (width & !1).max(MIN_VIDEO_DIMENSION),
        (height & !1).max(MIN_VIDEO_DIMENSION),
    )
}

/// Alias spelling used in some call sites.
#[must_use]
pub fn clamp_even_dimensions(width: u32, height: u32) -> (u32, u32) {
    even_dimensions(width, height)
}

/// Returns the even crop dimensions of a real stream; rejects streams too
/// small to satisfy the 16x16 minimum.
pub fn stream_video_dimensions(width: u32, height: u32) -> Result<(u32, u32), String> {
    if width < MIN_VIDEO_DIMENSION || height < MIN_VIDEO_DIMENSION {
        return Err(format!(
            "Capture stream is too small ({width}x{height}); minimum is 16x16."
        ));
    }
    Ok((width & !1, height & !1))
}

/// One output reported by the capture daemon's `LIST` command.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CaptureOutput {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Parsed `OK <w> <h> rgba8 <fps>` stream handshake.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamHello {
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub fps: u32,
}

/// Parses one output line from `LIST`.
fn parse_output_line(line: &str) -> Option<CaptureOutput> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.eq_ignore_ascii_case("OK")
        || trimmed.to_ascii_uppercase().starts_with("ERR")
    {
        return None;
    }

    // Tolerate `OK <output...>` and `output <output...>` prefixes.
    let mut rest = trimmed;
    if let Some(rest_ok) = rest.strip_prefix("OK ") {
        rest = rest_ok.trim();
    } else if rest.eq_ignore_ascii_case("OK") {
        return None;
    }
    for prefix in ["OUTPUT ", "output ", "OUT ", "out ", "DISPLAY ", "display "] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            rest = stripped.trim();
            break;
        }
    }

    let mut output = CaptureOutput::default();
    let mut width_tokens: Vec<u32> = Vec::new();
    let mut primary = false;
    for token in rest.split_whitespace() {
        let token = token.trim_matches(',');
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("name=") {
            output.name = value.to_string();
            continue;
        }
        if lower == "primary"
            || lower == "focused"
            || lower == "primary=true"
            || lower == "primary=1"
        {
            primary = true;
            continue;
        }
        if let Some(value) = lower
            .strip_prefix("width=")
            .or_else(|| lower.strip_prefix("w="))
        {
            if let Ok(width) = value.parse::<u32>() {
                output.width = width;
            }
            continue;
        }
        if let Some(value) = lower
            .strip_prefix("height=")
            .or_else(|| lower.strip_prefix("h="))
        {
            if let Ok(height) = value.parse::<u32>() {
                output.height = height;
            }
            continue;
        }
        if let Some(value) = lower.strip_prefix("output=") {
            if output.name.is_empty() {
                output.name = value.to_string();
            }
            continue;
        }
        if let Some((w, h)) = parse_dimension_token(token) {
            output.width = w;
            output.height = h;
            continue;
        }
        if let Ok(number) = token.parse::<u32>() {
            width_tokens.push(number);
            continue;
        }
        if output.name.is_empty() {
            if let Some(name) = token.strip_suffix('*') {
                output.name = name.to_string();
                primary = true;
            } else {
                output.name = token.to_string();
            }
        }
    }

    if output.width == 0 && output.height == 0 && width_tokens.len() >= 2 {
        output.width = width_tokens[0];
        output.height = width_tokens[1];
    }
    if output.name.is_empty() {
        return None;
    }
    output.primary = primary;
    Some(output)
}

fn parse_dimension_token(token: &str) -> Option<(u32, u32)> {
    let (w, h) = token
        .split_once('x')
        .or_else(|| token.split_once('X'))
        .or_else(|| token.split_once(':'))?;
    let w = w.parse::<u32>().ok()?;
    let h = h.parse::<u32>().ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// Parses the full `LIST` response into outputs.
pub fn parse_output_list(response: &str) -> Result<Vec<CaptureOutput>, String> {
    let mut outputs = Vec::new();
    let mut saw_ok = false;
    for line in response.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("OK") {
            saw_ok = true;
            continue;
        }
        if let Some(message) = trimmed.strip_prefix("ERR") {
            return Err(message.trim().to_string());
        }
        // `OK <count>` is a valid empty/header line.
        if trimmed.starts_with("OK ") && trimmed[3..].trim().parse::<usize>().is_ok() {
            saw_ok = true;
            continue;
        }
        if let Some(output) = parse_output_line(trimmed) {
            outputs.push(output);
        }
    }
    if outputs.is_empty() && !saw_ok && !response.trim().is_empty() {
        return Err("Capture daemon returned no usable outputs.".to_string());
    }
    Ok(outputs)
}

/// Parses the stream handshake line.
pub fn parse_stream_hello(line: &str) -> Result<StreamHello, String> {
    let trimmed = line.trim();
    if let Some(message) = trimmed.strip_prefix("ERR") {
        return Err(message.trim().to_string());
    }
    let rest = trimmed
        .strip_prefix("OK")
        .ok_or_else(|| format!("Unexpected capture stream response: {trimmed}"))?;
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() < 4 {
        return Err(format!("Malformed capture stream response: {trimmed}"));
    }
    let width = tokens[0]
        .parse::<u32>()
        .map_err(|_| format!("Invalid capture stream width: {}", tokens[0]))?;
    let height = tokens[1]
        .parse::<u32>()
        .map_err(|_| format!("Invalid capture stream height: {}", tokens[1]))?;
    if width == 0 || height == 0 {
        return Err("Capture stream reported zero dimensions.".to_string());
    }
    if !tokens[2].eq_ignore_ascii_case("rgba8") && !tokens[2].eq_ignore_ascii_case("rgba") {
        return Err(format!("Unsupported capture pixel format: {}", tokens[2]));
    }
    let fps = tokens[3]
        .parse::<u32>()
        .map_err(|_| format!("Invalid capture stream fps: {}", tokens[3]))?;
    if fps == 0 {
        return Err("Capture stream reported zero fps.".to_string());
    }
    Ok(StreamHello {
        width,
        height,
        format: tokens[2].to_ascii_lowercase(),
        fps,
    })
}

/// Builds the `STREAM` command for the capture daemon.
#[must_use]
pub fn stream_request(options: &RecordingOptions) -> String {
    let options = options.normalized();
    let cursor = if options.include_cursor { 1 } else { 0 };
    match &options.target {
        RecordTarget::Full(output) => format!(
            "STREAM output={output} region=full cursor={cursor} fps={}\n",
            options.fps
        ),
        RecordTarget::Region {
            output,
            x,
            y,
            width,
            height,
        } => format!(
            "STREAM output={output} region={x},{y},{width},{height} cursor={cursor} fps={}\n",
            options.fps
        ),
    }
}

/// Runtime directory: `$XDG_RUNTIME_DIR`, otherwise `/run/user/<uid>`.
#[must_use]
pub fn runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(uid) = proc_status_uid().or_else(|| proc_status_uid_from_text(&read_proc_status()))
    {
        return PathBuf::from(format!("/run/user/{uid}"));
    }
    PathBuf::from("/run/user/0")
}

fn read_proc_status() -> String {
    std::fs::read_to_string("/proc/self/status").unwrap_or_default()
}

/// Extracts the effective user id from `/proc/self/status` text.
#[must_use]
pub fn proc_status_uid_from_text(text: &str) -> Option<u32> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
    }
    None
}

fn proc_status_uid() -> Option<u32> {
    proc_status_uid_from_text(&read_proc_status())
}

/// Path to the compositor capture daemon socket.
#[must_use]
pub fn capture_socket_path() -> PathBuf {
    runtime_dir().join(CAPTURE_SOCKET_NAME)
}

/// Path to the shared shell/capture control socket.
#[must_use]
pub fn recorder_socket_path() -> PathBuf {
    runtime_dir().join(RECORDER_SOCKET_NAME)
}

/// Path to the atomic recorder status state file.
#[must_use]
pub fn recorder_state_path() -> PathBuf {
    runtime_dir().join(RECORDER_STATE_NAME)
}

/// Parses `$XDG_CONFIG_HOME/user-dirs.dirs` for `XDG_VIDEOS_DIR`.
#[must_use]
pub fn parse_user_dirs_videos(text: &str, home: Option<&Path>) -> Option<PathBuf> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "XDG_VIDEOS_DIR" {
            continue;
        }
        let mut value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        if let Some(home) = home {
            let home_text = home.to_string_lossy();
            value = value.replace("$HOME", &home_text);
            if value == "~" {
                value = home_text.into_owned();
            } else if let Some(rest) = value.strip_prefix("~/") {
                value = home.join(rest).to_string_lossy().into_owned();
            }
        }
        if !value.is_empty() {
            return Some(PathBuf::from(value));
        }
    }
    None
}

fn probe_videos_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_VIDEOS_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    if let Some(config_home) = config_home
        && let Ok(text) = std::fs::read_to_string(config_home.join("user-dirs.dirs"))
        && let Some(dir) = parse_user_dirs_videos(&text, home.as_deref())
    {
        return Some(dir);
    }
    home.map(|home| home.join("Videos"))
}

/// Resolves `<Videos>/Recordings`; falls back to `$HOME/Recordings`.
#[must_use]
pub fn recordings_dir() -> PathBuf {
    if let Some(videos) = probe_videos_dir() {
        if std::env::var_os("XDG_VIDEOS_DIR").is_some() {
            return videos.join("Recordings");
        }
        // A configured user-dirs entry is used as-is; the implicit
        // `$HOME/Videos` only wins when that directory exists, otherwise the
        // documented `$HOME/Recordings` fallback applies.
        let configured = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(|home| PathBuf::from(home).join(".config"))
            })
            .and_then(|config| std::fs::read_to_string(config.join("user-dirs.dirs")).ok())
            .and_then(|text| {
                let home = std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from);
                parse_user_dirs_videos(&text, home.as_deref())
            });
        if configured.is_some() || videos.is_dir() {
            return videos.join("Recordings");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
            return PathBuf::from(home).join("Recordings");
        }
        return videos.join("Recordings");
    }
    PathBuf::from("Recordings")
}

/// Pure directory resolver for tests and callers with injected inputs.
#[must_use]
pub fn recordings_dir_from(videos: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    let base = videos
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| {
            home.filter(|path| !path.as_os_str().is_empty())
                .map(|home| home.join("Videos"))
        })
        .unwrap_or_else(|| PathBuf::from("Videos"));
    base.join("Recordings")
}

/// Formats `Recording_YYYY-MM-DD_HH-MM-SS.mp4`.
#[must_use]
pub fn recording_filename(
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
) -> String {
    format!("Recording_{year:04}-{month:02}-{day:02}_{hour:02}-{minute:02}-{second:02}.mp4")
}

/// Formats the current local time as the recording filename.
#[must_use]
pub fn recording_filename_now() -> String {
    if let Ok(now) = gtk::glib::DateTime::now_local() {
        return recording_filename(
            now.year(),
            now.month(),
            now.day_of_month(),
            now.hour(),
            now.minute(),
            now.second(),
        );
    }
    if let Ok(now) = gtk::glib::DateTime::now_utc() {
        return recording_filename(
            now.year(),
            now.month(),
            now.day_of_month(),
            now.hour(),
            now.minute(),
            now.second(),
        );
    }
    "Recording.mp4".to_string()
}

/// Formats an elapsed recording second count as `MM:SS`.
#[must_use]
pub fn format_rec_elapsed(elapsed_secs: u64) -> String {
    let minutes = elapsed_secs / 60;
    let seconds = elapsed_secs % 60;
    format!("{minutes:02}:{seconds:02}")
}

/// Formats the panel/island REC pill label as `REC MM:SS`.
#[must_use]
pub fn format_rec_label(elapsed_secs: u64) -> String {
    format!("REC {}", format_rec_elapsed(elapsed_secs))
}

/// Runtime environment for building an `ffmpeg` argv.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FfmpegEnvironment {
    pub vaapi_available: bool,
    pub vaapi_device: PathBuf,
    pub system_audio: Option<String>,
    pub mic_audio: Option<String>,
}

impl Default for FfmpegEnvironment {
    fn default() -> Self {
        Self {
            vaapi_available: false,
            vaapi_device: PathBuf::from("/dev/dri/renderD128"),
            system_audio: None,
            mic_audio: None,
        }
    }
}

/// Whether `encoder` selects hardware VA-API encoding given availability.
#[must_use]
pub fn should_use_vaapi(preference: EncoderPreference, vaapi_available: bool) -> bool {
    vaapi_available
        && matches!(
            preference,
            EncoderPreference::Auto | EncoderPreference::Vaapi
        )
}

/// Whether an `ffmpeg -hide_banner -encoders` listing contains `h264_vaapi`.
#[must_use]
pub fn encoders_list_has(listing: &str, encoder: &str) -> bool {
    listing
        .lines()
        .any(|line| line.split_whitespace().any(|token| token == encoder))
}

/// Builds the `ffmpeg` argv for a rawvideo RGBA stream plus optional audio.
#[must_use]
pub fn build_ffmpeg_args(
    width: u32,
    height: u32,
    fps: u32,
    options: &RecordingOptions,
    output: &Path,
    environment: &FfmpegEnvironment,
) -> Vec<OsString> {
    let (width, height) = (
        width.max(MIN_VIDEO_DIMENSION),
        height.max(MIN_VIDEO_DIMENSION),
    );
    let fps = normalize_fps(fps);
    let mut args: Vec<OsString> = Vec::new();
    macro_rules! push {
        ($value:expr) => {
            args.push(OsString::from($value));
        };
    }

    push!("-y");
    push!("-f");
    push!("rawvideo");
    push!("-pixel_format");
    push!("rgba");
    push!("-video_size");
    args.push(OsString::from(format!("{width}x{height}")));
    push!("-framerate");
    args.push(OsString::from(fps.to_string()));
    push!("-use_wallclock_as_timestamps");
    push!("1");
    push!("-i");
    push!("pipe:0");

    let system = match options.audio {
        AudioMode::System | AudioMode::Both => environment.system_audio.as_deref(),
        AudioMode::None | AudioMode::Mic => None,
    };
    let mic = match options.audio {
        AudioMode::Mic | AudioMode::Both => environment.mic_audio.as_deref(),
        AudioMode::None | AudioMode::System => None,
    };
    let mut audio_inputs: Vec<&str> = Vec::new();
    if let Some(source) = system {
        audio_inputs.push(source);
    }
    if let Some(source) = mic {
        audio_inputs.push(source);
    }

    if audio_inputs.len() == 2 && options.audio == AudioMode::Both {
        for source in &audio_inputs {
            push!("-f");
            push!("pulse");
            push!("-i");
            args.push(OsString::from(*source));
        }
        push!("-filter_complex");
        push!("amix=inputs=2:duration=longest[aout]");
        push!("-map");
        push!("0:v:0");
        push!("-map");
        push!("[aout]");
    } else if let Some(source) = audio_inputs.first() {
        push!("-f");
        push!("pulse");
        push!("-i");
        args.push(OsString::from(*source));
    }
    if !audio_inputs.is_empty() {
        push!("-c:a");
        push!("aac");
        push!("-b:a");
        push!("160k");
    }

    if should_use_vaapi(options.encoder, environment.vaapi_available) {
        push!("-vaapi_device");
        args.push(environment.vaapi_device.as_os_str().to_os_string());
        push!("-vf");
        push!("format=nv12,hwupload");
        push!("-c:v");
        push!("h264_vaapi");
        push!("-qp");
        push!("20");
    } else {
        push!("-c:v");
        push!("libx264");
        push!("-preset");
        push!("veryfast");
        push!("-crf");
        push!("20");
        push!("-pix_fmt");
        push!("yuv420p");
    }

    args.push(output.as_os_str().to_os_string());
    args
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn vaapi_encoder_available() -> bool {
    static VAAPI_AVAILABLE: LazyLock<bool> = LazyLock::new(|| {
        if !Path::new("/dev/dri/renderD128").exists() {
            return false;
        }
        command_output("ffmpeg", &["-hide_banner", "-encoders"])
            .is_some_and(|listing| encoders_list_has(&listing, "h264_vaapi"))
    });
    *VAAPI_AVAILABLE
}

/// Default Pulse/PipeWire monitor source for the current sink.
fn default_sink_monitor() -> Option<String> {
    let sink = command_output("pactl", &["get-default-sink"])?;
    let sink = sink.trim();
    if sink.is_empty() {
        None
    } else {
        Some(format!("{sink}.monitor"))
    }
}

fn default_mic_source() -> Option<String> {
    let source = command_output("pactl", &["get-default-source"])?;
    let source = source.trim();
    (!source.is_empty()).then(|| source.to_string())
}

/// Result of the immutable ffmpeg capability probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FfmpegProbeCache {
    pub vaapi_available: bool,
}

/// Returns the process-wide ffmpeg encoder capability probe, running it at
/// most once. Callers on the UI thread should prewarm this on a background
/// worker so the first recording start never blocks on `ffmpeg -encoders`.
#[must_use]
pub fn cached_ffmpeg_probe() -> FfmpegProbeCache {
    FfmpegProbeCache {
        vaapi_available: vaapi_encoder_available(),
    }
}

/// Prewarms the immutable ffmpeg capability cache off the UI thread.
pub fn prewarm_ffmpeg_probe_async() {
    static PREWARMED: AtomicBool = AtomicBool::new(false);
    if PREWARMED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = thread::Builder::new()
        .name("delima-ffmpeg-probe".to_string())
        .spawn(|| {
            let _ = vaapi_encoder_available();
        });
}

/// Do not silently lose a requested track or record the system mix twice
/// when the default input has been changed to a monitor.
fn validate_audio(mode: AudioMode, env: &FfmpegEnvironment) -> Result<(), String> {
    if matches!(mode, AudioMode::System | AudioMode::Both)
        && env.system_audio.as_deref().is_none_or(|s| s.starts_with('@')) {
        return Err("No default output for system audio. Choose an output or change recording audio.".into());
    }
    if matches!(mode, AudioMode::Mic | AudioMode::Both)
        && env.mic_audio.as_deref().is_none_or(|s| s.starts_with('@') || delima_system::audio::is_monitor_source(s)) {
        return Err("Choose a microphone in Audio settings or turn off microphone recording.".into());
    }
    Ok(())
}

fn detect_ffmpeg_environment(options: &RecordingOptions) -> FfmpegEnvironment {
    let wants_hw = matches!(
        options.encoder,
        EncoderPreference::Auto | EncoderPreference::Vaapi
    );
    let vaapi_available = wants_hw && vaapi_encoder_available();
    let (system_audio, mic_audio) = match options.audio {
        AudioMode::None => (None, None),
        AudioMode::System => (default_sink_monitor(), None),
        AudioMode::Mic => (None, default_mic_source()),
        AudioMode::Both => (default_sink_monitor(), default_mic_source()),
    };
    FfmpegEnvironment {
        vaapi_available,
        vaapi_device: PathBuf::from("/dev/dri/renderD128"),
        system_audio,
        mic_audio,
    }
}

fn read_line_timeout(stream: &mut UnixStream, timeout: Duration) -> Result<String, String> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        if Instant::now() >= deadline {
            return Err("Timed out waiting for the capture daemon.".to_string());
        }
        match stream.read(&mut byte) {
            Ok(0) => {
                if bytes.is_empty() {
                    return Err("Capture daemon closed the connection.".to_string());
                }
                break;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                bytes.push(byte[0]);
                if bytes.len() > 8192 {
                    return Err("Capture daemon response is too long.".to_string());
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut => {}
            Err(error) => return Err(format!("Could not read from the capture daemon: {error}")),
        }
    }
    Ok(String::from_utf8_lossy(&bytes)
        .trim_end_matches('\r')
        .to_string())
}

fn read_all_timeout(stream: &mut UnixStream, timeout: Duration) -> Result<String, String> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                bytes.extend_from_slice(&chunk[..count]);
                if bytes.len() > 256 * 1024 {
                    break;
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                if !bytes.is_empty() {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err("Timed out waiting for the capture daemon.".to_string());
                }
            }
            Err(error) => return Err(format!("Could not read from the capture daemon: {error}")),
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn connect_capture() -> Result<UnixStream, String> {
    let path = capture_socket_path();
    UnixStream::connect(&path).map_err(|error| {
        format!(
            "Could not connect to the capture daemon at {}: {error}",
            path.display()
        )
    })
}

/// Queries the capture daemon's output list.
pub fn list_outputs() -> Result<Vec<CaptureOutput>, String> {
    let mut stream = connect_capture()?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    stream
        .write_all(b"LIST\n")
        .map_err(|error| format!("Could not send LIST to the capture daemon: {error}"))?;
    let _ = stream.flush();
    let response = read_all_timeout(&mut stream, Duration::from_secs(3))?;
    parse_output_list(&response)
}

/// Chooses the primary output, falling back to the first advertised output.
#[must_use]
pub fn select_primary_output(outputs: &[CaptureOutput]) -> Option<CaptureOutput> {
    outputs
        .iter()
        .find(|output| output.primary)
        .or_else(|| outputs.first())
        .cloned()
}

/// Chooses the output that best matches a captured frame's dimensions.
#[must_use]
pub fn select_output_for_capture(
    outputs: &[CaptureOutput],
    width: u32,
    height: u32,
) -> Option<CaptureOutput> {
    outputs
        .iter()
        .find(|output| output.primary && output.width == width && output.height == height)
        .or_else(|| {
            outputs
                .iter()
                .find(|output| output.width == width && output.height == height)
        })
        .cloned()
        .or_else(|| select_primary_output(outputs))
}

/// Starts a capture stream and returns the socket, handshake and even dimensions.
fn open_capture_stream(
    options: &RecordingOptions,
) -> Result<(UnixStream, StreamHello, (u32, u32)), String> {
    let options = options.normalized();
    let mut stream = connect_capture()?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let request = stream_request(&options);
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("Could not send STREAM to the capture daemon: {error}"))?;
    let _ = stream.flush();
    let line = read_line_timeout(&mut stream, Duration::from_secs(5))?;
    let hello = parse_stream_hello(&line)?;
    let dims = stream_video_dimensions(hello.width, hello.height)?;
    let _ = stream.set_read_timeout(Some(IDLE_FRAME_RESEND));
    Ok((stream, hello, dims))
}

/// Parses the 12 header bytes following the `CHFR` magic and returns
/// `(header_len, payload_len)`.
///
/// The wire header is 16 bytes total: `CHFR`, `width: u32` LE,
/// `height: u32` LE, and `seq: u32` LE. The caller has already consumed the
/// magic, so the remaining metadata is 12 bytes and `seq` is not pixel data.
pub fn parse_chfr_header(bytes: &[u8], width: u32, height: u32) -> Result<(usize, usize), String> {
    if bytes.len() < 12 {
        return Err("CHFR frame header is truncated.".to_string());
    }
    let header_width = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let header_height = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if header_width != width || header_height != height {
        return Err(format!(
            "CHFR frame is {header_width}x{header_height}, expected {width}x{height}."
        ));
    }
    let payload_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "CHFR frame dimensions overflow.".to_string())?;
    Ok((12, payload_len))
}

/// Crops/pads a source RGBA frame to the even output dimensions.
fn normalize_frame(frame: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let src_stride = src_w as usize * 4;
    let needed = src_stride * src_h as usize;
    if frame.len() < needed || src_w == 0 || src_h == 0 {
        return Vec::new();
    }
    if src_w == dst_w && src_h == dst_h {
        return frame[..needed].to_vec();
    }
    let out_w = dst_w.min(src_w) as usize;
    let out_h = dst_h.min(src_h) as usize;
    let mut out = vec![0_u8; out_w * out_h * 4];
    for row in 0..out_h {
        let src_start = row * src_stride;
        let dst_start = row * out_w * 4;
        out[dst_start..dst_start + out_w * 4]
            .copy_from_slice(&frame[src_start..src_start + out_w * 4]);
    }
    if dst_w > src_w || dst_h > src_h {
        // Keep the requested canvas size; uncovered pixels stay black.
        let dst_stride = dst_w as usize * 4;
        let mut padded = vec![0_u8; dst_stride * dst_h as usize];
        for row in 0..out_h {
            let src_start = row * out_w * 4;
            let dst_start = row * dst_stride;
            padded[dst_start..dst_start + out_w * 4]
                .copy_from_slice(&out[src_start..src_start + out_w * 4]);
        }
        return padded;
    }
    out
}

struct CaptureReader {
    stream: UnixStream,
    buffer: Vec<u8>,
    head: usize,
    eof: bool,
}

impl CaptureReader {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            head: 0,
            eof: false,
        }
    }

    fn available(&self) -> usize {
        self.buffer.len().saturating_sub(self.head)
    }

    fn slice(&self) -> &[u8] {
        &self.buffer[self.head..]
    }

    fn consume(&mut self, count: usize) {
        self.head = (self.head + count).min(self.buffer.len());
        if self.head == self.buffer.len() {
            self.buffer.clear();
            self.head = 0;
        } else if self.head > 64 * 1024 {
            self.buffer.drain(..self.head);
            self.head = 0;
        }
    }

    /// Reads once; `Ok(false)` means timeout, `Ok(true)` data/EOF.
    fn fill_once(&mut self) -> Result<bool, String> {
        let mut chunk = [0_u8; 64 * 1024];
        match self.stream.read(&mut chunk) {
            Ok(0) => {
                self.eof = true;
                Ok(false)
            }
            Ok(count) => {
                self.buffer.extend_from_slice(&chunk[..count]);
                Ok(true)
            }
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                Ok(false)
            }
            Err(error) => Err(format!("Capture stream read failed: {error}")),
        }
    }

    fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

enum WaitOutcome {
    Ready,
    Stopped,
    Eof,
}

fn wait_for_bytes(
    reader: &mut CaptureReader,
    needed: usize,
    stop: &AtomicBool,
    stdin: &mut ChildStdin,
    cached: Option<&[u8]>,
) -> Result<WaitOutcome, String> {
    loop {
        if reader.available() >= needed {
            return Ok(WaitOutcome::Ready);
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(WaitOutcome::Stopped);
        }
        if reader.eof {
            return Ok(WaitOutcome::Eof);
        }
        let filled = reader.fill_once()?;
        if !filled && !reader.eof {
            if let Some(frame) = cached {
                stdin
                    .write_all(frame)
                    .map_err(|error| format!("ffmpeg stdin write failed: {error}"))?;
            }
        }
    }
}

fn read_frame_from_reader(
    reader: &mut CaptureReader,
    width: u32,
    height: u32,
    stop: &AtomicBool,
    stdin: Option<&mut ChildStdin>,
    cached: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, String> {
    let mut stdin = stdin;
    loop {
        // Wait for the `CHFR` magic.
        let outcome = if let Some(stdin) = stdin.as_deref_mut() {
            wait_for_bytes(reader, 4, stop, stdin, cached)?
        } else {
            // No ffmpeg stdin (one-shot screenshot): wait without keepalive.
            wait_for_no_keepalive(reader, 4, stop)?
        };
        match outcome {
            WaitOutcome::Ready => {}
            WaitOutcome::Stopped | WaitOutcome::Eof => return Ok(None),
        }
        if reader.slice()[..4] != *b"CHFR" {
            // Resync to the next magic marker.
            let slice = reader.slice();
            if let Some(position) = slice.windows(4).position(|window| window == b"CHFR") {
                reader.consume(position);
                continue;
            }
            let keep = slice.len().saturating_sub(3);
            reader.consume(keep);
            continue;
        }
        reader.consume(4);

        // Wait for enough header bytes to identify the frame layout.
        let outcome = if let Some(stdin) = stdin.as_deref_mut() {
            wait_for_bytes(reader, 12, stop, stdin, cached)?
        } else {
            wait_for_no_keepalive(reader, 12, stop)?
        };
        match outcome {
            WaitOutcome::Ready => {}
            WaitOutcome::Stopped | WaitOutcome::Eof => return Ok(None),
        }
        let (header_len, payload_len) = parse_chfr_header(reader.slice(), width, height)?;
        let total = header_len
            .checked_add(payload_len)
            .ok_or_else(|| "CHFR frame size overflow.".to_string())?;
        let outcome = if let Some(stdin) = stdin.as_deref_mut() {
            wait_for_bytes(reader, total, stop, stdin, cached)?
        } else {
            wait_for_no_keepalive(reader, total, stop)?
        };
        match outcome {
            WaitOutcome::Ready => {}
            WaitOutcome::Stopped | WaitOutcome::Eof => return Ok(None),
        }
        let frame = reader.slice()[header_len..total].to_vec();
        reader.consume(total);
        return Ok(Some(frame));
    }
}

fn wait_for_no_keepalive(
    reader: &mut CaptureReader,
    needed: usize,
    stop: &AtomicBool,
) -> Result<WaitOutcome, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if reader.available() >= needed {
            return Ok(WaitOutcome::Ready);
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(WaitOutcome::Stopped);
        }
        if reader.eof {
            return Ok(WaitOutcome::Eof);
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for a capture frame.".to_string());
        }
        reader.fill_once()?;
    }
}

fn finalize_ffmpeg(child: &mut Child) -> Result<(), String> {
    let deadline = Instant::now() + FFMPEG_STOP_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(error) => return Err(format!("Could not wait for ffmpeg: {error}")),
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    // Let ffmpeg handle SIGINT and write the moov atom, then fall back to kill.
    let _ = Command::new("kill")
        .arg("-INT")
        .arg(child.id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let grace = Instant::now() + Duration::from_millis(750);
    while Instant::now() < grace {
        if let Ok(Some(_)) = child.try_wait() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

fn capture_worker(
    mut reader: CaptureReader,
    mut stdin: ChildStdin,
    mut child: Child,
    source_w: u32,
    source_h: u32,
    target_w: u32,
    target_h: u32,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut cached: Option<Vec<u8>> = None;
    let mut frames = 0_u64;
    let mut failure: Option<String> = None;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match read_frame_from_reader(
            &mut reader,
            source_w,
            source_h,
            &stop,
            Some(&mut stdin),
            cached.as_deref(),
        ) {
            Ok(Some(frame)) => {
                let normalized = normalize_frame(&frame, source_w, source_h, target_w, target_h);
                let expected = target_w as usize * target_h as usize * 4;
                if normalized.len() != expected {
                    failure = Some("Capture frame has an incomplete payload.".to_string());
                    break;
                }
                if let Err(error) = stdin.write_all(&normalized) {
                    failure = Some(format!("ffmpeg stdin write failed: {error}"));
                    break;
                }
                cached = Some(normalized);
                frames += 1;
            }
            Ok(None) => break,
            Err(error) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                failure = Some(error);
                break;
            }
        }
    }

    drop(stdin);
    reader.shutdown();
    let finalized = finalize_ffmpeg(&mut child);
    if let Some(error) = failure {
        return Err(error);
    }
    if frames == 0 {
        return Err("The capture stream ended before sending a frame.".to_string());
    }
    finalized
}

/// A live recording. Dropping it requests a clean stop.
pub struct RecordingHandle {
    output: PathBuf,
    options: RecordingOptions,
    started: Instant,
    started_unix_ms: u64,
    stop: Arc<AtomicBool>,
    wake: UnixStream,
    worker: Option<JoinHandle<Result<(), String>>>,
    backend: String,
    encoder: String,
}

impl RecordingHandle {
    #[must_use]
    pub fn output(&self) -> &Path {
        &self.output
    }

    #[must_use]
    pub fn options(&self) -> &RecordingOptions {
        &self.options
    }

    #[must_use]
    pub fn started_unix_ms(&self) -> u64 {
        self.started_unix_ms
    }

    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Capture backend selected for this recording (`native-dmabuf` or `chfr`).
    #[must_use]
    pub fn backend(&self) -> &str {
        &self.backend
    }

    /// Video encoder used for this recording (`vaapi`, `h264_vaapi`, or `libx264`).
    #[must_use]
    pub fn encoder(&self) -> &str {
        &self.encoder
    }

    fn finish_inner(&mut self) -> Result<PathBuf, String> {
        if let Some(worker) = self.worker.take() {
            self.stop.store(true, Ordering::SeqCst);
            let _ = self.wake.shutdown(std::net::Shutdown::Both);
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => return Err("The recorder thread panicked.".to_string()),
            }
        }
        let metadata = std::fs::metadata(&self.output).map_err(|error| {
            format!(
                "Recording did not produce {}: {error}",
                self.output.display()
            )
        })?;
        if metadata.len() == 0 {
            return Err("Recording produced an empty file.".to_string());
        }
        Ok(self.output.clone())
    }

    /// Stops and finalizes the recording, returning the playable MP4 path.
    pub fn stop(mut self) -> Result<PathBuf, String> {
        self.finish_inner()
    }
}

impl Drop for RecordingHandle {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.finish_inner();
        }
    }
}

fn unix_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn start_native_recording_with_cancel(
    options: &RecordingOptions,
    environment: &FfmpegEnvironment,
    output: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<RecordingHandle, String> {
    let (ready_tx, ready_rx) =
        std::sync::mpsc::sync_channel::<Result<crate::native_encoder::NativeRecordingInfo, String>>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let worker_options = options.clone();
    let worker_environment = environment.clone();
    let worker_output = output.to_path_buf();
    let (wake, _wake_peer) =
        UnixStream::pair().map_err(|error| format!("Could not create recorder wake pipe: {error}"))?;
    let worker = thread::Builder::new()
        .name("delima-recorder-native".to_string())
        .spawn(move || {
            crate::native_encoder::run_native_recording_worker(
                worker_options,
                worker_environment,
                worker_output,
                worker_stop,
                ready_tx,
            )
        })
        .map_err(|error| format!("Could not start native recorder thread: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            stop.store(true, Ordering::SeqCst);
            return Err(RECORDING_START_CANCELLED.to_string());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            stop.store(true, Ordering::SeqCst);
            let _ = worker.join();
            return Err("Timed out waiting for the native recorder to start.".to_string());
        }
        match ready_rx.recv_timeout(remaining.min(Duration::from_millis(25))) {
            Ok(result) => return match result {
                Ok(_info) => Ok(RecordingHandle {
                    output: output.to_path_buf(),
                    options: options.clone(),
                    started: Instant::now(),
                    started_unix_ms: unix_millis_now(),
                    stop,
                    wake,
                    worker: Some(worker),
                    backend: "native-dmabuf".to_string(),
                    encoder: crate::native_encoder::HARDWARE_ENCODER_NAME.to_string(),
                }),
                Err(error) => {
                    let _ = worker.join();
                    Err(error)
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                return Err("The native recorder exited before startup completed.".to_string());
            }
        }
    }
}

/// Starts a recording according to `options`.
pub fn start_recording(options: RecordingOptions) -> Result<RecordingHandle, String> {
    start_recording_with_cancel(options, None)
}

fn start_recording_with_cancel(
    options: RecordingOptions,
    cancel: Option<&AtomicBool>,
) -> Result<RecordingHandle, String> {
    let options = options.normalized();
    let fps = options.fps;
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(RECORDING_START_CANCELLED.to_string());
    }
    let environment = detect_ffmpeg_environment(&options);
    validate_audio(options.audio, &environment)?;
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(RECORDING_START_CANCELLED.to_string());
    }
    let dir = recordings_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create {}: {error}", dir.display()))?;
    let output = dir.join(recording_filename_now());
    let selection = crate::recorder_transport::select_recording_backend(&options, &environment);
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(RECORDING_START_CANCELLED.to_string());
    }
    let mut fallback_reason = selection.fallback_reason.clone();
    if matches!(
        selection.kind,
        crate::recorder_transport::CaptureBackendKind::NativeDmabuf
    ) {
        match start_native_recording_with_cancel(&options, &environment, &output, cancel) {
            Ok(handle) => {
                eprintln!(
                    "delima-recorder: backend={} encoder={}",
                    handle.backend(),
                    handle.encoder()
                );
                return Ok(handle);
            }
            Err(error) => {
                let _ = std::fs::remove_file(&output);
                fallback_reason = Some(format!("native startup failed: {error}"));
            }
        }
    }
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(RECORDING_START_CANCELLED.to_string());
    }
    let (stream, hello, (target_w, target_h)) = open_capture_stream(&options)?;
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(RECORDING_START_CANCELLED.to_string());
    }
    let stream_fps = normalize_fps(if hello.fps > 0 { hello.fps } else { fps });
    let args = build_ffmpeg_args(
        target_w,
        target_h,
        stream_fps,
        &options,
        &output,
        &environment,
    );
    let mut command = Command::new("ffmpeg");
    command
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::layer_preload::sanitize_std_command(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("Could not start ffmpeg: {error}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "ffmpeg did not expose an input pipe.".to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let wake = stream
        .try_clone()
        .map_err(|error| format!("Could not clone the capture stream: {error}"))?;
    let worker_stop = stop.clone();
    let worker_w = hello.width;
    let worker_h = hello.height;
    let worker = thread::Builder::new()
        .name("delima-recorder".to_string())
        .spawn(move || {
            let reader = CaptureReader::new(stream);
            capture_worker(
                reader,
                stdin,
                child,
                worker_w,
                worker_h,
                target_w,
                target_h,
                worker_stop,
            )
        })
        .map_err(|error| format!("Could not start recorder thread: {error}"))?;
    let encoder = if should_use_vaapi(options.encoder, environment.vaapi_available) {
        "h264_vaapi"
    } else {
        "libx264"
    };
    match fallback_reason {
        Some(reason) => eprintln!(
            "delima-recorder: backend=chfr encoder={encoder} ({reason})"
        ),
        None => eprintln!("delima-recorder: backend=chfr encoder={encoder}"),
    }
    Ok(RecordingHandle {
        output,
        options,
        started: Instant::now(),
        started_unix_ms: unix_millis_now(),
        stop,
        wake,
        worker: Some(worker),
        backend: "chfr".to_string(),
        encoder: encoder.to_string(),
    })
}

/// One captured RGBA frame used by standalone screenshots.
#[derive(Clone, Debug)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Grabs a single frame from the capture daemon for a screenshot.
pub fn capture_single_frame(output: &str, include_cursor: bool) -> Result<RawFrame, String> {
    let options = RecordingOptions {
        target: RecordTarget::Full(output.to_string()),
        fps: 30,
        include_cursor,
        audio: AudioMode::None,
        encoder: EncoderPreference::Software,
    }
    .normalized();
    let (stream, hello, _) = open_capture_stream(&options)?;
    let mut reader = CaptureReader::new(stream);
    let stop = AtomicBool::new(false);
    let mut stdin_placeholder: Option<&mut ChildStdin> = None;
    let frame = read_frame_from_reader(
        &mut reader,
        hello.width,
        hello.height,
        &stop,
        stdin_placeholder.as_deref_mut(),
        None,
    )?
    .ok_or_else(|| "Capture stream closed before sending a frame.".to_string())?;
    reader.shutdown();
    let expected = hello.width as usize * hello.height as usize * 4;
    if frame.len() < expected {
        return Err(format!(
            "Capture frame is truncated ({} of {expected} bytes).",
            frame.len()
        ));
    }
    Ok(RawFrame {
        width: hello.width,
        height: hello.height,
        pixels: frame[..expected].to_vec(),
    })
}

/// Persisted defaults shared between the shell and `delima-capture`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordingPreferences {
    pub fps: u32,
    pub include_cursor: bool,
    pub audio: AudioMode,
    pub encoder: EncoderPreference,
}

impl Default for RecordingPreferences {
    fn default() -> Self {
        Self {
            fps: 60,
            include_cursor: true,
            audio: AudioMode::System,
            encoder: EncoderPreference::Auto,
        }
    }
}

fn config_home() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config");
    }
    PathBuf::from(".config")
}

/// Path to the last-used `delima-capture` preferences file.
#[must_use]
pub fn preferences_path() -> PathBuf {
    config_home().join("delima-capture.conf")
}

/// Parses the simple `key=value` preferences file.
#[must_use]
pub fn parse_preferences(text: &str) -> RecordingPreferences {
    let mut prefs = RecordingPreferences::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "fps" => {
                if let Ok(fps) = value.parse::<u32>() {
                    prefs.fps = normalize_fps(fps);
                }
            }
            "cursor" => prefs.include_cursor = parse_bool(value).unwrap_or(prefs.include_cursor),
            "audio" => {
                if let Some(mode) = AudioMode::parse(value) {
                    prefs.audio = mode;
                }
            }
            "encoder" => {
                if let Some(encoder) = EncoderPreference::parse(value) {
                    prefs.encoder = encoder;
                }
            }
            _ => {}
        }
    }
    prefs
}

/// Serializes preferences as `key=value` lines.
#[must_use]
pub fn format_preferences(prefs: &RecordingPreferences) -> String {
    format!(
        "fps={}\ncursor={}\naudio={}\nencoder={}\n",
        normalize_fps(prefs.fps),
        if prefs.include_cursor { 1 } else { 0 },
        prefs.audio.as_key(),
        prefs.encoder.as_key(),
    )
}

/// Loads last-used capture defaults, falling back to sensible defaults.
#[must_use]
pub fn load_preferences() -> RecordingPreferences {
    std::fs::read_to_string(preferences_path())
        .map(|text| parse_preferences(&text))
        .unwrap_or_default()
}

/// Persists last-used capture defaults.
pub fn save_preferences(prefs: &RecordingPreferences) {
    let path = preferences_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, format_preferences(prefs));
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Snapshot of shared recorder state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecorderSnapshot {
    pub recording: bool,
    pub stopping: bool,
    pub starting: bool,
    pub elapsed_secs: u64,
    pub started_unix_ms: Option<u64>,
    pub output: Option<PathBuf>,
    pub last: Option<PathBuf>,
    pub last_error: Option<String>,
    /// Active capture backend (`native-dmabuf` or `chfr`).
    pub backend: Option<String>,
    /// Active video encoder (`vaapi`, `h264_vaapi`, or `libx264`).
    pub encoder: Option<String>,
}

struct ActiveEntry {
    handle: Option<RecordingHandle>,
    output: PathBuf,
    started: Instant,
    started_unix_ms: u64,
    backend: String,
    encoder: String,
}

struct StartingEntry {
    token: u64,
    cancel: Arc<AtomicBool>,
}

struct HostInner {
    active: Option<ActiveEntry>,
    starting: Option<StartingEntry>,
    last: Option<PathBuf>,
    last_error: Option<String>,
}

static NEXT_START_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Shared recorder owner used by the shell and the control-socket listener.
#[derive(Clone)]
pub struct RecorderHost {
    inner: Arc<Mutex<HostInner>>,
    state_path: PathBuf,
}

impl RecorderHost {
    /// Loads the last saved path from the state file (if any).
    #[must_use]
    pub fn new() -> Self {
        let state_path = recorder_state_path();
        let last = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|text| parse_state_file(&text).last);
        Self {
            inner: Arc::new(Mutex::new(HostInner {
                active: None,
                starting: None,
                last,
                last_error: None,
            })),
            state_path,
        }
    }

    /// Creates a host with an explicit state path, for tests and embedders.
    #[must_use]
    pub fn with_state_path(state_path: PathBuf) -> Self {
        let last = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|text| parse_state_file(&text).last);
        Self {
            inner: Arc::new(Mutex::new(HostInner {
                active: None,
                starting: None,
                last,
                last_error: None,
            })),
            state_path,
        }
    }

    /// Current status snapshot.
    #[must_use]
    pub fn snapshot(&self) -> RecorderSnapshot {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshot_locked(&inner)
    }

    fn write_state_locked(&self, inner: &HostInner) {
        let snapshot = snapshot_locked(inner);
        let text = format_state_file(&snapshot);
        let _ = atomic_write(&self.state_path, &text);
    }

    /// Writes the current state without changing it (cleans stale state on start).
    pub fn clean_state(&self) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.write_state_locked(&inner);
    }

    /// Starts recording; fails if a recording, start, or stop is already in
    /// progress. Blocking callers should prefer [`Self::start_async`].
    pub fn start(&self, options: RecordingOptions) -> Result<PathBuf, String> {
        let token = NEXT_START_TOKEN.fetch_add(1, Ordering::AcqRel);
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.active.is_some() || inner.starting.is_some() {
                return Err("A recording is already in progress.".to_string());
            }
            inner.starting = Some(StartingEntry {
                token,
                cancel: cancel.clone(),
            });
            self.write_state_locked(&inner);
        }
        let result = start_recording_with_cancel(options, Some(&cancel));
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let still_starting = inner
            .starting
            .as_ref()
            .is_some_and(|starting| starting.token == token);
        if !still_starting || cancel.load(Ordering::Acquire) {
            drop(inner);
            if let Ok(handle) = result {
                let _ = handle.stop();
            }
            return Err(RECORDING_START_CANCELLED.to_string());
        }
        inner.starting = None;
        match result {
            Ok(handle) => {
                let output = handle.output().to_path_buf();
                let backend = handle.backend().to_string();
                let encoder = handle.encoder().to_string();
                let started_unix_ms = handle.started_unix_ms();
                inner.last_error = None;
                inner.active = Some(ActiveEntry {
                    output: output.clone(),
                    started: Instant::now(),
                    started_unix_ms,
                    backend,
                    encoder,
                    handle: Some(handle),
                });
                self.write_state_locked(&inner);
                Ok(output)
            }
            Err(error) => {
                inner.last_error = Some(error.clone());
                self.write_state_locked(&inner);
                Err(error)
            }
        }
    }

    /// Starts recording on a background thread. Returns immediately with the
    /// start token; progress is observable through [`Self::snapshot`].
    pub fn start_async<F>(
        &self,
        options: RecordingOptions,
        on_result: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(Result<PathBuf, String>) + Send + 'static,
    {
        let token = NEXT_START_TOKEN.fetch_add(1, Ordering::AcqRel);
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.active.is_some() || inner.starting.is_some() {
                return Err("A recording is already in progress.".to_string());
            }
            inner.starting = Some(StartingEntry {
                token,
                cancel: cancel.clone(),
            });
            inner.last_error = None;
            self.write_state_locked(&inner);
        }
        let host = self.clone();
        let thread_cancel = cancel.clone();
        let spawned = thread::Builder::new()
            .name("delima-recorder-start".to_string())
            .spawn(move || {
                let result = start_recording_with_cancel(options, Some(&thread_cancel));
                let final_result = host.finish_start(token, result);
                on_result(final_result);
            });
        if let Err(error) = spawned {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.starting.as_ref().is_some_and(|starting| starting.token == token) {
                inner.starting = None;
                let message = format!("Could not start recorder thread: {error}");
                inner.last_error = Some(message.clone());
                self.write_state_locked(&inner);
                return Err(message);
            }
            return Err(RECORDING_START_CANCELLED.to_string());
        }
        Ok(token)
    }

    fn finish_start(
        &self,
        token: u64,
        result: Result<RecordingHandle, String>,
    ) -> Result<PathBuf, String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let still_starting = inner
            .starting
            .as_ref()
            .is_some_and(|starting| starting.token == token);
        if !still_starting {
            drop(inner);
            if let Ok(handle) = result {
                let _ = handle.stop();
            }
            return Err(RECORDING_START_CANCELLED.to_string());
        }
        inner.starting = None;
        match result {
            Ok(handle) => {
                let output = handle.output().to_path_buf();
                let backend = handle.backend().to_string();
                let encoder = handle.encoder().to_string();
                let started_unix_ms = handle.started_unix_ms();
                inner.last_error = None;
                inner.active = Some(ActiveEntry {
                    output: output.clone(),
                    started: Instant::now(),
                    started_unix_ms,
                    backend,
                    encoder,
                    handle: Some(handle),
                });
                self.write_state_locked(&inner);
                Ok(output)
            }
            Err(error) => {
                inner.last_error = Some(error.clone());
                self.write_state_locked(&inner);
                Err(error)
            }
        }
    }

    /// Requests cancellation of an in-flight start. Returns `true` when a
    /// start was pending and is now being cancelled.
    pub fn cancel_start(&self) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(starting) = inner.starting.take() else {
            return false;
        };
        starting.cancel.store(true, Ordering::Release);
        inner.last_error = Some(RECORDING_START_CANCELLED.to_string());
        self.write_state_locked(&inner);
        true
    }

    /// The last saved recording path, if any.
    #[must_use]
    pub fn last(&self) -> Option<PathBuf> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last
            .clone()
    }

    /// Requests a stop and returns once `ffmpeg` has finalized the file.
    pub fn stop(&self) -> Result<PathBuf, String> {
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(starting) = inner.starting.take() {
                starting.cancel.store(true, Ordering::Release);
                inner.last_error = Some(RECORDING_START_CANCELLED.to_string());
                self.write_state_locked(&inner);
                return Err(RECORDING_START_CANCELLED.to_string());
            }
        }
        let handle = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(active) = inner.active.as_mut() else {
                return Err("Not recording.".to_string());
            };
            let Some(handle) = active.handle.take() else {
                return Err("The recording is already stopping.".to_string());
            };
            self.write_state_locked(&inner);
            handle
        };
        let result = handle.stop();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.active = None;
        match result {
            Ok(path) => {
                inner.last = Some(path.clone());
                inner.last_error = None;
                self.write_state_locked(&inner);
                Ok(path)
            }
            Err(error) => {
                inner.last_error = Some(error.clone());
                self.write_state_locked(&inner);
                Err(error)
            }
        }
    }

    /// Stops on a background thread so the GTK main loop never blocks.
    ///
    /// Returns `false` when there is no active handle or in-flight start to
    /// stop.
    pub fn stop_async(&self) -> bool {
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(starting) = inner.starting.take() {
                starting.cancel.store(true, Ordering::Release);
                inner.last_error = Some(RECORDING_START_CANCELLED.to_string());
                self.write_state_locked(&inner);
                return true;
            }
        }
        let handle = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(active) = inner.active.as_mut() else {
                return false;
            };
            let Some(handle) = active.handle.take() else {
                return false;
            };
            self.write_state_locked(&inner);
            handle
        };
        let host = self.clone();
        let handle_slot = Arc::new(Mutex::new(Some(handle)));
        let thread_handle = handle_slot.clone();
        let spawned = thread::Builder::new()
            .name("delima-recorder-stop".to_string())
            .spawn(move || {
                let handle = thread_handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(handle) = handle {
                    finish_stop(&host, handle);
                }
            });
        if spawned.is_err() {
            // If the helper thread could not start, finalize on this thread so
            // the recording still ends cleanly instead of staying "stopping".
            let handle = handle_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(handle) = handle {
                finish_stop(&self.clone(), handle);
            }
        }
        true
    }
}

impl Default for RecorderHost {
    fn default() -> Self {
        Self::new()
    }
}

fn snapshot_locked(inner: &HostInner) -> RecorderSnapshot {
    if inner.starting.is_some() {
        return RecorderSnapshot {
            recording: false,
            stopping: false,
            starting: true,
            elapsed_secs: 0,
            started_unix_ms: None,
            output: None,
            last: inner.last.clone(),
            last_error: inner.last_error.clone(),
            backend: None,
            encoder: None,
        };
    }
    match &inner.active {
        Some(active) => RecorderSnapshot {
            recording: active.handle.is_some(),
            stopping: active.handle.is_none(),
            starting: false,
            elapsed_secs: active.started.elapsed().as_secs(),
            started_unix_ms: Some(active.started_unix_ms),
            output: Some(active.output.clone()),
            last: inner.last.clone(),
            last_error: inner.last_error.clone(),
            backend: Some(active.backend.clone()),
            encoder: Some(active.encoder.clone()),
        },
        None => RecorderSnapshot {
            recording: false,
            stopping: false,
            starting: false,
            elapsed_secs: 0,
            started_unix_ms: None,
            output: None,
            last: inner.last.clone(),
            last_error: inner.last_error.clone(),
            backend: None,
            encoder: None,
        },
    }
}

/// Persisted fields stored in the state file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PersistedState {
    pub state: String,
    pub elapsed_secs: u64,
    pub started_unix_ms: Option<u64>,
    pub output: Option<PathBuf>,
    pub last: Option<PathBuf>,
    pub backend: Option<String>,
    pub encoder: Option<String>,
}

/// Serializes the human-readable atomic state file.
#[must_use]
pub fn format_state_file(snapshot: &RecorderSnapshot) -> String {
    let state = if snapshot.recording {
        "recording"
    } else if snapshot.stopping {
        "stopping"
    } else if snapshot.starting {
        "starting"
    } else {
        "idle"
    };
    let mut out = format!("state={state}\n");
    if snapshot.elapsed_secs > 0 {
        out.push_str(&format!("elapsed={}\n", snapshot.elapsed_secs));
    }
    if let Some(started) = snapshot.started_unix_ms {
        out.push_str(&format!("started_ms={started}\n"));
    }
    if let Some(output) = &snapshot.output {
        out.push_str(&format!("output={}\n", output.display()));
    }
    if let Some(last) = &snapshot.last {
        out.push_str(&format!("last={}\n", last.display()));
    }
    if let Some(backend) = &snapshot.backend {
        out.push_str(&format!("backend={backend}\n"));
    }
    if let Some(encoder) = &snapshot.encoder {
        out.push_str(&format!("encoder={encoder}\n"));
    }
    out
}

/// Parses the state file.
#[must_use]
pub fn parse_state_file(text: &str) -> PersistedState {
    let mut state = PersistedState {
        state: "idle".to_string(),
        ..PersistedState::default()
    };
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "state" => state.state = value.to_string(),
            "elapsed" => state.elapsed_secs = value.parse().unwrap_or(0),
            "started_ms" => state.started_unix_ms = value.parse().ok(),
            "output" if !value.is_empty() => state.output = Some(PathBuf::from(value)),
            "last" if !value.is_empty() => state.last = Some(PathBuf::from(value)),
            "backend" if !value.is_empty() => state.backend = Some(value.to_string()),
            "encoder" if !value.is_empty() => state.encoder = Some(value.to_string()),
            _ => {}
        }
    }
    state
}

fn atomic_write(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&temp, contents)?;
    std::fs::rename(&temp, path)
}

/// Formats the `STATUS` socket response.
#[must_use]
pub fn format_status_response(snapshot: &RecorderSnapshot) -> String {
    let state = if snapshot.recording {
        "recording"
    } else if snapshot.stopping {
        "stopping"
    } else if snapshot.starting {
        "starting"
    } else {
        "idle"
    };
    let mut out = format!("OK\nstate={state}\nelapsed={}\n", snapshot.elapsed_secs);
    if let Some(started) = snapshot.started_unix_ms {
        out.push_str(&format!("started_ms={started}\n"));
    }
    if let Some(output) = &snapshot.output {
        out.push_str(&format!("output={}\n", output.display()));
    }
    if let Some(last) = &snapshot.last {
        out.push_str(&format!("last={}\n", last.display()));
    }
    if let Some(backend) = &snapshot.backend {
        out.push_str(&format!("backend={backend}\n"));
    }
    if let Some(encoder) = &snapshot.encoder {
        out.push_str(&format!("encoder={encoder}\n"));
    }
    out
}

/// Parses the `STATUS` socket response.
pub fn parse_status_response(response: &str) -> Result<RecorderSnapshot, String> {
    let mut lines = response.lines();
    let first = lines.next().unwrap_or("").trim();
    if let Some(message) = first.strip_prefix("ERR") {
        return Err(message.trim().to_string());
    }
    if !first.eq_ignore_ascii_case("OK") {
        return Err(format!("Unexpected recorder status response: {first}"));
    }
    let mut snapshot = RecorderSnapshot::default();
    for line in lines {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "state" => match value {
                "recording" => snapshot.recording = true,
                "stopping" => snapshot.stopping = true,
                "starting" => snapshot.starting = true,
                _ => {}
            },
            "elapsed" => snapshot.elapsed_secs = value.parse().unwrap_or(0),
            "started_ms" => snapshot.started_unix_ms = value.parse().ok(),
            "output" if !value.is_empty() => snapshot.output = Some(PathBuf::from(value)),
            "last" if !value.is_empty() => snapshot.last = Some(PathBuf::from(value)),
            "backend" if !value.is_empty() => snapshot.backend = Some(value.to_string()),
            "encoder" if !value.is_empty() => snapshot.encoder = Some(value.to_string()),
            _ => {}
        }
    }
    Ok(snapshot)
}

/// Parses the `OK [path]` / `ERR message` response to a control command.
pub fn parse_command_response(response: &str) -> Result<Option<String>, String> {
    let line = response.lines().next().unwrap_or("").trim();
    if let Some(message) = line.strip_prefix("ERR") {
        return Err(message.trim().to_string());
    }
    if let Some(rest) = line.strip_prefix("OK") {
        let rest = rest.trim();
        return Ok((!rest.is_empty()).then(|| rest.to_string()));
    }
    Err(format!("Unexpected recorder response: {line}"))
}

/// Encodes `START <key=value...>` arguments.
#[must_use]
pub fn encode_start_command(options: &RecordingOptions) -> String {
    let options = options.normalized();
    let mut parts = vec![format!("output={}", options.target.output())];
    if let Some((x, y, width, height)) = options.target.region() {
        parts.push(format!("region={x},{y},{width},{height}"));
    }
    parts.push(format!("fps={}", options.fps));
    parts.push(format!(
        "cursor={}",
        if options.include_cursor { 1 } else { 0 }
    ));
    parts.push(format!("audio={}", options.audio.as_key()));
    parts.push(format!("encoder={}", options.encoder.as_key()));
    format!("START {}", parts.join(" "))
}

fn parse_region_token(value: &str) -> Option<(i32, i32, u32, u32)> {
    if value.eq_ignore_ascii_case("full") || value.is_empty() {
        return None;
    }
    let parts: Vec<&str> = value.split(',').collect();
    if parts.len() != 4 {
        return None;
    }
    let x = parts[0].parse::<i32>().ok()?;
    let y = parts[1].parse::<i32>().ok()?;
    let width = parts[2].parse::<u32>().ok()?;
    let height = parts[3].parse::<u32>().ok()?;
    let (width, height) = even_dimensions(width, height);
    Some((x.max(0), y.max(0), width, height))
}

/// Parses the arguments after `START ` (or `TOGGLE `) into options.
pub fn parse_start_command(arguments: &str) -> Result<RecordingOptions, String> {
    let mut output: Option<String> = None;
    let mut region: Option<(i32, i32, u32, u32)> = None;
    let mut fps = 60;
    let mut include_cursor = true;
    let mut audio = AudioMode::default();
    let mut encoder = EncoderPreference::default();

    for token in arguments.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "output" | "target" | "display" => {
                if !value.is_empty() && !value.eq_ignore_ascii_case("full") {
                    output = Some(value.to_string());
                }
            }
            "region" => {
                if !value.eq_ignore_ascii_case("full") && !value.is_empty() {
                    region = parse_region_token(value);
                }
            }
            "fps" => {
                if let Ok(parsed) = value.parse::<u32>() {
                    fps = normalize_fps(parsed);
                }
            }
            "cursor" => {
                include_cursor = parse_bool(value).unwrap_or(include_cursor);
            }
            "audio" => {
                audio = AudioMode::parse(value)
                    .ok_or_else(|| format!("Invalid audio mode: {value}"))?;
            }
            "encoder" => {
                encoder = EncoderPreference::parse(value)
                    .ok_or_else(|| format!("Invalid encoder preference: {value}"))?;
            }
            _ => {}
        }
    }

    let output = output.ok_or_else(|| "Missing output= in START request.".to_string())?;
    let target = match region {
        Some((x, y, width, height)) => RecordTarget::Region {
            output,
            x,
            y,
            width,
            height,
        },
        None => RecordTarget::Full(output),
    };
    Ok(RecordingOptions {
        target,
        fps,
        include_cursor,
        audio,
        encoder,
    }
    .normalized())
}

/// Builds the shell's quick-start options from the primary output and
/// last-used `delima-capture` defaults.
pub fn quick_recording_options() -> Result<RecordingOptions, String> {
    let outputs = list_outputs()?;
    let output = select_primary_output(&outputs)
        .ok_or_else(|| "The capture daemon reported no outputs.".to_string())?;
    let prefs = load_preferences();
    Ok(RecordingOptions {
        target: RecordTarget::Full(output.name),
        fps: 60,
        include_cursor: true,
        audio: prefs.audio,
        encoder: prefs.encoder,
    })
}

fn warn_recorder_ipc(message: &str) {
    eprintln!("delima-recorder: {message}");
}

fn handle_recorder_command(host: &RecorderHost, line: &str) -> String {
    let line = line.trim();
    let (command, arguments) = match line.split_once(' ') {
        Some((command, rest)) => (command.to_ascii_uppercase(), rest.trim()),
        None => (line.to_ascii_uppercase(), ""),
    };
    match command.as_str() {
        "STATUS" => format_status_response(&host.snapshot()),
        "LAST" => match host.last() {
            Some(path) => format!("OK {}\n", path.display()),
            None => "OK\n".to_string(),
        },
        "STOP" => match host.stop() {
            Ok(path) => format!("OK {}\n", path.display()),
            Err(error) => format!("ERR {error}\n"),
        },
        "CANCEL" => {
            if host.cancel_start() {
                format!("OK\n")
            } else {
                format!("ERR {}\n", "No recording start is pending.")
            }
        }
        "START" => match parse_start_command(arguments) {
            Ok(options) => match host.start(options) {
                Ok(path) => format!("OK {}\n", path.display()),
                Err(error) => format!("ERR {error}\n"),
            },
            Err(error) => format!("ERR {error}\n"),
        },
        "TOGGLE" => {
            let snapshot = host.snapshot();
            if snapshot.recording {
                match host.stop() {
                    Ok(path) => format!("OK {}\n", path.display()),
                    Err(error) => format!("ERR {error}\n"),
                }
            } else if snapshot.starting {
                if host.cancel_start() {
                    format!("ERR {RECORDING_START_CANCELLED}\n")
                } else {
                    format!("ERR {}\n", "The recording is already stopping.")
                }
            } else if snapshot.stopping {
                format!("ERR {}\n", "The recording is already stopping.")
            } else {
                let options = if arguments.is_empty() {
                    quick_recording_options()
                } else {
                    parse_start_command(arguments)
                };
                match options.and_then(|options| host.start(options)) {
                    Ok(path) => format!("OK {}\n", path.display()),
                    Err(error) => format!("ERR {error}\n"),
                }
            }
        }
        _ => format!("ERR Unknown recorder command: {command}\n"),
    }
}

fn finish_stop(host: &RecorderHost, handle: RecordingHandle) {
    let result = handle.stop();
    let mut inner = host
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    inner.active = None;
    match result {
        Ok(path) => {
            inner.last = Some(path);
            inner.last_error = None;
        }
        Err(error) => inner.last_error = Some(error),
    }
    host.write_state_locked(&inner);
}

/// Whether the shell's recorder control socket currently accepts connections.
#[must_use]
pub fn recorder_service_reachable() -> bool {
    UnixStream::connect(recorder_socket_path()).is_ok()
}

/// Sends one command to `delima-recorder.sock` and returns the response.
pub fn send_recorder_command(command: &str) -> Result<String, String> {
    let path = recorder_socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|error| {
        format!(
            "The DELIMA recorder service is unavailable at {}: {error}",
            path.display()
        )
    })?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
    stream
        .write_all(format!("{command}\n").as_bytes())
        .map_err(|error| format!("Could not send {command} to the recorder: {error}"))?;
    let _ = stream.flush();
    read_all_timeout(&mut stream, Duration::from_secs(8))
}

/// Queries the shell's live recorder status over the control socket.
pub fn remote_status() -> Result<RecorderSnapshot, String> {
    let response = send_recorder_command("STATUS")?;
    parse_status_response(&response)
}

/// Starts a recording through the shell's control socket.
pub fn remote_start(options: &RecordingOptions) -> Result<PathBuf, String> {
    let response = send_recorder_command(&encode_start_command(options))?;
    let path = parse_command_response(&response)?
        .ok_or_else(|| "The recorder did not report an output path.".to_string())?;
    Ok(PathBuf::from(path))
}

/// Stops the active recording through the shell's control socket.
pub fn remote_stop() -> Result<PathBuf, String> {
    let response = send_recorder_command("STOP")?;
    let path = parse_command_response(&response)?
        .ok_or_else(|| "The recorder did not report a saved path.".to_string())?;
    Ok(PathBuf::from(path))
}

/// Toggles recording through the shell's control socket.
pub fn remote_toggle(options: &RecordingOptions) -> Result<PathBuf, String> {
    let response =
        send_recorder_command(&encode_start_command(options).replacen("START", "TOGGLE", 1))?;
    let path = parse_command_response(&response)?
        .ok_or_else(|| "The recorder did not report a saved path.".to_string())?;
    Ok(PathBuf::from(path))
}

/// Queries the last saved path through the shell's control socket.
pub fn remote_last() -> Result<Option<PathBuf>, String> {
    let response = send_recorder_command("LAST")?;
    Ok(parse_command_response(&response)?.map(PathBuf::from))
}

/// Live listener for `delima-recorder.sock`.
pub struct RecorderListener {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    path: PathBuf,
}

impl Drop for RecorderListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Starts the `delima-recorder.sock` listener in a background thread.
pub fn start_listener(host: RecorderHost) -> Result<RecorderListener, String> {
    let path = recorder_socket_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "Could not create recorder runtime dir {}: {error}",
                parent.display()
            )
        })?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("Could not bind {}: {error}", path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("Could not configure recorder socket: {error}"))?;
    host.clean_state();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let thread_path = path.clone();
    let join = thread::Builder::new()
        .name("delima-recorder-ipc".to_string())
        .spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let host = host.clone();
                        let spawned = thread::Builder::new()
                            .name("delima-recorder-client".to_string())
                            .spawn(move || {
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(8)));
                                let line = read_line_timeout(&mut stream, Duration::from_secs(2))
                                    .unwrap_or_default();
                                let response = handle_recorder_command(&host, &line);
                                let _ = stream.write_all(response.as_bytes());
                                let _ = stream.flush();
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                            });
                        if let Err(error) = spawned {
                            warn_recorder_ipc(&format!(
                                "Could not spawn recorder client thread: {error}"
                            ));
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(50)),
                }
            }
            let _ = std::fs::remove_file(&thread_path);
        })
        .map_err(|error| format!("Could not start recorder IPC thread: {error}"))?;
    Ok(RecorderListener {
        stop,
        join: Some(join),
        path,
    })
}

/// Locates `delima-capture` next to the current executable or in `PATH`.
#[must_use]
pub fn locate_capture_binary(
    explicit: Option<&OsStr>,
    exe_dir: Option<&Path>,
    path: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit {
        let candidate = PathBuf::from(explicit);
        return candidate.is_file().then_some(candidate);
    }
    if let Some(dir) = exe_dir {
        let candidate = dir.join("delima-capture");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    path.and_then(|paths| {
        std::env::split_paths(paths)
            .map(|dir| dir.join("delima-capture"))
            .find(|candidate| candidate.is_file())
    })
}

/// Launches the standalone `delima-capture` app.
pub fn launch_capture_app() -> Result<(), String> {
    let explicit = std::env::var_os("DELIMA_CAPTURE");
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path = std::env::var_os("PATH");
    let binary = locate_capture_binary(explicit.as_deref(), exe_dir.as_deref(), path.as_deref())
        .ok_or_else(|| {
            "delima-capture was not found next to delima-shell or in PATH.".to_string()
        })?;
    let mut command = Command::new(binary);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::layer_preload::sanitize_std_command(&mut command);
    command
        .spawn()
        .map(drop)
        .map_err(|error| format!("Could not start delima-capture: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn options_default() -> RecordingOptions {
        RecordingOptions {
            target: RecordTarget::Full("DP-1".to_string()),
            fps: 60,
            include_cursor: true,
            audio: AudioMode::None,
            encoder: EncoderPreference::Software,
        }
    }

    #[test]
    fn even_dimensions_clamp_odd_and_small_values() {
        assert_eq!(even_dimensions(1920, 1080), (1920, 1080));
        assert_eq!(even_dimensions(1919, 1079), (1918, 1078));
        assert_eq!(even_dimensions(1, 15), (16, 16));
        assert_eq!(even_dimensions(0, 0), (16, 16));
        assert_eq!(clamp_even_dimensions(17, 19), (16, 18));
        assert_eq!(stream_video_dimensions(17, 19), Ok((16, 18)));
        assert!(stream_video_dimensions(10, 20).is_err());
    }

    #[test]
    fn recording_options_normalize_region_and_fps() {
        let options = RecordingOptions {
            target: RecordTarget::Region {
                output: "DP-1".to_string(),
                x: -4,
                y: 3,
                width: 641,
                height: 481,
            },
            fps: 75,
            include_cursor: false,
            audio: AudioMode::Both,
            encoder: EncoderPreference::Vaapi,
        }
        .normalized();
        assert_eq!(options.fps, 60);
        assert_eq!(options.target.region(), Some((0, 3, 640, 480)));
        assert_eq!(normalize_fps(24), 30);
        assert_eq!(normalize_fps(30), 30);
        assert_eq!(normalize_fps(60), 60);
    }

    #[test]
    fn output_list_parsing_accepts_common_shapes() {
        let response = "OK\n\
OUTPUT DP-1 1920x1080 primary\n\
output HDMI-A-1 2560 1440\n\
eDP-1 width=1280 height=720\n";
        let outputs = parse_output_list(response).unwrap();
        assert_eq!(outputs.len(), 3);
        assert_eq!(outputs[0].name, "DP-1");
        assert_eq!((outputs[0].width, outputs[0].height), (1920, 1080));
        assert!(outputs[0].primary);
        assert_eq!(outputs[1].name, "HDMI-A-1");
        assert_eq!((outputs[1].width, outputs[1].height), (2560, 1440));
        assert_eq!(outputs[2].name, "eDP-1");
        assert_eq!((outputs[2].width, outputs[2].height), (1280, 720));
        assert_eq!(select_primary_output(&outputs).unwrap().name, "DP-1");
    }

    #[test]
    fn output_list_reports_daemon_errors() {
        assert_eq!(
            parse_output_list("ERR no outputs\n").unwrap_err(),
            "no outputs"
        );
        assert!(parse_output_list("OK\n").unwrap().is_empty());
    }

    #[test]
    fn stream_hello_parsing_checks_format_and_dimensions() {
        let hello = parse_stream_hello("OK 1920 1080 rgba8 60\n").unwrap();
        assert_eq!(hello.width, 1920);
        assert_eq!(hello.height, 1080);
        assert_eq!(hello.fps, 60);
        assert_eq!(hello.format, "rgba8");
        assert!(parse_stream_hello("OK 1920 1080 bgra8 60").is_err());
        assert!(parse_stream_hello("OK 0 1080 rgba8 60").is_err());
        assert!(parse_stream_hello("ERR busy").is_err());
    }

    #[test]
    fn stream_request_formats_full_and_region_targets() {
        let full = options_default();
        assert_eq!(
            stream_request(&full),
            "STREAM output=DP-1 region=full cursor=1 fps=60\n"
        );
        let region = RecordingOptions {
            target: RecordTarget::Region {
                output: "DP-1".to_string(),
                x: 10,
                y: 20,
                width: 641,
                height: 361,
            },
            fps: 30,
            include_cursor: false,
            audio: AudioMode::None,
            encoder: EncoderPreference::Auto,
        };
        assert_eq!(
            stream_request(&region),
            "STREAM output=DP-1 region=10,20,640,360 cursor=0 fps=30\n"
        );
    }

    #[test]
    fn legacy_fallback_keeps_the_existing_rawvideo_ffmpeg_pipeline() {
        let options = options_default();
        let selection = crate::recorder_transport::select_recording_backend_inner(
            &options,
            false,
            |_| Err::<crate::recorder_transport::NativeProbeInfo, _>("wayland unavailable".to_string()),
            |_, _| panic!("encoder probe must not run"),
        );
        assert_eq!(
            selection.kind,
            crate::recorder_transport::CaptureBackendKind::LegacyChfr
        );
        let args = strings(build_ffmpeg_args(
            1920,
            1080,
            60,
            &options,
            Path::new("/tmp/out.mp4"),
            &FfmpegEnvironment::default(),
        ));
        assert!(args.windows(2).any(|pair| pair == ["-f", "rawvideo"]));
        assert!(args.windows(2).any(|pair| pair == ["-pixel_format", "rgba"]));
        assert!(args.windows(2).any(|pair| pair == ["-i", "pipe:0"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "libx264"]));
        assert!(!args.iter().any(|arg| arg == "h264_vaapi"));
        assert!(!args.iter().any(|arg| arg == "vah264enc"));
        assert!(!args.iter().any(|arg| arg == "vapostproc"));
    }

    #[test]
    fn ffmpeg_argv_software_video_has_no_audio_by_default() {
        let args = strings(build_ffmpeg_args(
            1920,
            1080,
            60,
            &options_default(),
            Path::new("/tmp/out.mp4"),
            &FfmpegEnvironment::default(),
        ));
        assert_eq!(args[0], "-y");
        assert_eq!(args[1], "-f");
        assert_eq!(args[2], "rawvideo");
        assert_eq!(args[3], "-pixel_format");
        assert_eq!(args[4], "rgba");
        assert_eq!(args[5], "-video_size");
        assert_eq!(args[6], "1920x1080");
        assert_eq!(args[7], "-framerate");
        assert_eq!(args[8], "60");
        assert_eq!(args[9], "-use_wallclock_as_timestamps");
        assert_eq!(args[10], "1");
        assert_eq!(args[11], "-i");
        assert_eq!(args[12], "pipe:0");
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "libx264"]));
        assert!(args.windows(2).any(|pair| pair == ["-preset", "veryfast"]));
        assert!(args.windows(2).any(|pair| pair == ["-crf", "20"]));
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));
        assert!(!args.iter().any(|arg| arg == "h264_vaapi"));
        assert!(!args.iter().any(|arg| arg == "-c:a"));
        assert_eq!(args.last().map(String::as_str), Some("/tmp/out.mp4"));
    }

    #[test]
    fn ffmpeg_argv_uses_vaapi_when_available_and_falls_back_otherwise() {
        let mut env = FfmpegEnvironment::default();
        env.vaapi_available = true;
        let mut options = options_default();
        options.encoder = EncoderPreference::Auto;
        let args = strings(build_ffmpeg_args(
            1920,
            1080,
            60,
            &options,
            Path::new("/tmp/out.mp4"),
            &env,
        ));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vaapi_device", "/dev/dri/renderD128"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vf", "format=nv12,hwupload"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "h264_vaapi"]));
        assert!(args.windows(2).any(|pair| pair == ["-qp", "20"]));
        assert!(!args.iter().any(|arg| arg == "libx264"));

        // Software preference never picks VA-API even when present.
        let mut software = options_default();
        software.encoder = EncoderPreference::Software;
        let args = strings(build_ffmpeg_args(
            1920,
            1080,
            60,
            &software,
            Path::new("/tmp/out.mp4"),
            &env,
        ));
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "libx264"]));

        // VA-API requested but unavailable falls back to libx264.
        env.vaapi_available = false;
        let mut vaapi = options_default();
        vaapi.encoder = EncoderPreference::Vaapi;
        let args = strings(build_ffmpeg_args(
            1920,
            1080,
            60,
            &vaapi,
            Path::new("/tmp/out.mp4"),
            &env,
        ));
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "libx264"]));
    }

    #[test]
    fn encoders_listing_detects_vaapi() {
        let listing = "Encoders:\n V..... h264_vaapi   VAAPI H.264\n";
        assert!(encoders_list_has(listing, "h264_vaapi"));
        assert!(!encoders_list_has(listing, "hevc_vaapi"));
    }

    #[test]
    fn both_requires_a_microphone_and_a_monitor() {
        let mut env = FfmpegEnvironment::default();
        assert!(validate_audio(AudioMode::None, &env).is_ok());
        env.system_audio = Some("output.monitor".into());
        assert!(validate_audio(AudioMode::Both, &env).is_err());
        env.mic_audio = env.system_audio.clone();
        assert!(validate_audio(AudioMode::Both, &env).is_err());
        env.mic_audio = Some("delima.voice".into());
        assert!(validate_audio(AudioMode::Both, &env).is_ok());
    }

    #[test]
    fn ffmpeg_argv_wires_audio_modes() {
        let env = FfmpegEnvironment {
            vaapi_available: false,
            vaapi_device: PathBuf::from("/dev/dri/renderD128"),
            system_audio: Some("alsa_output.monitor".to_string()),
            mic_audio: Some("alsa_input.mic".to_string()),
        };
        let with_audio = |mode| {
            let mut options = options_default();
            options.audio = mode;
            strings(build_ffmpeg_args(
                1920,
                1080,
                60,
                &options,
                Path::new("/tmp/out.mp4"),
                &env,
            ))
        };

        let none = with_audio(AudioMode::None);
        assert!(!none.iter().any(|arg| arg == "-c:a"));

        let system = with_audio(AudioMode::System);
        assert!(
            system
                .windows(2)
                .any(|pair| pair == ["-i", "alsa_output.monitor"])
        );
        assert!(system.windows(2).any(|pair| pair == ["-c:a", "aac"]));
        assert!(system.windows(2).any(|pair| pair == ["-b:a", "160k"]));
        assert!(!system.iter().any(|arg| arg.contains("amix")));

        let mic = with_audio(AudioMode::Mic);
        assert!(mic.windows(2).any(|pair| pair == ["-i", "alsa_input.mic"]));
        assert!(!mic.iter().any(|arg| arg.contains("amix")));

        let both = with_audio(AudioMode::Both);
        assert!(
            both.windows(2)
                .any(|pair| pair == ["-i", "alsa_output.monitor"])
        );
        assert!(both.windows(2).any(|pair| pair == ["-i", "alsa_input.mic"]));
        assert!(
            both.iter()
                .any(|arg| arg.contains("amix=inputs=2:duration=longest"))
        );
        assert!(both.windows(2).any(|pair| pair == ["-c:a", "aac"]));
    }

    #[test]
    fn recording_filenames_have_the_stable_timestamp_format() {
        assert_eq!(
            recording_filename(2026, 12, 16, 9, 5, 7),
            "Recording_2026-12-16_09-05-07.mp4"
        );
        assert_eq!(
            recording_filename(2025, 1, 2, 23, 59, 0),
            "Recording_2025-01-02_23-59-00.mp4"
        );
    }

    #[test]
    fn user_dirs_and_recording_directory_resolve_cleanly() {
        let home = Path::new("/home/tester");
        assert_eq!(
            parse_user_dirs_videos("XDG_VIDEOS_DIR=\"$HOME/Vids\"\n", Some(home)),
            Some(PathBuf::from("/home/tester/Vids"))
        );
        assert_eq!(
            parse_user_dirs_videos("# comment\nXDG_PICTURES_DIR=\"$HOME/Pics\"\n", Some(home)),
            None
        );
        assert_eq!(
            recordings_dir_from(Some(PathBuf::from("/data/Videos")), Some(home.into())),
            PathBuf::from("/data/Videos/Recordings")
        );
        assert_eq!(
            recordings_dir_from(None, Some(home.into())),
            PathBuf::from("/home/tester/Videos/Recordings")
        );
        assert_eq!(
            recordings_dir_from(None, None),
            PathBuf::from("Videos/Recordings")
        );
    }

    #[test]
    fn rec_timer_formatting_is_tabular_mm_ss() {
        assert_eq!(format_rec_elapsed(0), "00:00");
        assert_eq!(format_rec_elapsed(5), "00:05");
        assert_eq!(format_rec_elapsed(65), "01:05");
        assert_eq!(format_rec_elapsed(600), "10:00");
        assert_eq!(format_rec_label(0), "REC 00:00");
        assert_eq!(format_rec_label(65), "REC 01:05");
    }

    #[test]
    fn uid_parses_from_proc_status() {
        let status = "Name:\tdelima-shell\nUid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(proc_status_uid_from_text(status), Some(1000));
        assert_eq!(proc_status_uid_from_text("Name:\tdelima-shell\n"), None);
    }

    #[test]
    fn start_command_round_trips() {
        let options = RecordingOptions {
            target: RecordTarget::Region {
                output: "DP-1".to_string(),
                x: 10,
                y: 20,
                width: 641,
                height: 361,
            },
            fps: 30,
            include_cursor: false,
            audio: AudioMode::Both,
            encoder: EncoderPreference::Vaapi,
        }
        .normalized();
        let command = encode_start_command(&options);
        assert_eq!(
            command,
            "START output=DP-1 region=10,20,640,360 fps=30 cursor=0 audio=both encoder=vaapi"
        );
        let parsed = parse_start_command(command.strip_prefix("START ").unwrap()).unwrap();
        assert_eq!(parsed, options);

        let full =
            parse_start_command("output=HDMI-A-1 fps=60 cursor=1 audio=mic encoder=auto").unwrap();
        assert_eq!(full.target, RecordTarget::Full("HDMI-A-1".to_string()));
        assert_eq!(full.audio, AudioMode::Mic);
        assert_eq!(full.include_cursor, true);
        assert!(parse_start_command("fps=60").is_err());
    }

    #[test]
    fn state_file_and_status_response_round_trip() {
        let snapshot = RecorderSnapshot {
            recording: true,
            stopping: false,
            starting: false,
            elapsed_secs: 12,
            started_unix_ms: Some(1_700_000_000_000),
            output: Some(PathBuf::from("/tmp/Recording_2026-12-16_09-05-07.mp4")),
            last: Some(PathBuf::from("/tmp/previous.mp4")),
            last_error: None,
            backend: Some("native-dmabuf".to_string()),
            encoder: Some("vaapi".to_string()),
        };
        let state = format_state_file(&snapshot);
        assert!(state.contains("state=recording\n"));
        let parsed_state = parse_state_file(&state);
        assert_eq!(parsed_state.state, "recording");
        assert_eq!(parsed_state.elapsed_secs, 12);
        assert_eq!(parsed_state.last, snapshot.last);
        assert_eq!(parsed_state.backend.as_deref(), Some("native-dmabuf"));
        assert_eq!(parsed_state.encoder.as_deref(), Some("vaapi"));

        let response = format_status_response(&snapshot);
        let parsed = parse_status_response(&response).unwrap();
        assert!(parsed.recording);
        assert_eq!(parsed.elapsed_secs, 12);
        assert_eq!(parsed.output, snapshot.output);
        assert_eq!(parsed.last, snapshot.last);
        assert_eq!(parsed.backend.as_deref(), Some("native-dmabuf"));
        assert_eq!(parsed.encoder.as_deref(), Some("vaapi"));
        assert_eq!(
            parse_status_response("OK\nstate=idle\nelapsed=0\n").unwrap(),
            RecorderSnapshot::default()
        );
        assert_eq!(parse_status_response("ERR nope").unwrap_err(), "nope");
    }

    #[test]
    fn command_response_parses_ok_and_errors() {
        assert_eq!(
            parse_command_response("OK /tmp/a.mp4\n").unwrap(),
            Some("/tmp/a.mp4".to_string())
        );
        assert_eq!(parse_command_response("OK\n").unwrap(), None);
        assert_eq!(parse_command_response("ERR nope\n").unwrap_err(), "nope");
    }

    #[test]
    fn preferences_round_trip() {
        let prefs = RecordingPreferences {
            fps: 30,
            include_cursor: false,
            audio: AudioMode::Mic,
            encoder: EncoderPreference::Software,
        };
        let text = format_preferences(&prefs);
        assert_eq!(parse_preferences(&text), prefs);
        assert_eq!(parse_preferences("fps=999\naudio=system\n").fps, 60);
        assert_eq!(parse_preferences("audio=system\n").audio, AudioMode::System);
    }

    #[test]
    fn chfr_header_is_exactly_12_bytes_after_magic_and_ignores_seq() {
        let expected = 16_u32 * 16 * 4;
        for seq in [0_u32, 30, 60, 77] {
            let mut header = Vec::new();
            header.extend_from_slice(&16_u32.to_le_bytes());
            header.extend_from_slice(&16_u32.to_le_bytes());
            header.extend_from_slice(&seq.to_le_bytes());
            assert_eq!(
                parse_chfr_header(&header, 16, 16),
                Ok((12, expected as usize))
            );
        }
        assert!(parse_chfr_header(&[0; 8], 16, 16).is_err());
        let mut wrong_dimensions = Vec::new();
        wrong_dimensions.extend_from_slice(&32_u32.to_le_bytes());
        wrong_dimensions.extend_from_slice(&16_u32.to_le_bytes());
        wrong_dimensions.extend_from_slice(&0_u32.to_le_bytes());
        assert!(parse_chfr_header(&wrong_dimensions, 16, 16).is_err());
    }

    #[test]
    fn reads_contract_chfr_frame_without_shifting_payload() {
        let (socket, mut peer) = UnixStream::pair().expect("socket pair");
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("read timeout");
        let width = 4_u32;
        let height = 2_u32;
        let payload: Vec<u8> = (0..(width * height * 4) as u8).collect();
        let mut packet = Vec::new();
        packet.extend_from_slice(b"CHFR");
        packet.extend_from_slice(&width.to_le_bytes());
        packet.extend_from_slice(&height.to_le_bytes());
        // A sequence value equal to 30/60 must stay metadata, never "fps".
        packet.extend_from_slice(&60_u32.to_le_bytes());
        packet.extend_from_slice(&payload);
        peer.write_all(&packet).expect("write frame");

        let stop = AtomicBool::new(false);
        let mut reader = CaptureReader::new(socket);
        let frame = read_frame_from_reader(&mut reader, width, height, &stop, None, None)
            .expect("read frame")
            .expect("complete frame");
        assert_eq!(frame, payload);
    }

    #[test]
    fn normalize_frame_crops_odd_edges() {
        let src_w = 3_u32;
        let src_h = 2_u32;
        let mut pixels = vec![0_u8; (src_w * src_h * 4) as usize];
        for (index, byte) in pixels.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let out = normalize_frame(&pixels, src_w, src_h, 2, 2);
        assert_eq!(out.len(), 2 * 2 * 4);
        assert_eq!(&out[..8], &pixels[..8]);
        assert_eq!(&out[8..], &pixels[(3 * 4)..(3 * 4 + 8)]);
    }

    #[test]
    fn capture_binary_lookup_prefers_explicit_then_sibling_then_path() {
        let base = std::env::temp_dir().join(format!(
            "delima-capture-lookup-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let sibling = base.join("delima-capture");
        std::fs::write(&sibling, "").unwrap();
        let explicit = base.join("explicit-capture");
        std::fs::write(&explicit, "").unwrap();
        assert_eq!(
            locate_capture_binary(Some(explicit.as_os_str()), Some(&base), None),
            Some(explicit)
        );
        assert_eq!(
            locate_capture_binary(None, Some(&base), None),
            Some(sibling)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn starting_state_round_trips_through_state_and_status_protocols() {
        let snapshot = RecorderSnapshot {
            starting: true,
            ..RecorderSnapshot::default()
        };
        assert!(format_state_file(&snapshot).contains("state=starting\n"));
        let status = format_status_response(&snapshot);
        assert!(status.contains("state=starting\n"));
        let parsed = parse_status_response(&status).expect("starting status parses");
        assert!(parsed.starting);
        assert!(!parsed.recording);
        assert!(!parsed.stopping);
    }

    #[test]
    fn start_async_reports_starting_and_cancel_clears_it() {
        let state_path = std::env::temp_dir().join(format!(
            "delima-recorder-starting-test-{}-{}.state",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let host = RecorderHost::with_state_path(state_path.clone());
        let token = host
            .start_async(options_default(), |_| {})
            .expect("start task");
        assert!(token > 0);
        assert!(host.snapshot().starting);
        assert!(host.cancel_start(), "pending start can be cancelled");
        assert!(!host.snapshot().starting);
        assert!(!host.cancel_start(), "cancel is idempotent");
        let _ = std::fs::remove_file(state_path);
    }
}
