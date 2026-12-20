//! Native `ext-session-lock-v1` screen locker, password verification, keyring
//! unlock, and the safe GTK preview UI.
//!
//! Production locking runs without GTK initialization: it opens its own
//! Wayland connection, binds `ext_session_lock_manager_v1`, creates one
//! `ext_session_lock_surface_v1` per output with exact `wl_shm` buffers,
//! renders the lock UI with Cairo/PangoCairo (shared CPU blurred wallpaper
//! crossfade), reads keyboard input through `wl_keyboard`/xkbcommon, verifies
//! passwords with `/usr/bin/unix_chkpwd`, and sends `unlock_and_destroy` only
//! after authentication succeeds and `locked` has been received.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gtk::cairo;
use gtk::pango;
use gtk::prelude::*;
use gtk::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, GestureClick, Label, Orientation,
    Overlay, PasswordEntry, Stack, StackTransitionType, gdk, glib,
};
use tupai::{AccentColor, ColorScheme, ThemeManager};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface, wl_touch,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
};
use xkbcommon::xkb;

use crate::config;
use crate::ui;
use crate::users::{initials_for, resolve_current_user_avatar};
use crate::wallpaper::{self, RgbaImage};

/// Application id used by the safe preview window.
pub const PREVIEW_APP_ID: &str = "io.delima.DelimaLockPreview";
/// Setuid/setgid helper used by `pam_unix` to verify a user's password.
pub const CHKPWD_PATH: &str = "/usr/bin/unix_chkpwd";
/// Environment variable overriding the keyring control socket (tests/tools).
pub const KEYRING_SOCKET_ENV: &str = "DELIMA_KEYRING_CONTROL_SOCKET";
/// Environment variable overriding `/etc/passwd` lookup for tests.
const PASSWD_ENV: &str = "DELIMA_PASSWD_PATH";
const MAX_PASSWORD_LEN: usize = 512;
const MAX_KEYRING_FRAME: usize = 16 * 1024;
const KEYRING_TIMEOUT: Duration = Duration::from_millis(220);
const BLUR_DURATION: Duration = Duration::from_millis(220);
const KEYRING_WAIT_AFTER_UNLOCK: Duration = Duration::from_millis(300);

fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        *byte = 0;
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    std::hint::black_box(&bytes);
}

/// Heap buffer that wipes itself on drop and whenever it is cleared.
pub struct SecretBytes(Vec<u8>);

impl Default for SecretBytes {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretBytes")
            .field("len", &self.0.len())
            .finish()
    }
}

impl SecretBytes {
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn clear(&mut self) {
        zeroize_bytes(&mut self.0);
        self.0.clear();
    }

    pub fn push_char(&mut self, ch: char) {
        if self.0.len() + ch.len_utf8() > MAX_PASSWORD_LEN {
            return;
        }
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        self.0.extend_from_slice(encoded.as_bytes());
    }

    pub fn pop_char(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let new_len = std::str::from_utf8(&self.0)
            .ok()
            .and_then(|text| text.char_indices().next_back().map(|(idx, _)| idx))
            .unwrap_or(self.0.len().saturating_sub(1));
        for byte in &mut self.0[new_len..] {
            *byte = 0;
        }
        self.0.truncate(new_len);
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Verifies `password` for `username` by piping it to `unix_chkpwd`.
///
/// The helper is invoked as `<username> nullok`; the password only travels on
/// the child's stdin pipe, never in argv or environment.
pub fn verify_password_with(
    helper: &Path,
    username: &str,
    password: &[u8],
) -> Result<bool, String> {
    if username.is_empty() {
        return Err("empty username".to_string());
    }
    if username.bytes().any(|byte| byte == 0 || byte == b'\n') {
        return Err("invalid username".to_string());
    }
    let mut wire = Vec::with_capacity(password.len() + 1);
    wire.extend_from_slice(password);
    wire.push(b'\n');
    let result = (|| -> std::io::Result<std::process::ExitStatus> {
        let mut child = Command::new(helper)
            .arg(username)
            .arg("nullok")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let write_result = stdin.write_all(&wire).and_then(|()| stdin.flush());
            drop(stdin);
            // The helper may exit before consuming stdin (for example
            // `/bin/true`, `/bin/false`, or an early-exiting `unix_chkpwd`).
            // BrokenPipe only means nobody read the password; the child's exit
            // status is the authentication result, so keep waiting for it.
            if let Err(error) = write_result
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
        }
        child.wait()
    })();
    zeroize_bytes(&mut wire);
    match result {
        Ok(status) => Ok(status.code() == Some(0)),
        Err(error) => Err(format!("could not run {}: {error}", helper.display())),
    }
}

/// Verifies the current user's password via the host `unix_chkpwd`.
pub fn verify_password(username: &str, password: &[u8]) -> Result<bool, String> {
    verify_password_with(Path::new(CHKPWD_PATH), username, password)
}

/// Reads the numeric real uid of this process from `/proc/self/status`.
fn current_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
}

/// Finds a username by uid in `/etc/passwd` content.
#[must_use]
pub fn username_for_uid(uid: u32, passwd: &str) -> Option<String> {
    for line in passwd.lines() {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        let uid_field = fields.next()?;
        if uid_field.parse::<u32>().ok() == Some(uid) && !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

/// Resolves the current login name for password verification.
#[must_use]
pub fn current_username() -> String {
    if let Some(uid) = current_uid() {
        let path = std::env::var_os(PASSWD_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/passwd"));
        if let Ok(text) = std::fs::read_to_string(path)
            && let Some(name) = username_for_uid(uid, &text)
        {
            return name;
        }
    }
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "user".to_string())
}

/// Resolves the keyring control socket path (explicit, env, or runtime dir).
#[must_use]
pub fn keyring_socket_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Some(path) = std::env::var_os(KEYRING_SOCKET_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        return Some(path);
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| current_uid().map(|uid| PathBuf::from(format!("/run/user/{uid}"))))?;
    Some(runtime.join("delima-keyring").join("control.sock"))
}

/// Best-effort keyring unlock over the private control socket.
///
/// Never blocks unlock: absent sockets and short I/O timeouts return `false`
/// silently, and the passphrase is only written into a zeroized frame.
pub fn unlock_keyring(socket: &Path, password: &[u8]) -> bool {
    if !socket.exists() {
        return false;
    }
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(KEYRING_TIMEOUT));
    let _ = stream.set_write_timeout(Some(KEYRING_TIMEOUT));
    let payload_len = match password.len().checked_add(4) {
        Some(len) if len <= MAX_KEYRING_FRAME => len,
        _ => return false,
    };
    let mut frame = Vec::with_capacity(9 + payload_len);
    frame.extend_from_slice(b"CKQ1");
    frame.push(1); // UnlockOrInit
    frame.extend_from_slice(&(payload_len as u32).to_le_bytes());
    frame.extend_from_slice(&(password.len() as u32).to_le_bytes());
    frame.extend_from_slice(password);
    let write_result = stream.write_all(&frame);
    zeroize_bytes(&mut frame);
    if write_result.is_err() {
        return false;
    }
    let mut header = [0u8; 9];
    if stream.read_exact(&mut header).is_err() || &header[..4] != b"CKR1" {
        return false;
    }
    let status = header[4];
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_KEYRING_FRAME {
        return false;
    }
    let mut payload = vec![0u8; len];
    let read_ok = stream.read_exact(&mut payload).is_ok();
    zeroize_bytes(&mut payload);
    read_ok && status == 0
}

/// Lock screen stages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockStage {
    Idle,
    SignIn,
}

/// Pure lock UI state machine shared by tests, preview, and the raw client.
#[derive(Debug)]
pub struct LockModel {
    pub stage: LockStage,
    password: SecretBytes,
    pub busy: bool,
    pub error: Option<String>,
    pub info: Option<String>,
}

impl Default for LockModel {
    fn default() -> Self {
        Self::new()
    }
}

impl LockModel {
    #[must_use]
    pub fn new() -> Self {
        Self {
            stage: LockStage::Idle,
            password: SecretBytes::default(),
            busy: false,
            error: None,
            info: None,
        }
    }

    pub fn enter_sign_in(&mut self) {
        if self.stage == LockStage::Idle && !self.busy {
            self.stage = LockStage::SignIn;
            self.error = None;
            self.info = None;
        }
    }

    pub fn back_to_idle(&mut self) {
        if self.busy {
            return;
        }
        self.password.clear();
        self.error = None;
        self.info = None;
        self.stage = LockStage::Idle;
    }

    pub fn push_char(&mut self, ch: char) {
        if self.stage == LockStage::SignIn && !self.busy && !ch.is_control() {
            self.password.push_char(ch);
            self.error = None;
        }
    }

    pub fn backspace(&mut self) {
        if self.stage == LockStage::SignIn && !self.busy {
            self.password.pop_char();
            self.error = None;
        }
    }

    #[must_use]
    pub fn password_len(&self) -> usize {
        self.password.len()
    }

    /// Takes the entered password for verification, clearing it from the model.
    pub fn submit(&mut self) -> Option<SecretBytes> {
        if self.stage != LockStage::SignIn || self.busy {
            return None;
        }
        if self.password.is_empty() {
            self.error = Some("Enter your password.".to_string());
            return None;
        }
        let secret = std::mem::replace(&mut self.password, SecretBytes::default());
        self.busy = true;
        self.error = None;
        self.info = None;
        Some(secret)
    }

    pub fn finish_failure(&mut self, message: String) {
        self.busy = false;
        self.error = Some(message);
        self.password.clear();
    }

    pub fn finish_success(&mut self) {
        self.busy = false;
        self.error = None;
        self.password.clear();
    }

    pub fn set_info(&mut self, message: Option<String>) {
        self.info = message;
    }

    #[must_use]
    pub fn blur_target(&self) -> f32 {
        if self.stage == LockStage::SignIn {
            1.0
        } else {
            0.0
        }
    }
}

/// Outcome of a password verification worker.
#[derive(Debug)]
pub enum AuthResult {
    Success,
    Failure(String),
}

/// Authentication backend used by the lock worker.
#[derive(Clone, Debug)]
pub enum VerifyMode {
    UnixChkpwd {
        username: String,
        keyring_socket: Option<PathBuf>,
    },
    Preview,
}

/// Runs password verification off the UI thread. Returns the result channel
/// and a completion channel that fires after best-effort keyring unlock.
pub fn spawn_auth(
    mode: VerifyMode,
    password: SecretBytes,
) -> (mpsc::Receiver<AuthResult>, mpsc::Receiver<()>) {
    let (result_tx, result_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = match &mode {
            VerifyMode::Preview => {
                let text = std::str::from_utf8(password.as_slice()).unwrap_or("");
                if text.is_empty() || text == "wrong" {
                    AuthResult::Failure(
                        "Authentication failed (preview: enter any password except 'wrong')"
                            .to_string(),
                    )
                } else {
                    AuthResult::Success
                }
            }
            VerifyMode::UnixChkpwd { username, .. } => {
                match verify_password(username, password.as_slice()) {
                    Ok(true) => AuthResult::Success,
                    Ok(false) => AuthResult::Failure("Incorrect password. Try again.".to_string()),
                    Err(_) => AuthResult::Failure("Authentication failed.".to_string()),
                }
            }
        };
        let success = matches!(result, AuthResult::Success);
        let _ = result_tx.send(result);
        if success
            && let VerifyMode::UnixChkpwd {
                keyring_socket: Some(socket),
                ..
            } = &mode
        {
            let _ = unlock_keyring(socket, password.as_slice());
        }
        let _ = done_tx.send(());
        drop(password);
    });
    (result_rx, done_rx)
}

/// Lock-screen configuration derived from desktop appearance + greeter config.
#[derive(Clone, Debug)]
pub struct LockAppearance {
    pub dark: bool,
    pub accent: AccentColor,
    pub clock_24h: bool,
    pub ui_font_family: String,
    pub ui_font_size: u8,
    pub animates: bool,
    pub wallpaper: Option<PathBuf>,
}

impl LockAppearance {
    #[must_use]
    pub fn load(explicit_config: Option<&Path>) -> Self {
        let greeter = config::load_effective(explicit_config);
        let appearance_path = tupai::appearance_path();
        let appearance = if appearance_path.is_file() {
            tupai::load_appearance(&appearance_path)
        } else {
            greeter.to_appearance()
        };
        let wallpaper = config::resolve_lock_wallpaper(
            greeter.lock_wallpaper.as_deref(),
            appearance.wallpaper.as_deref(),
            greeter.wallpaper.as_deref(),
            &config::system_wallpaper_candidates(),
        );
        let dark = matches!(
            config::resolve_color_scheme(appearance.color_scheme),
            ColorScheme::Dark
        );
        Self {
            dark,
            accent: appearance.accent,
            clock_24h: appearance.clock_24h,
            ui_font_family: appearance.effective_ui_font_family(),
            ui_font_size: appearance.ui_font_size,
            animates: appearance.window_animation.animates(),
            wallpaper,
        }
    }
}

// ---------------------------------------------------------------------------
// Production Wayland session lock client
// ---------------------------------------------------------------------------

type Color = (f64, f64, f64, f64);

#[derive(Clone, Copy)]
struct BufferData {
    global_name: u32,
    slot: usize,
}

#[derive(Clone, Copy)]
struct SurfaceData {
    global_name: u32,
}

struct ShmSlot {
    buffer: wl_buffer::WlBuffer,
    offset: usize,
    busy: bool,
}

struct LockSurface {
    global_name: u32,
    surface: wl_surface::WlSurface,
    ext_surface: ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
    configured: Option<(u32, u32)>,
    slots: [Option<ShmSlot>; 2],
    shm_file: Option<File>,
    shm_pool: Option<wl_shm_pool::WlShmPool>,
    frame: Option<cairo::ImageSurface>,
    frame_size: (u32, u32),
    needs_render: bool,
}

impl LockSurface {
    fn new(
        global_name: u32,
        surface: wl_surface::WlSurface,
        ext_surface: ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
    ) -> Self {
        Self {
            global_name,
            surface,
            ext_surface,
            configured: None,
            slots: std::array::from_fn(|_| None),
            shm_file: None,
            shm_pool: None,
            frame: None,
            frame_size: (0, 0),
            needs_render: false,
        }
    }

    fn destroy_shm(&mut self) {
        for slot in &mut self.slots {
            if let Some(slot) = slot.take() {
                slot.buffer.destroy();
            }
        }
        if let Some(pool) = self.shm_pool.take() {
            pool.destroy();
        }
        self.shm_file = None;
        self.frame = None;
        self.frame_size = (0, 0);
    }

    fn destroy(&mut self) {
        self.destroy_shm();
        self.ext_surface.destroy();
        self.surface.destroy();
    }

    fn set_configured(&mut self, width: u32, height: u32) {
        if self.configured != Some((width, height)) {
            self.destroy_shm();
            self.configured = Some((width, height));
        }
        self.needs_render = true;
    }

    fn allocate(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        self.destroy_shm();
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| "lock surface stride overflow".to_string())?;
        let frame_bytes = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| "lock surface frame size overflow".to_string())?;
        let total = frame_bytes
            .checked_mul(2)
            .ok_or_else(|| "lock surface buffer size overflow".to_string())?;
        if total == 0 || total > i32::MAX as usize {
            return Err("lock surface dimensions are out of range".to_string());
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-lock-shm-{}-{nanos}.shm",
            std::process::id()
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| format!("could not create shm backing file: {err}"))?;
        let _ = std::fs::remove_file(&path);
        file.set_len(total as u64)
            .map_err(|err| format!("could not size shm backing file: {err}"))?;
        let pool = shm.create_pool(file.as_fd(), total as i32, qh, ());
        for slot in 0..2 {
            let offset = slot * frame_bytes;
            let buffer = pool.create_buffer(
                offset as i32,
                width as i32,
                height as i32,
                stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                BufferData {
                    global_name: self.global_name,
                    slot,
                },
            );
            self.slots[slot] = Some(ShmSlot {
                buffer,
                offset,
                busy: false,
            });
        }
        self.shm_file = Some(file);
        self.shm_pool = Some(pool);
        self.frame = Some(
            cairo::ImageSurface::create(cairo::Format::ARgb32, width as i32, height as i32)
                .map_err(|err| format!("could not allocate lock frame: {err:?}"))?,
        );
        self.frame_size = (width, height);
        self.needs_render = true;
        Ok(())
    }
}

struct OutputState {
    output: wl_output::WlOutput,
    surface: Option<LockSurface>,
}

struct WallpaperCache {
    sharp: cairo::ImageSurface,
    blurred_source: RgbaImage,
    blurred: HashMap<(u32, u32), cairo::ImageSurface>,
}

impl WallpaperCache {
    fn new(wallpaper: Option<RgbaImage>, gradient: RgbaImage) -> Self {
        let source = wallpaper.unwrap_or(gradient);
        let sharp = rgba_to_cairo_surface(&source).unwrap_or_else(empty_cairo_surface);
        Self {
            sharp,
            blurred_source: source,
            blurred: HashMap::new(),
        }
    }

    fn surfaces_for(
        &mut self,
        width: u32,
        height: u32,
    ) -> (cairo::ImageSurface, cairo::ImageSurface) {
        let key = wallpaper::blur_work_size(width, height);
        if let Some(existing) = self.blurred.get(&key) {
            return (self.sharp.clone(), existing.clone());
        }
        let variant = wallpaper::blurred_variant(&self.blurred_source, width, height);
        let surface = rgba_to_cairo_surface(&variant).unwrap_or_else(empty_cairo_surface);
        self.blurred.insert(key, surface.clone());
        (self.sharp.clone(), surface)
    }
}

fn empty_cairo_surface() -> cairo::ImageSurface {
    cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1)
        .unwrap_or_else(|_| panic!("cairo image surface allocation failed"))
}

fn load_avatar_surface(path: &Path) -> Option<cairo::ImageSurface> {
    let image = RgbaImage::from_path(path)?;
    rgba_to_cairo_surface(&image)
}

fn rgba_to_cairo_surface(image: &RgbaImage) -> Option<cairo::ImageSurface> {
    if image.width == 0 || image.height == 0 {
        return None;
    }
    let width = i32::try_from(image.width).ok()?;
    let height = i32::try_from(image.height).ok()?;
    let stride = width.checked_mul(4)?;
    let mut data = vec![0u8; image.pixels.len()];
    for (src, dst) in image.pixels.chunks_exact(4).zip(data.chunks_exact_mut(4)) {
        let alpha = u32::from(src[3]);
        dst[0] = ((u32::from(src[2]) * alpha + 127) / 255) as u8;
        dst[1] = ((u32::from(src[1]) * alpha + 127) / 255) as u8;
        dst[2] = ((u32::from(src[0]) * alpha + 127) / 255) as u8;
        dst[3] = src[3];
    }
    cairo::ImageSurface::create_for_data(data, cairo::Format::ARgb32, width, height, stride).ok()
}

struct WaylandState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    touch: Option<wl_touch::WlTouch>,
    manager: Option<ext_session_lock_manager_v1::ExtSessionLockManagerV1>,
    lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
    outputs: HashMap<u32, OutputState>,
    locked: bool,
    finished: bool,
    pending_unlock: bool,
    unlock_sent: bool,
    model: LockModel,
    auth_rx: Option<mpsc::Receiver<AuthResult>>,
    keyring_done_rx: Option<mpsc::Receiver<()>>,
    verify_mode: VerifyMode,
    appearance: LockAppearance,
    username: String,
    initials: String,
    avatar: Option<cairo::ImageSurface>,
    xkb_context: xkb::Context,
    keymap: Option<xkb::Keymap>,
    xkb_state: Option<xkb::State>,
    caps_lock: bool,
    wallpaper: WallpaperCache,
    blur_mix: f32,
    blur_from: f32,
    blur_to: f32,
    blur_started: Option<Instant>,
    clock_text: String,
    date_text: String,
    last_clock: String,
    next_clock_check: Instant,
}

impl WaylandState {
    fn mark_all_dirty(&mut self) {
        for output in self.outputs.values_mut() {
            if let Some(surface) = output.surface.as_mut() {
                surface.needs_render = true;
            }
        }
    }

    fn start_blur(&mut self, target: f32) {
        if !self.appearance.animates {
            self.blur_mix = target;
            self.blur_started = None;
            return;
        }
        if (self.blur_mix - target).abs() < 0.001 && self.blur_started.is_none() {
            self.blur_mix = target;
            return;
        }
        self.blur_from = self.blur_mix;
        self.blur_to = target;
        self.blur_started = Some(Instant::now());
    }

    fn update_blur(&mut self) -> bool {
        let Some(start) = self.blur_started else {
            return false;
        };
        let total = BLUR_DURATION.as_secs_f32().max(0.001);
        let t = (start.elapsed().as_secs_f32() / total).clamp(0.0, 1.0);
        let eased = t * t * (3.0 - 2.0 * t);
        let next = self.blur_from + (self.blur_to - self.blur_from) * eased;
        let changed = (next - self.blur_mix).abs() > 0.0005;
        self.blur_mix = next;
        if t >= 1.0 {
            self.blur_mix = self.blur_to;
            self.blur_started = None;
        }
        changed
    }

    fn ensure_lock_surfaces(&mut self, qh: &QueueHandle<WaylandState>) {
        let (Some(compositor), Some(lock)) = (self.compositor.clone(), self.lock.clone()) else {
            return;
        };
        let missing: Vec<u32> = self
            .outputs
            .iter()
            .filter(|(_, output)| output.surface.is_none())
            .map(|(name, _)| *name)
            .collect();
        for global_name in missing {
            let Some(output_proxy) = self
                .outputs
                .get(&global_name)
                .map(|output| output.output.clone())
            else {
                continue;
            };
            let surface = compositor.create_surface(qh, ());
            let ext_surface =
                lock.get_lock_surface(&surface, &output_proxy, qh, SurfaceData { global_name });
            let lock_surface = LockSurface::new(global_name, surface, ext_surface);
            if let Some(output) = self.outputs.get_mut(&global_name) {
                output.surface = Some(lock_surface);
            }
        }
    }

    fn poll_auth(&mut self) {
        let outcome = match self.auth_rx.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(result)) => Some(result),
            Some(Err(mpsc::TryRecvError::Disconnected)) => Some(AuthResult::Failure(
                "Authentication worker stopped.".to_string(),
            )),
            _ => None,
        };
        let Some(result) = outcome else {
            return;
        };
        self.auth_rx = None;
        match result {
            AuthResult::Success => {
                self.model.finish_success();
                self.pending_unlock = true;
            }
            AuthResult::Failure(message) => self.model.finish_failure(message),
        }
        self.mark_all_dirty();
    }

    fn submit_password(&mut self) {
        if let Some(secret) = self.model.submit() {
            let (result_rx, done_rx) = spawn_auth(self.verify_mode.clone(), secret);
            self.auth_rx = Some(result_rx);
            self.keyring_done_rx = Some(done_rx);
        }
        self.mark_all_dirty();
    }

    fn handle_key(&mut self, key: u32) {
        let Some(st) = self.xkb_state.as_ref() else {
            return;
        };
        let code = xkb::Keycode::new(key + 8);
        let sym = st.key_get_one_sym(code).raw();
        let text = st.key_get_utf8(code);
        let alt = st.mod_name_is_active("Mod1", xkb::STATE_MODS_EFFECTIVE);
        let ctrl = st.mod_name_is_active("Control", xkb::STATE_MODS_EFFECTIVE);
        let super_key = st.mod_name_is_active("Mod4", xkb::STATE_MODS_EFFECTIVE);
        let is_return = sym == xkb::keysyms::KEY_Return || sym == xkb::keysyms::KEY_KP_Enter;
        let is_escape = sym == xkb::keysyms::KEY_Escape;
        let is_backspace = sym == xkb::keysyms::KEY_BackSpace;
        let is_modifier = is_modifier_keysym(sym);
        match self.model.stage {
            LockStage::Idle => {
                if is_escape || is_modifier {
                    return;
                }
                self.model.enter_sign_in();
                self.start_blur(1.0);
                self.mark_all_dirty();
            }
            LockStage::SignIn => {
                if self.model.busy {
                    return;
                }
                if is_escape {
                    self.model.back_to_idle();
                    self.start_blur(0.0);
                    self.mark_all_dirty();
                    return;
                }
                if is_return {
                    self.submit_password();
                    return;
                }
                if is_backspace {
                    self.model.backspace();
                    self.mark_all_dirty();
                    return;
                }
                if ctrl || alt || super_key {
                    return;
                }
                for ch in text.chars() {
                    if !ch.is_control() {
                        self.model.push_char(ch);
                    }
                }
                self.mark_all_dirty();
            }
        }
    }
}

#[allow(non_upper_case_globals)]
fn is_modifier_keysym(sym: u32) -> bool {
    use xkb::keysyms::*;
    matches!(
        sym,
        KEY_Shift_L
            | KEY_Shift_R
            | KEY_Control_L
            | KEY_Control_R
            | KEY_Alt_L
            | KEY_Alt_R
            | KEY_Meta_L
            | KEY_Meta_R
            | KEY_Super_L
            | KEY_Super_R
            | KEY_Hyper_L
            | KEY_Hyper_R
            | KEY_Caps_Lock
            | KEY_Num_Lock
            | KEY_ISO_Level3_Shift
            | KEY_ISO_Level5_Shift
            | KEY_Shift_Lock
    )
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    let proxy: wl_compositor::WlCompositor =
                        registry.bind(name, version.min(4), qh, ());
                    state.compositor = Some(proxy);
                }
                "wl_shm" => {
                    let proxy: wl_shm::WlShm = registry.bind(name, 1, qh, ());
                    state.shm = Some(proxy);
                }
                "wl_seat" if state.seat.is_none() => {
                    let proxy: wl_seat::WlSeat = registry.bind(name, version.min(7), qh, ());
                    state.seat = Some(proxy);
                }
                "wl_output" => {
                    let proxy: wl_output::WlOutput = registry.bind(name, version.min(2), qh, ());
                    state.outputs.insert(
                        name,
                        OutputState {
                            output: proxy,
                            surface: None,
                        },
                    );
                }
                "ext_session_lock_manager_v1" => {
                    let proxy: ext_session_lock_manager_v1::ExtSessionLockManagerV1 =
                        registry.bind(name, 1, qh, ());
                    state.manager = Some(proxy);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(mut output) = state.outputs.remove(&name) {
                    if let Some(mut surface) = output.surface.take() {
                        surface.destroy();
                    }
                    drop(output.output);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
            } else if let Some(keyboard) = state.keyboard.take() {
                release_keyboard(keyboard);
            }
            if capabilities.contains(wl_seat::Capability::Pointer) {
                if state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
            } else if let Some(pointer) = state.pointer.take() {
                release_pointer(pointer);
            }
            if capabilities.contains(wl_seat::Capability::Touch) {
                if state.touch.is_none() {
                    state.touch = Some(seat.get_touch(qh, ()));
                }
            } else if let Some(touch) = state.touch.take() {
                release_touch(touch);
            }
        }
    }
}

fn release_keyboard(keyboard: wl_keyboard::WlKeyboard) {
    if keyboard.version() >= 3 {
        keyboard.release();
    }
}

fn release_pointer(pointer: wl_pointer::WlPointer) {
    if pointer.version() >= 3 {
        pointer.release();
    }
}

fn release_touch(touch: wl_touch::WlTouch) {
    if touch.version() >= 3 {
        touch.release();
    }
}

impl Drop for WaylandState {
    fn drop(&mut self) {
        if let Some(keyboard) = self.keyboard.take() {
            release_keyboard(keyboard);
        }
        if let Some(pointer) = self.pointer.take() {
            release_pointer(pointer);
        }
        if let Some(touch) = self.touch.take() {
            release_touch(touch);
        }
    }
}

/// Reads an XKB keymap from `fd` starting at byte 0, regardless of the file
/// cursor position, truncates at the first NUL byte, and compiles it.
///
/// Smithay's `KeymapFile` for `wl_keyboard` < v7 writes the keymap to a
/// temporary file without rewinding, so the received fd sits at EOF.
fn read_keymap_fd(
    fd: OwnedFd,
    size: u32,
    context: &xkb::Context,
) -> Result<(xkb::Keymap, xkb::State), String> {
    let mut file = File::from(fd);
    let mut bytes = Vec::with_capacity(size as usize);
    match file.seek(SeekFrom::Start(0)) {
        Ok(_) => {
            let read_result = {
                let mut limited = (&mut file).take(u64::from(size));
                limited.read_to_end(&mut bytes)
            };
            if let Err(error) = read_result {
                return Err(format!("could not read keymap fd: {error}"));
            }
            if bytes.is_empty() {
                file.seek(SeekFrom::Start(0))
                    .map_err(|error| format!("could not rewind keymap fd: {error}"))?;
                file.read_to_end(&mut bytes)
                    .map_err(|error| format!("could not read keymap fd: {error}"))?;
            }
        }
        Err(_) => {
            file.read_to_end(&mut bytes)
                .map_err(|error| format!("could not read keymap fd: {error}"))?;
        }
    }
    if let Some(end) = bytes.iter().position(|byte| *byte == 0) {
        bytes.truncate(end);
    }
    if bytes.is_empty() {
        return Err("keymap fd contained no data".to_string());
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let keymap = xkb::Keymap::new_from_string(
        context,
        text,
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| "xkbcommon rejected the keymap".to_string())?;
    let xkb_state = xkb::State::new(&keymap);
    Ok((keymap, xkb_state))
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if !matches!(format, WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)) {
                    eprintln!("delima-lock: ignoring unsupported keyboard keymap format: {format:?}");
                    return;
                }
                match read_keymap_fd(fd, size, &state.xkb_context) {
                    Ok((keymap, xkb_state)) => {
                        state.keymap = Some(keymap);
                        state.xkb_state = Some(xkb_state);
                        state.mark_all_dirty();
                    }
                    Err(error) => {
                        eprintln!("delima-lock: failed to load keyboard keymap: {error}");
                    }
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                if matches!(key_state, WEnum::Value(wl_keyboard::KeyState::Pressed)) {
                    state.handle_key(key);
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let caps_lock = if let Some(xkb_state) = state.xkb_state.as_mut() {
                    xkb_state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                    xkb_state.mod_name_is_active("Lock", xkb::STATE_MODS_EFFECTIVE)
                } else {
                    false
                };
                if state.caps_lock != caps_lock {
                    state.caps_lock = caps_lock;
                    state.mark_all_dirty();
                }
            }
            wl_keyboard::Event::Enter { .. } => {
                // Modifiers follows on focus gain; repaint so caps lock state
                // reflects the newly focused keyboard.
                state.mark_all_dirty();
            }
            wl_keyboard::Event::Leave { .. } => {
                // Releases may be missed while unfocused; drop stale modifiers.
                if let Some(xkb_state) = state.xkb_state.as_mut() {
                    xkb_state.update_mask(0, 0, 0, 0, 0, 0);
                }
                if state.caps_lock {
                    state.caps_lock = false;
                    state.mark_all_dirty();
                }
            }
            _ => {}
        }
    }
}

fn activate_from_idle(state: &mut WaylandState) {
    if state.model.stage == LockStage::Idle && !state.model.busy {
        state.model.enter_sign_in();
        state.start_blur(1.0);
        state.mark_all_dirty();
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { .. } => {
                // No cursor-shape protocol dependency; the compositor owns the
                // fallback cursor image on locked surfaces.
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } if button == 0x110 => activate_from_idle(state),
            _ => {}
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _touch: &wl_touch::WlTouch,
        event: wl_touch::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_touch::Event::Down { .. } = event {
            activate_from_idle(state);
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, BufferData> for WaylandState {
    fn event(
        state: &mut Self,
        _buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        data: &BufferData,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(output) = state.outputs.get_mut(&data.global_name)
            && let Some(surface) = output.surface.as_mut()
        {
            if let Some(slot) = surface.slots[data.slot].as_mut() {
                slot.busy = false;
            }
            surface.needs_render = true;
        }
    }
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _lock: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => {
                state.locked = true;
            }
            ext_session_lock_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, SurfaceData> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        data: &SurfaceData,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            proxy.ack_configure(serial);
            if let Some(output) = state.outputs.get_mut(&data.global_name)
                && let Some(surface) = output.surface.as_mut()
            {
                surface.set_configured(width, height);
            }
        }
    }
}

wayland_client::delegate_noop!(WaylandState: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(WaylandState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(WaylandState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(WaylandState: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(WaylandState: ignore wl_output::WlOutput);
wayland_client::delegate_noop!(WaylandState: ignore ext_session_lock_manager_v1::ExtSessionLockManagerV1);

fn parse_hex_rgb(value: &str) -> (f64, f64, f64) {
    let hex = value.trim().strip_prefix('#').unwrap_or(value.trim());
    if hex.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        )
    {
        return (
            f64::from(r) / 255.0,
            f64::from(g) / 255.0,
            f64::from(b) / 255.0,
        );
    }
    (1.0, 1.0, 1.0)
}

struct Palette {
    text: Color,
    muted: Color,
    accent: Color,
    on_accent: Color,
    border: Color,
    card: Color,
    field: Color,
    destructive: Color,
}

fn palette_for(appearance: &LockAppearance) -> Palette {
    let dark = appearance.dark;
    let accent = (
        f64::from(appearance.accent.r) / 255.0,
        f64::from(appearance.accent.g) / 255.0,
        f64::from(appearance.accent.b) / 255.0,
    );
    let on_accent = parse_hex_rgb(appearance.accent.on_accent());
    let (text, muted, border, card, field, destructive) = if dark {
        (
            (0.941, 0.941, 0.953, 1.0),
            (0.635, 0.635, 0.675, 1.0),
            (0.20, 0.20, 0.227, 1.0),
            (0.122, 0.122, 0.141, 0.86),
            (0.078, 0.078, 0.094, 0.72),
            (1.0, 0.373, 0.373, 1.0),
        )
    } else {
        (
            (0.110, 0.110, 0.118, 1.0),
            (0.431, 0.431, 0.463, 1.0),
            (0.847, 0.847, 0.871, 1.0),
            (0.976, 0.976, 0.988, 0.88),
            (1.0, 1.0, 1.0, 0.72),
            (0.851, 0.247, 0.247, 1.0),
        )
    };
    Palette {
        text,
        muted,
        accent: (accent.0, accent.1, accent.2, 1.0),
        on_accent: (on_accent.0, on_accent.1, on_accent.2, 1.0),
        border,
        card,
        field,
        destructive,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_layout(
    cr: &cairo::Context,
    text: &str,
    family: &str,
    weight: pango::Weight,
    px: f64,
    width: Option<f64>,
    align: pango::Alignment,
) -> pango::Layout {
    let layout = pangocairo::functions::create_layout(cr);
    let mut desc = pango::FontDescription::new();
    desc.set_family(family);
    desc.set_weight(weight);
    desc.set_absolute_size(px.max(1.0) * f64::from(pango::SCALE));
    layout.set_font_description(Some(&desc));
    layout.set_text(text);
    layout.set_alignment(align);
    if let Some(width) = width {
        layout.set_width((width.max(1.0) * f64::from(pango::SCALE)).round() as i32);
        layout.set_wrap(pango::WrapMode::WordChar);
    }
    layout
}

#[allow(clippy::too_many_arguments)]
fn draw_text_centered(
    cr: &cairo::Context,
    text: &str,
    family: &str,
    weight: pango::Weight,
    px: f64,
    color: Color,
    center_x: f64,
    y: f64,
    max_width: Option<f64>,
) -> f64 {
    let layout = make_layout(
        cr,
        text,
        family,
        weight,
        px,
        max_width,
        pango::Alignment::Center,
    );
    let (pixel_w, pixel_h) = layout.pixel_size();
    let x = match max_width {
        Some(width) => center_x - width / 2.0,
        None => center_x - f64::from(pixel_w) / 2.0,
    };
    cr.set_source_rgba(color.0, color.1, color.2, color.3);
    cr.move_to(x, y);
    pangocairo::functions::show_layout(cr, &layout);
    f64::from(pixel_h)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_left(
    cr: &cairo::Context,
    text: &str,
    family: &str,
    weight: pango::Weight,
    px: f64,
    color: Color,
    x: f64,
    y: f64,
    max_width: Option<f64>,
) -> f64 {
    let layout = make_layout(
        cr,
        text,
        family,
        weight,
        px,
        max_width,
        pango::Alignment::Left,
    );
    cr.set_source_rgba(color.0, color.1, color.2, color.3);
    cr.move_to(x, y);
    pangocairo::functions::show_layout(cr, &layout);
    f64::from(layout.pixel_size().1)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_centered_xy(
    cr: &cairo::Context,
    text: &str,
    family: &str,
    weight: pango::Weight,
    px: f64,
    color: Color,
    center_x: f64,
    center_y: f64,
) -> f64 {
    let layout = make_layout(cr, text, family, weight, px, None, pango::Alignment::Center);
    let (pixel_w, pixel_h) = layout.pixel_size();
    let x = center_x - f64::from(pixel_w) / 2.0;
    let y = center_y - f64::from(pixel_h) / 2.0;
    cr.set_source_rgba(color.0, color.1, color.2, color.3);
    cr.move_to(x, y);
    pangocairo::functions::show_layout(cr, &layout);
    f64::from(pixel_h)
}

fn paint_cover(
    cr: &cairo::Context,
    surface: &cairo::ImageSurface,
    dst_w: f64,
    dst_h: f64,
    alpha: f64,
) {
    let src_w = f64::from(surface.width());
    let src_h = f64::from(surface.height());
    if src_w <= 0.0 || src_h <= 0.0 || dst_w <= 0.0 || dst_h <= 0.0 {
        return;
    }
    let scale = (dst_w / src_w).max(dst_h / src_h);
    let draw_w = src_w * scale;
    let draw_h = src_h * scale;
    let offset_x = (dst_w - draw_w) * 0.5;
    let offset_y = (dst_h - draw_h) * 0.5;
    let pattern = cairo::SurfacePattern::create(surface);
    pattern.set_filter(cairo::Filter::Bilinear);
    pattern.set_extend(cairo::Extend::Pad);
    // Pattern matrix maps user space -> pattern space; invert the cover
    // transform so source pixel (0,0) lands at (offset_x, offset_y) and one
    // source pixel spans `scale` user units.
    let inv_scale = 1.0 / scale;
    pattern.set_matrix(cairo::Matrix::new(
        inv_scale,
        0.0,
        0.0,
        inv_scale,
        -offset_x * inv_scale,
        -offset_y * inv_scale,
    ));
    let _ = cr.set_source(&pattern);
    if alpha >= 0.999 {
        let _ = cr.paint();
    } else if alpha > 0.0 {
        let _ = cr.paint_with_alpha(alpha);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_avatar(
    cr: &cairo::Context,
    avatar: Option<&cairo::ImageSurface>,
    initials: &str,
    family: &str,
    center_x: f64,
    center_y: f64,
    size: f64,
    radius: f64,
    palette: &Palette,
) {
    let x = center_x - size / 2.0;
    let y = center_y - size / 2.0;
    if let Some(surface) = avatar {
        let _ = cr.save();
        rounded_rectangle(cr, x, y, size, size, radius);
        let _ = cr.clip();
        cr.translate(x, y);
        paint_cover(cr, surface, size, size, 1.0);
        let _ = cr.restore();
    } else {
        rounded_rectangle(cr, x, y, size, size, radius);
        cr.set_source_rgba(palette.accent.0, palette.accent.1, palette.accent.2, 1.0);
        let _ = cr.fill();
        draw_text_centered_xy(
            cr,
            initials,
            family,
            pango::Weight::Bold,
            (size * 0.36).max(12.0),
            palette.on_accent,
            center_x,
            center_y,
        );
    }
}

fn rounded_rectangle(cr: &cairo::Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let r = radius.min(width / 2.0).min(height / 2.0).max(0.0);
    cr.new_sub_path();
    cr.arc(x + width - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cr.arc(
        x + width - r,
        y + height - r,
        r,
        0.0,
        std::f64::consts::FRAC_PI_2,
    );
    cr.arc(
        x + r,
        y + height - r,
        r,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cr.arc(
        x + r,
        y + r,
        r,
        std::f64::consts::PI,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cr.close_path();
}

fn draw_frame(
    cr: &cairo::Context,
    width: u32,
    height: u32,
    state: &WaylandState,
    sharp: &cairo::ImageSurface,
    blurred: &cairo::ImageSurface,
) {
    let w = f64::from(width);
    let h = f64::from(height);
    let palette = palette_for(&state.appearance);
    let family = state.appearance.ui_font_family.as_str();

    let _ = cr.set_operator(cairo::Operator::Source);
    cr.set_source_rgb(0.06, 0.06, 0.08);
    let _ = cr.paint();
    let _ = cr.set_operator(cairo::Operator::Over);

    paint_cover(cr, sharp, w, h, 1.0);
    if state.blur_mix > 0.001 {
        paint_cover(cr, blurred, w, h, f64::from(state.blur_mix));
    }

    let idle_scrim = if state.appearance.dark { 0.34 } else { 0.22 };
    let signin_scrim = if state.appearance.dark { 0.24 } else { 0.14 };
    let scrim_alpha = idle_scrim + (signin_scrim - idle_scrim) * f64::from(state.blur_mix);
    if state.appearance.dark {
        cr.set_source_rgba(10.0 / 255.0, 11.0 / 255.0, 15.0 / 255.0, scrim_alpha);
    } else {
        cr.set_source_rgba(1.0, 1.0, 1.0, scrim_alpha);
    }
    let _ = cr.paint();

    let compact = width < 760 || height < 600;
    let margin = (w * 0.045).clamp(22.0, 56.0);

    // Wordmark shared by both stages.
    draw_text_left(
        cr,
        "DELIMA",
        family,
        pango::Weight::Bold,
        if compact { 14.0 } else { 18.0 },
        palette.text,
        margin,
        margin * 0.6,
        None,
    );

    match state.model.stage {
        LockStage::Idle => {
            let clock_px = (h * 0.145).clamp(48.0, 150.0).min(w * 0.16);
            let clock_y = h * 0.30;
            let clock_h = draw_text_centered(
                cr,
                &state.clock_text,
                family,
                pango::Weight::Bold,
                clock_px,
                palette.text,
                w / 2.0,
                clock_y,
                None,
            );
            let date_px = (clock_px * 0.14).clamp(13.0, 22.0);
            let date_y = clock_y + clock_h + 6.0;
            let date_h = draw_text_centered(
                cr,
                &state.date_text,
                family,
                pango::Weight::Medium,
                date_px,
                palette.text,
                w / 2.0,
                date_y,
                None,
            );
            let rule_y = date_y + date_h + 16.0;
            let rule_w = 44.0;
            rounded_rectangle(cr, w / 2.0 - rule_w / 2.0, rule_y, rule_w, 2.0, 1.0);
            cr.set_source_rgba(palette.accent.0, palette.accent.1, palette.accent.2, 1.0);
            let _ = cr.fill();
            draw_text_centered(
                cr,
                "Press any key or click to unlock",
                family,
                pango::Weight::Normal,
                if compact { 12.0 } else { 14.0 },
                palette.text,
                w / 2.0,
                rule_y + 18.0,
                Some(w - margin * 2.0),
            );
        }
        LockStage::SignIn => {
            let card_w = (w * 0.34).clamp(300.0, 420.0).min(w - 32.0);
            let card_h = 348.0_f64.min(h - 24.0).max(280.0);
            let card_x = (w - card_w) / 2.0;
            let card_y = (h - card_h) / 2.0;
            let pad = 26.0;

            rounded_rectangle(cr, card_x, card_y, card_w, card_h, 16.0);
            cr.set_source_rgba(
                palette.card.0,
                palette.card.1,
                palette.card.2,
                palette.card.3,
            );
            let _ = cr.fill_preserve();
            cr.set_source_rgba(palette.border.0, palette.border.1, palette.border.2, 1.0);
            cr.set_line_width(1.0);
            let _ = cr.stroke();

            let center_x = w / 2.0;
            let avatar_cy = card_y + 58.0;
            draw_avatar(
                cr,
                state.avatar.as_ref(),
                &state.initials,
                family,
                center_x,
                avatar_cy,
                56.0,
                12.0,
                &palette,
            );

            let name_y = card_y + 114.0;
            draw_text_centered_xy(
                cr,
                &state.username,
                family,
                pango::Weight::Bold,
                19.0,
                palette.text,
                center_x,
                name_y,
            );

            let inner_x = card_x + pad;
            let inner_w = card_w - pad * 2.0;
            let prompt_y = card_y + 138.0;
            draw_text_left(
                cr,
                "Password",
                family,
                pango::Weight::Medium,
                12.0,
                palette.muted,
                inner_x,
                prompt_y,
                None,
            );

            let field_y = card_y + 160.0;
            let field_h = 42.0;
            rounded_rectangle(cr, inner_x, field_y, inner_w, field_h, 7.0);
            cr.set_source_rgba(
                palette.field.0,
                palette.field.1,
                palette.field.2,
                palette.field.3,
            );
            let _ = cr.fill_preserve();
            let border_color = if state.model.busy {
                palette.border
            } else {
                palette.accent
            };
            cr.set_source_rgba(
                border_color.0,
                border_color.1,
                border_color.2,
                if state.model.busy { 1.0 } else { 0.9 },
            );
            cr.set_line_width(if state.model.busy { 1.0 } else { 2.0 });
            let _ = cr.stroke();

            if state.model.password_len() == 0 {
                draw_text_left(
                    cr,
                    "Enter password",
                    family,
                    pango::Weight::Normal,
                    if compact { 14.0 } else { 16.0 },
                    palette.muted,
                    inner_x + 12.0,
                    field_y + 11.0,
                    Some(inner_w - 24.0),
                );
            } else {
                let dots = "•".repeat(state.model.password_len().min(28));
                draw_text_left(
                    cr,
                    &dots,
                    family,
                    pango::Weight::Normal,
                    18.0,
                    palette.text,
                    inner_x + 12.0,
                    field_y + 10.0,
                    Some(inner_w - 24.0),
                );
            }

            let mut status_y = card_y + 214.0;
            if state.model.busy {
                draw_text_centered(
                    cr,
                    "Checking password…",
                    family,
                    pango::Weight::Normal,
                    12.0,
                    palette.muted,
                    center_x,
                    status_y,
                    Some(inner_w),
                );
                status_y += 18.0;
            }
            if let Some(error) = state.model.error.as_deref() {
                let h = draw_text_centered(
                    cr,
                    error,
                    family,
                    pango::Weight::Medium,
                    12.0,
                    palette.destructive,
                    center_x,
                    status_y,
                    Some(inner_w),
                );
                status_y += h.min(44.0) + 2.0;
            }
            if let Some(info) = state.model.info.as_deref() {
                let h = draw_text_centered(
                    cr,
                    info,
                    family,
                    pango::Weight::Medium,
                    12.0,
                    palette.text,
                    center_x,
                    status_y,
                    Some(inner_w),
                );
                status_y += h.min(44.0) + 2.0;
            }
            if state.caps_lock {
                let _ = status_y;
                draw_text_centered(
                    cr,
                    "Caps Lock is on",
                    family,
                    pango::Weight::Semibold,
                    12.0,
                    palette.destructive,
                    center_x,
                    card_y + 258.0,
                    Some(inner_w),
                );
            }
            draw_text_centered(
                cr,
                "Enter to unlock · Esc to cancel",
                family,
                pango::Weight::Normal,
                11.0,
                palette.muted,
                center_x,
                card_y + card_h - 24.0,
                Some(inner_w),
            );
        }
    }
}

fn render_output(
    state: &mut WaylandState,
    output: &mut OutputState,
    qh: &QueueHandle<WaylandState>,
) -> Result<(), String> {
    let Some(shm) = state.shm.clone() else {
        return Ok(());
    };
    let Some(surface) = output.surface.as_mut() else {
        return Ok(());
    };
    let Some((width, height)) = surface.configured else {
        return Ok(());
    };
    if width == 0 || height == 0 || !surface.needs_render {
        return Ok(());
    }
    if surface.frame_size != (width, height) || surface.shm_pool.is_none() {
        surface.allocate(&shm, qh, width, height)?;
    }
    let Some(slot_index) =
        (0..2).find(|&index| surface.slots[index].as_ref().is_some_and(|slot| !slot.busy))
    else {
        return Ok(());
    };
    let (sharp, blurred) = state.wallpaper.surfaces_for(width, height);
    let (offset, buffer_proxy) = {
        let slot = surface.slots[slot_index]
            .as_ref()
            .ok_or_else(|| "missing shm slot".to_string())?;
        (slot.offset, slot.buffer.clone())
    };
    {
        let frame = surface
            .frame
            .as_ref()
            .ok_or_else(|| "missing frame surface".to_string())?;
        let context = cairo::Context::new(frame)
            .map_err(|error| format!("could not create cairo context: {error:?}"))?;
        draw_frame(&context, width, height, state, &sharp, &blurred);
        drop(context);
        let file = surface
            .shm_file
            .as_ref()
            .ok_or_else(|| "missing shm file".to_string())?;
        let mut write_error: Option<std::io::Error> = None;
        frame
            .with_data(|data| {
                if let Err(error) = file.write_all_at(data, offset as u64) {
                    write_error = Some(error);
                }
            })
            .map_err(|error| format!("could not flush cairo frame: {error:?}"))?;
        if let Some(error) = write_error {
            return Err(format!("could not write shm frame: {error}"));
        }
    }
    surface.surface.attach(Some(&buffer_proxy), 0, 0);
    surface.surface.damage(0, 0, width as i32, height as i32);
    surface.surface.commit();
    if let Some(slot) = surface.slots[slot_index].as_mut() {
        slot.busy = true;
    }
    surface.needs_render = false;
    Ok(())
}

fn render_all(state: &mut WaylandState, qh: &QueueHandle<WaylandState>) -> Result<(), String> {
    let keys: Vec<u32> = state.outputs.keys().copied().collect();
    for key in keys {
        let Some(mut output) = state.outputs.remove(&key) else {
            continue;
        };
        let result = render_output(state, &mut output, qh);
        state.outputs.insert(key, output);
        result?;
    }
    Ok(())
}

/// Runs the production `ext-session-lock-v1` locker.
pub fn run_lock(
    explicit_config: Option<&Path>,
    explicit_control_socket: Option<&Path>,
) -> Result<(), String> {
    let appearance = LockAppearance::load(explicit_config);
    let wallpaper_source = appearance
        .wallpaper
        .as_deref()
        .and_then(RgbaImage::from_path);
    let accent_rgb = (
        appearance.accent.r,
        appearance.accent.g,
        appearance.accent.b,
    );
    let gradient = wallpaper::gradient_image(640, 400, appearance.dark, accent_rgb);
    let wallpaper = WallpaperCache::new(wallpaper_source, gradient);
    let username = current_username();
    let initials = initials_for(&username);
    let avatar = resolve_current_user_avatar(&username).and_then(|path| load_avatar_surface(&path));
    let keyring_socket = keyring_socket_path(explicit_control_socket);

    let conn = Connection::connect_to_env()
        .map_err(|error| format!("could not connect to Wayland display: {error}"))?;
    let mut queue: EventQueue<WaylandState> = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let state = WaylandState {
        compositor: None,
        shm: None,
        seat: None,
        keyboard: None,
        pointer: None,
        touch: None,
        manager: None,
        lock: None,
        outputs: HashMap::new(),
        locked: false,
        finished: false,
        pending_unlock: false,
        unlock_sent: false,
        model: LockModel::new(),
        auth_rx: None,
        keyring_done_rx: None,
        verify_mode: VerifyMode::UnixChkpwd {
            username: username.clone(),
            keyring_socket,
        },
        appearance,
        username,
        initials,
        avatar,
        xkb_context: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
        keymap: None,
        xkb_state: None,
        caps_lock: false,
        wallpaper,
        blur_mix: 0.0,
        blur_from: 0.0,
        blur_to: 0.0,
        blur_started: None,
        clock_text: "--:--".to_string(),
        date_text: String::new(),
        last_clock: String::new(),
        next_clock_check: Instant::now(),
    };
    let mut state = state;

    // Initial registry roundtrip: collect outputs and globals.
    queue
        .roundtrip(&mut state)
        .map_err(|error| format!("Wayland registry roundtrip failed: {error}"))?;
    // Deliver wl_seat::Capabilities and send get_keyboard/get_pointer/get_touch
    // before locking, so input devices exist before the first lock frame.
    if state.seat.is_some() {
        queue
            .roundtrip(&mut state)
            .map_err(|error| format!("Wayland seat roundtrip failed: {error}"))?;
    }
    let manager = state
        .manager
        .clone()
        .ok_or_else(|| "compositor does not advertise ext_session_lock_manager_v1".to_string())?;
    if state.compositor.is_none() || state.shm.is_none() {
        return Err("compositor is missing wl_compositor or wl_shm".to_string());
    }
    if state.outputs.is_empty() {
        return Err("compositor reports no active outputs".to_string());
    }
    let lock = manager.lock(&qh, ());
    state.lock = Some(lock);
    state.ensure_lock_surfaces(&qh);
    queue
        .roundtrip(&mut state)
        .map_err(|error| format!("Wayland lock roundtrip failed: {error}"))?;
    if state.finished {
        return Err(
            "session lock was refused (another locker is active or permission denied)".to_string(),
        );
    }
    if state.locked {
        // Extremely fast compositor; normal path receives Locked after the first frame.
    }

    loop {
        queue
            .dispatch_pending(&mut state)
            .map_err(|error| format!("Wayland dispatch failed: {error}"))?;
        if let Some(guard) = queue.prepare_read() {
            match guard.read() {
                Ok(_) => {
                    queue
                        .dispatch_pending(&mut state)
                        .map_err(|error| format!("Wayland dispatch failed: {error}"))?;
                }
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(format!("Wayland read failed: {error}")),
            }
        }

        if state.finished && !state.unlock_sent {
            return Err("session lock was finished by the compositor".to_string());
        }
        state.ensure_lock_surfaces(&qh);
        state.poll_auth();

        if state.pending_unlock && state.locked && !state.unlock_sent {
            if let Some(lock) = state.lock.as_ref() {
                lock.unlock_and_destroy();
            }
            state.unlock_sent = true;
            let _ = queue.roundtrip(&mut state);
            if let Some(done) = state.keyring_done_rx.take() {
                let _ = done.recv_timeout(KEYRING_WAIT_AFTER_UNLOCK);
            }
            return Ok(());
        }

        if state.next_clock_check <= Instant::now() {
            state.next_clock_check = Instant::now() + Duration::from_millis(400);
            let now = glib::DateTime::now_local().or_else(|_| glib::DateTime::now_utc());
            if let Ok(datetime) = now {
                let (clock, date) =
                    ui::format_clock_and_date(&datetime, state.appearance.clock_24h);
                if state.last_clock != clock {
                    state.last_clock = clock.clone();
                    state.mark_all_dirty();
                }
                state.clock_text = clock;
                state.date_text = date;
            }
        }
        if state.update_blur() {
            state.mark_all_dirty();
        }
        render_all(&mut state, &qh)?;
        conn.flush()
            .map_err(|error| format!("Wayland flush failed: {error}"))?;
        std::thread::sleep(Duration::from_millis(16));
    }
}

// ---------------------------------------------------------------------------
// Safe GTK preview UI
// ---------------------------------------------------------------------------

fn install_preview_css() {
    crate::ui::install_greeter_css();
}

/// Runs the safe preview window: no `ext-session-lock-v1` request is made and
/// any password except `"wrong"` simulates a successful unlock.
pub fn run_preview(explicit_config: Option<&Path>) -> glib::ExitCode {
    if let Err(error) = gtk::init() {
        eprintln!("delima-lock: failed to initialize GTK: {error}");
        return glib::ExitCode::FAILURE;
    }
    let greeter = config::load_effective(explicit_config);
    let appearance_path = tupai::appearance_path();
    let mut initial_appearance = if appearance_path.is_file() {
        tupai::load_appearance(&appearance_path)
    } else {
        greeter.to_appearance()
    };
    initial_appearance.color_scheme = config::resolve_color_scheme(initial_appearance.color_scheme);
    let runtime_appearance = std::env::temp_dir().join(format!(
        "delima-lock-preview-appearance-{}.conf",
        std::process::id()
    ));
    let _ = tupai::save_appearance(&runtime_appearance, initial_appearance);
    let _theme = ThemeManager::install_with_path(runtime_appearance.clone());
    install_preview_css();

    let app = Application::builder()
        .application_id(PREVIEW_APP_ID)
        .build();
    let config_path = explicit_config.map(Path::to_path_buf);
    app.connect_activate(move |application| {
        let appearance = LockAppearance::load(config_path.as_deref());
        let username = current_username();
        let initials = initials_for(&username);
        let window = ApplicationWindow::builder()
            .application(application)
            .title("DELIMA Lock Preview")
            .decorated(false)
            .build();
        window.add_css_class("delima-native");
        window.add_css_class("delima-greeter-window");
        window.set_default_size(1100, 680);

        let overlay = Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        let palette_class = if appearance.dark { "dark" } else { "light" };

        let backdrop = GtkBox::new(Orientation::Vertical, 0);
        backdrop.add_css_class("delima-greeter-backdrop");
        backdrop.add_css_class(palette_class);
        backdrop.set_hexpand(true);
        backdrop.set_vexpand(true);
        overlay.set_child(Some(&backdrop));

        let source = appearance
            .wallpaper
            .as_deref()
            .and_then(RgbaImage::from_path);
        let (wallpaper_stack, _blurred_picture, _) =
            wallpaper::build_stacked_pictures(source.as_ref(), appearance.animates);
        overlay.add_overlay(&wallpaper_stack);

        let scrim = GtkBox::new(Orientation::Vertical, 0);
        scrim.add_css_class("delima-greeter-scrim");
        scrim.add_css_class(palette_class);
        scrim.add_css_class("delima-greeter-scrim-idle");
        scrim.set_hexpand(true);
        scrim.set_vexpand(true);
        scrim.set_can_target(false);
        overlay.add_overlay(&scrim);

        let root = GtkBox::new(Orientation::Vertical, 0);
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.set_margin_top(18);
        root.set_margin_bottom(18);
        root.set_margin_start(20);
        root.set_margin_end(20);

        let wordmark = Label::new(Some("DELIMA"));
        wordmark.add_css_class("delima-greeter-wordmark");
        wordmark.set_halign(Align::Start);
        root.append(&wordmark);

        let stage_stack = Stack::new();
        stage_stack.set_hexpand(true);
        stage_stack.set_vexpand(true);
        stage_stack.set_hhomogeneous(true);
        stage_stack.set_vhomogeneous(true);
        stage_stack.set_transition_type(if appearance.animates {
            StackTransitionType::Crossfade
        } else {
            StackTransitionType::None
        });
        stage_stack.set_transition_duration(if appearance.animates { 140 } else { 0 });

        // Idle page.
        let idle_page = GtkBox::new(Orientation::Vertical, 6);
        idle_page.add_css_class("delima-greeter-idle");
        idle_page.add_css_class(palette_class);
        idle_page.set_hexpand(true);
        idle_page.set_vexpand(true);
        let idle_center = GtkBox::new(Orientation::Vertical, 6);
        idle_center.set_hexpand(true);
        idle_center.set_vexpand(true);
        idle_center.set_halign(Align::Fill);
        idle_center.set_valign(Align::Center);
        let idle_clock = Label::new(None);
        idle_clock.add_css_class("delima-greeter-idle-clock");
        idle_clock.set_halign(Align::Center);
        let idle_date = Label::new(None);
        idle_date.add_css_class("delima-greeter-idle-date");
        idle_date.set_halign(Align::Center);
        let idle_rule = GtkBox::new(Orientation::Horizontal, 0);
        idle_rule.add_css_class("delima-greeter-idle-rule");
        idle_rule.set_halign(Align::Center);
        let idle_hint = Label::new(Some("Press any key or click to unlock"));
        idle_hint.add_css_class("delima-greeter-idle-hint");
        idle_hint.set_halign(Align::Center);
        let preview_hint = Label::new(Some("Preview Mode · no session lock is taken"));
        preview_hint.add_css_class("delima-greeter-preview-pill");
        preview_hint.set_halign(Align::Center);
        idle_center.append(&idle_clock);
        idle_center.append(&idle_date);
        idle_center.append(&idle_rule);
        idle_center.append(&idle_hint);
        idle_center.append(&preview_hint);
        idle_page.append(&idle_center);

        // Sign-in page.
        let signin_page = GtkBox::new(Orientation::Vertical, 0);
        signin_page.set_hexpand(true);
        signin_page.set_vexpand(true);
        let card_host = GtkBox::new(Orientation::Vertical, 0);
        card_host.set_hexpand(true);
        card_host.set_vexpand(true);
        card_host.set_halign(Align::Center);
        card_host.set_valign(Align::Center);
        let card = GtkBox::new(Orientation::Vertical, 10);
        card.add_css_class("delima-greeter-card");
        card.add_css_class("delima-greeter-lock-card");
        card.set_halign(Align::Center);

        let avatar_path = resolve_current_user_avatar(&username);
        let avatar = ui::build_avatar_widget(
            avatar_path.as_deref(),
            &initials,
            64,
            "delima-greeter-avatar",
            "delima-greeter-avatar-frame",
        );
        card.append(&avatar);

        let username_title = Label::new(Some(&username));
        username_title.add_css_class("delima-greeter-username-title");
        username_title.set_halign(Align::Center);
        card.append(&username_title);

        let prompt = Label::new(Some("Password"));
        prompt.add_css_class("delima-greeter-hint");
        prompt.set_halign(Align::Start);
        card.append(&prompt);

        let password_entry = PasswordEntry::new();
        password_entry.add_css_class("delima-greeter-lock-password");
        password_entry.set_placeholder_text(Some("Enter password"));
        card.append(&password_entry);

        let status = Label::new(None);
        status.add_css_class("delima-greeter-banner");
        status.set_halign(Align::Fill);
        status.set_wrap(true);
        status.set_visible(false);
        card.append(&status);

        let capslock = Label::new(Some("Caps Lock is on"));
        capslock.add_css_class("delima-greeter-capslock");
        capslock.set_halign(Align::Center);
        capslock.set_visible(false);
        card.append(&capslock);

        let hint = Label::new(Some("Preview: any password except “wrong” unlocks."));
        hint.add_css_class("delima-greeter-hint");
        hint.set_halign(Align::Center);
        hint.set_wrap(true);
        card.append(&hint);

        let back_button = Button::with_label("Back to clock");
        back_button.set_halign(Align::Center);
        card.append(&back_button);

        card_host.append(&card);
        signin_page.append(&card_host);

        stage_stack.add_named(&idle_page, Some("idle"));
        stage_stack.add_named(&signin_page, Some("signin"));
        stage_stack.set_visible_child_name("idle");
        root.append(&stage_stack);
        overlay.add_overlay(&root);
        window.set_child(Some(&overlay));

        let clock_24h = appearance.clock_24h;
        let update_clock = {
            let idle_clock = idle_clock.clone();
            let idle_date = idle_date.clone();
            move || {
                let now = glib::DateTime::now_local().or_else(|_| glib::DateTime::now_utc());
                if let Ok(datetime) = now {
                    let (clock, date) = ui::format_clock_and_date(&datetime, clock_24h);
                    idle_clock.set_label(&clock);
                    idle_date.set_label(&date);
                }
            }
        };
        update_clock();
        {
            let update_clock = update_clock.clone();
            glib::timeout_add_seconds_local(1, move || {
                update_clock();
                glib::ControlFlow::Continue
            });
        }

        let set_status = {
            let status = status.clone();
            Rc::new(move |message: Option<(&str, bool)>| {
                if let Some((text, is_error)) = message {
                    status.set_label(text);
                    if is_error {
                        status.remove_css_class("info");
                        status.add_css_class("error");
                    } else {
                        status.remove_css_class("error");
                        status.add_css_class("info");
                    }
                    status.set_visible(true);
                } else {
                    status.set_visible(false);
                }
            })
        };

        let back_to_idle: Rc<dyn Fn()> = {
            let stage_stack = stage_stack.clone();
            let wallpaper_stack = wallpaper_stack.clone();
            let scrim = scrim.clone();
            let password_entry = password_entry.clone();
            let set_status = set_status.clone();
            Rc::new(move || {
                password_entry.set_text("");
                set_status(None);
                scrim.add_css_class("delima-greeter-scrim-idle");
                wallpaper_stack.set_visible_child_name("sharp");
                stage_stack.set_visible_child_name("idle");
            })
        };

        let enter_sign_in: Rc<dyn Fn()> = {
            let stage_stack = stage_stack.clone();
            let wallpaper_stack = wallpaper_stack.clone();
            let scrim = scrim.clone();
            let password_entry = password_entry.clone();
            Rc::new(move || {
                scrim.remove_css_class("delima-greeter-scrim-idle");
                wallpaper_stack.set_visible_child_name("blurred");
                stage_stack.set_visible_child_name("signin");
                password_entry.grab_focus();
            })
        };

        {
            let enter_sign_in = enter_sign_in.clone();
            let gesture = GestureClick::new();
            gesture.set_button(1);
            gesture.connect_pressed(move |_, _, _, _| enter_sign_in());
            idle_page.add_controller(gesture);
        }
        {
            let back_to_idle = back_to_idle.clone();
            back_button.connect_clicked(move |_| back_to_idle());
        }
        {
            let set_status = set_status.clone();
            password_entry.connect_activate(move |entry| {
                let text = entry.text();
                let mut bytes = text.into_bytes();
                let message = if bytes.is_empty() {
                    Some(("Enter your password.".to_string(), true))
                } else if bytes.as_slice() == b"wrong" {
                    Some((
                        "Authentication failed (preview: enter any password except 'wrong')"
                            .to_string(),
                        true,
                    ))
                } else {
                    zeroize_bytes(&mut bytes);
                    entry.set_text("");
                    set_status(Some((
                        "Preview unlocked — session would unlock now.",
                        false,
                    )));
                    return;
                };
                zeroize_bytes(&mut bytes);
                if let Some((text, is_error)) = message {
                    entry.set_text("");
                    set_status(Some((text.as_str(), is_error)));
                    entry.grab_focus();
                }
            });
        }
        {
            let back_to_idle = back_to_idle.clone();
            let enter_sign_in = enter_sign_in.clone();
            let stage_stack = stage_stack.clone();
            let capslock = capslock.clone();
            let app = application.clone();
            let controller = gtk::EventControllerKey::new();
            controller.set_propagation_phase(gtk::PropagationPhase::Capture);
            controller.connect_modifiers(move |_, modifiers| {
                capslock.set_visible(modifiers.contains(gdk::ModifierType::LOCK_MASK));
                glib::Propagation::Proceed
            });
            controller.connect_key_pressed(move |_, key, _, _| {
                let on_idle = stage_stack.visible_child_name().as_deref() == Some("idle");
                if on_idle {
                    if key == gdk::Key::Escape {
                        app.quit();
                        return glib::Propagation::Stop;
                    }
                    if crate::ui::is_modifier_key(key) {
                        return glib::Propagation::Proceed;
                    }
                    enter_sign_in();
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Escape {
                    back_to_idle();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            window.add_controller(controller);
        }

        window.present();
    });

    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "delima-lock".to_string());
    let exit = app.run_with_args(&[program]);
    let _ = std::fs::remove_file(&runtime_appearance);
    exit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_verifier_never_places_password_in_argv() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "delima-lock-auth-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let args_file = dir.join("argv.txt");
        let helper = dir.join("helper.sh");
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 7\n",
                args_file.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&helper).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&helper, perms).unwrap();
        }
        let ok = verify_password_with(&helper, "alice", b"super-secret").unwrap();
        assert!(!ok);
        let argv = std::fs::read_to_string(&args_file).unwrap();
        assert_eq!(argv, "alice\nnullok\n");
        assert!(!argv.contains("super-secret"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verifier_status_zero_is_success_and_nonzero_is_failure() {
        assert!(verify_password_with(Path::new("/bin/true"), "alice", b"pw").unwrap());
        assert!(!verify_password_with(Path::new("/bin/false"), "alice", b"pw").unwrap());
    }

    #[test]
    fn model_requires_sign_in_and_clears_password_on_submit() {
        let mut model = LockModel::new();
        assert_eq!(model.stage, LockStage::Idle);
        assert!(model.submit().is_none());
        model.enter_sign_in();
        assert_eq!(model.stage, LockStage::SignIn);
        assert!(model.submit().is_none());
        assert!(model.error.is_some());
        model.push_char('h');
        model.push_char('i');
        assert_eq!(model.password_len(), 2);
        model.backspace();
        assert_eq!(model.password_len(), 1);
        let secret = model.submit().expect("secret");
        assert_eq!(secret.as_slice(), b"h");
        assert!(model.busy);
        assert_eq!(model.password_len(), 0);
        model.finish_failure("bad".to_string());
        assert!(!model.busy);
        assert_eq!(model.error.as_deref(), Some("bad"));
    }

    #[test]
    fn username_lookup_matches_uid() {
        let passwd =
            "root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000:Alice:/home/alice:/bin/zsh\n";
        assert_eq!(username_for_uid(1000, passwd).as_deref(), Some("alice"));
        assert_eq!(username_for_uid(0, passwd).as_deref(), Some("root"));
        assert_eq!(username_for_uid(4242, passwd), None);
    }

    #[test]
    fn keyring_unlock_frames_passphrase_and_reads_status() {
        use std::os::unix::net::UnixListener;
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let socket_path = std::env::temp_dir().join(format!(
            "delima-lock-keyring-{}-{unique}.sock",
            std::process::id()
        ));
        let listener = UnixListener::bind(&socket_path).expect("bind");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut header = [0u8; 9];
            stream.read_exact(&mut header).expect("header");
            assert_eq!(&header[..4], b"CKQ1");
            assert_eq!(header[4], 1);
            let payload_len =
                u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
            let mut payload = vec![0u8; payload_len];
            stream.read_exact(&mut payload).expect("payload");
            let pass_len =
                u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
            assert_eq!(&payload[4..4 + pass_len], b"secret");
            stream
                .write_all(b"CKR1\x00\x09\x00\x00\x00unlocked!")
                .unwrap();
        });
        assert!(unlock_keyring(&socket_path, b"secret"));
        server.join().unwrap();
        let _ = std::fs::remove_file(&socket_path);
        assert!(!unlock_keyring(&socket_path, b"secret"));
    }

    #[test]
    fn preview_auth_rejects_wrong_and_empty_but_accepts_other_passwords() {
        for (password, expected_success) in [("wrong", false), ("", false), ("anything", true)] {
            let secret = SecretBytes::new(password.as_bytes().to_vec());
            let (result_rx, done_rx) = spawn_auth(VerifyMode::Preview, secret);
            let result = result_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                matches!(result, AuthResult::Success),
                expected_success,
                "preview password {password:?}"
            );
            done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }

    #[test]
    fn secret_bytes_pop_handles_multibyte_chars_and_clear() {
        let mut secret = SecretBytes::default();
        secret.push_char('a');
        secret.push_char('é');
        assert_eq!(secret.as_slice(), "aé".as_bytes());
        secret.pop_char();
        assert_eq!(secret.as_slice(), b"a");
        secret.clear();
        assert!(secret.is_empty());
    }

    #[test]
    fn read_keymap_fd_reads_from_offset_zero_and_decodes_keypress() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let source = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("default xkb keymap");
        let keymap_text = source.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        assert!(!keymap_text.is_empty());

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "delima-lock-keymap-{}-{unique}.xkb",
            std::process::id()
        ));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create keymap file");
        file.write_all(keymap_text.as_bytes()).expect("write keymap");
        file.write_all(&[0]).expect("write trailing nul");
        // Leave the file cursor at EOF, matching Smithay's wl_keyboard < v7 fd.
        let size = keymap_text.len() as u32 + 1;
        let fd = OwnedFd::from(file);

        let (keymap, xkb_state) =
            read_keymap_fd(fd, size, &context).expect("keymap from EOF-positioned fd");
        assert_eq!(
            keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1),
            keymap_text
        );

        // Linux evdev KEY_A is code 30; xkb adds the 8-keycode offset.
        let code = xkb::Keycode::new(30 + 8);
        assert_eq!(xkb_state.key_get_one_sym(code).raw(), xkb::keysyms::KEY_a);
        let text = xkb_state.key_get_utf8(code);
        assert_eq!(text, "a");

        let mut model = LockModel::new();
        model.enter_sign_in();
        for ch in text.chars() {
            if !ch.is_control() {
                model.push_char(ch);
            }
        }
        assert_eq!(model.password_len(), 1);
        assert_eq!(model.stage, LockStage::SignIn);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn draw_avatar_paints_rounded_square_image_and_clips_corners() {
        let mut source = RgbaImage::new(32, 32);
        for chunk in source.pixels.chunks_exact_mut(4) {
            chunk.copy_from_slice(&[255, 0, 0, 255]);
        }
        let avatar = rgba_to_cairo_surface(&source).expect("avatar surface");
        let destination =
            cairo::ImageSurface::create(cairo::Format::ARgb32, 64, 64).expect("destination");
        let cr = cairo::Context::new(&destination).expect("context");
        cr.set_source_rgb(1.0, 1.0, 1.0);
        let _ = cr.paint();
        let appearance = LockAppearance {
            dark: true,
            accent: AccentColor::DELIMA,
            clock_24h: false,
            ui_font_family: "Inter".to_string(),
            ui_font_size: 10,
            animates: false,
            wallpaper: None,
        };
        let palette = palette_for(&appearance);
        draw_avatar(
            &cr,
            Some(&avatar),
            "AE",
            "Inter",
            32.0,
            32.0,
            56.0,
            12.0,
            &palette,
        );
        drop(cr);
        destination
            .with_data(|data| {
                let pixel = |x: usize, y: usize| {
                    let offset = (y * 64 + x) * 4;
                    [
                        data[offset],
                        data[offset + 1],
                        data[offset + 2],
                        data[offset + 3],
                    ]
                };
                let center = pixel(32, 32);
                assert!(
                    center[2] > 200 && center[0] < 40 && center[1] < 40,
                    "center must show the red avatar image: {center:?}"
                );
                let corner = pixel(4, 4);
                assert!(
                    corner[0] > 200 && corner[1] > 200 && corner[2] > 200,
                    "rounded corner must stay clipped/transparent: {corner:?}"
                );
            })
            .expect("read destination");
    }

    #[test]
    fn paint_cover_maps_source_pixels_with_inverse_matrix() {
        let mut source = RgbaImage::new(2, 1);
        source.pixels[0..4].copy_from_slice(&[255, 0, 0, 255]);
        source.pixels[4..8].copy_from_slice(&[0, 0, 255, 255]);
        let source_surface = rgba_to_cairo_surface(&source).expect("source surface");
        let destination =
            cairo::ImageSurface::create(cairo::Format::ARgb32, 80, 40).expect("destination");
        let cr = cairo::Context::new(&destination).expect("context");
        paint_cover(&cr, &source_surface, 80.0, 40.0, 1.0);
        drop(cr);
        destination
            .with_data(|data| {
                let pixel = |x: usize, y: usize| {
                    let offset = (y * 80 + x) * 4;
                    [
                        data[offset],
                        data[offset + 1],
                        data[offset + 2],
                        data[offset + 3],
                    ]
                };
                let left = pixel(10, 20);
                let right = pixel(70, 20);
                assert!(
                    left[2] > 200 && left[0] < 40,
                    "left should be red: {left:?}"
                );
                assert!(
                    right[0] > 200 && right[2] < 40,
                    "right should be blue: {right:?}"
                );
            })
            .expect("read destination");
    }
}
