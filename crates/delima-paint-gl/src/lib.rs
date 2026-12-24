#![allow(non_snake_case)]

//! Thin safe wrapper around the GL symbols GTK4 already links.
//!
//! GTK4 links `libepoxy`, so Paint does not need its own loader. This crate is
//! the single `unsafe` boundary for the paint canvas's GPU path: it exposes
//! the handful of GL entry points the canvas calls with typed signatures and
//! no raw pointers crossing the API. The workspace forbids `unsafe_code`, so
//! this crate is excluded from the workspace and inherits no lints, exactly
//! like `delima-gst-ffi`.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{CStr, c_char, c_void};

pub const GL_FRAGMENT_SHADER: u32 = 0x8B30;
pub const GL_VERTEX_SHADER: u32 = 0x8B31;
pub const GL_COMPILE_STATUS: u32 = 0x8B81;
pub const GL_LINK_STATUS: u32 = 0x8B82;
pub const GL_TEXTURE_2D: u32 = 0x0DE1;
pub const GL_TEXTURE0: u32 = 0x84C0;
pub const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
pub const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
pub const GL_TEXTURE_WRAP_S: u32 = 0x2802;
pub const GL_TEXTURE_WRAP_T: u32 = 0x2803;
pub const GL_LINEAR: u32 = 0x2601;
pub const GL_NEAREST: u32 = 0x2600;
pub const GL_CLAMP_TO_EDGE: u32 = 0x812F;
pub const GL_RGBA: u32 = 0x1908;
pub const GL_RGBA8: u32 = 0x8058;
pub const GL_UNSIGNED_BYTE: u32 = 0x1401;
pub const GL_ARRAY_BUFFER: u32 = 0x8892;
pub const GL_DYNAMIC_DRAW: u32 = 0x88E8;
pub const GL_FLOAT: u32 = 0x1406;
pub const GL_FALSE: u8 = 0;
pub const GL_TRIANGLE_FAN: u32 = 0x0006;
pub const GL_BLEND: u32 = 0x0BE2;
pub const GL_SRC_ALPHA: u32 = 0x0302;
pub const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
pub const GL_COLOR_BUFFER_BIT: u32 = 0x00004000;
pub const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
pub const GL_TEXTURE_BINDING_2D: u32 = 0x8069;
pub const GL_ARRAY_BUFFER_BINDING: u32 = 0x8894;
pub const GL_VERTEX_ARRAY_BINDING: u32 = 0x85B5;
pub const GL_VERSION: u32 = 0x1F02;

type GlClear = unsafe extern "C" fn(u32);
type GlClearColor = unsafe extern "C" fn(f32, f32, f32, f32);
type GlViewport = unsafe extern "C" fn(i32, i32, i32, i32);
type GlCreateShader = unsafe extern "C" fn(u32) -> u32;
type GlShaderSource = unsafe extern "C" fn(u32, i32, *const *const c_char, *const i32);
type GlCompileShader = unsafe extern "C" fn(u32);
type GlGetShaderiv = unsafe extern "C" fn(u32, u32, *mut i32);
type GlGetShaderInfoLog = unsafe extern "C" fn(u32, i32, *mut i32, *mut c_char);
type GlDeleteShader = unsafe extern "C" fn(u32);
type GlCreateProgram = unsafe extern "C" fn() -> u32;
type GlAttachShader = unsafe extern "C" fn(u32, u32);
type GlBindAttribLocation = unsafe extern "C" fn(u32, u32, *const c_char);
type GlLinkProgram = unsafe extern "C" fn(u32);
type GlGetProgramiv = unsafe extern "C" fn(u32, u32, *mut i32);
type GlGetProgramInfoLog = unsafe extern "C" fn(u32, i32, *mut i32, *mut c_char);
type GlDeleteProgram = unsafe extern "C" fn(u32);
type GlUseProgram = unsafe extern "C" fn(u32);
type GlGetUniformLocation = unsafe extern "C" fn(u32, *const c_char) -> i32;
type GlUniform1i = unsafe extern "C" fn(i32, i32);
type GlUniform2f = unsafe extern "C" fn(i32, f32, f32);
type GlUniform3f = unsafe extern "C" fn(i32, f32, f32, f32);
type GlUniform4f = unsafe extern "C" fn(i32, f32, f32, f32, f32);
type GlUniform1f = unsafe extern "C" fn(i32, f32);
type GlUniformMatrix3fv = unsafe extern "C" fn(i32, i32, u8, *const f32);
type GlGenTextures = unsafe extern "C" fn(i32, *mut u32);
type GlDeleteTextures = unsafe extern "C" fn(i32, *const u32);
type GlDeleteBuffers = unsafe extern "C" fn(i32, *const u32);
type GlDeleteVertexArrays = unsafe extern "C" fn(i32, *const u32);
type GlBindTexture = unsafe extern "C" fn(u32, u32);
type GlTexParameteri = unsafe extern "C" fn(u32, u32, i32);
type GlTexImage2D =
    unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
type GlTexSubImage2D = unsafe extern "C" fn(
    u32,
    i32,
    i32,
    i32,
    i32,
    i32,
    u32,
    u32,
    *const c_void,
);
type GlActiveTexture = unsafe extern "C" fn(u32);
type GlPixelStorei = unsafe extern "C" fn(u32, i32);
type GlGenVertexArrays = unsafe extern "C" fn(i32, *mut u32);
type GlBindVertexArray = unsafe extern "C" fn(u32);
type GlGenBuffers = unsafe extern "C" fn(i32, *mut u32);
type GlBindBuffer = unsafe extern "C" fn(u32, u32);
type GlBufferData = unsafe extern "C" fn(u32, isize, *const c_void, u32);
type GlBufferSubData = unsafe extern "C" fn(u32, isize, isize, *const c_void);
type GlEnableVertexAttribArray = unsafe extern "C" fn(u32);
type GlVertexAttribPointer =
    unsafe extern "C" fn(u32, i32, u32, u8, i32, *const c_void);
type GlDrawArrays = unsafe extern "C" fn(u32, i32, i32);
type GlEnable = unsafe extern "C" fn(u32);
type GlDisable = unsafe extern "C" fn(u32);
type GlBlendFunc = unsafe extern "C" fn(u32, u32);
type GlGetIntegerv = unsafe extern "C" fn(u32, *mut i32);
type GlGetString = unsafe extern "C" fn(u32) -> *const u8;
type GlGetError = unsafe extern "C" fn() -> u32;

/// Resolves one `epoxy_gl*` slot. Every `epoxy_gl*` symbol in libepoxy is a
/// function-pointer slot, lazily filled on first use.
macro_rules! epoxy_proc {
    ($name:ident, $ty:ty) => {
        fn $name() -> Option<$ty> {
            #[link(name = "epoxy")]
            unsafe extern "C" {
                #[link_name = concat!("epoxy_", stringify!($name))]
                static SLOT: *const c_void;
            }
            // SAFETY: libepoxy stores a function pointer in each slot after
            // loading the GL library; reading the slot value is a pointer read.
            let raw = unsafe { SLOT };
            if raw.is_null() {
                None
            } else {
                // SAFETY: the slot holds a function pointer of the matching
                // signature for the GL entry point it is named after.
                Some(unsafe { std::mem::transmute::<*const c_void, $ty>(raw) })
            }
        }
    };
}

epoxy_proc!(glClear, GlClear);
epoxy_proc!(glClearColor, GlClearColor);
epoxy_proc!(glViewport, GlViewport);
epoxy_proc!(glCreateShader, GlCreateShader);
epoxy_proc!(glShaderSource, GlShaderSource);
epoxy_proc!(glCompileShader, GlCompileShader);
epoxy_proc!(glGetShaderiv, GlGetShaderiv);
epoxy_proc!(glGetShaderInfoLog, GlGetShaderInfoLog);
epoxy_proc!(glDeleteShader, GlDeleteShader);
epoxy_proc!(glCreateProgram, GlCreateProgram);
epoxy_proc!(glAttachShader, GlAttachShader);
epoxy_proc!(glBindAttribLocation, GlBindAttribLocation);
epoxy_proc!(glLinkProgram, GlLinkProgram);
epoxy_proc!(glGetProgramiv, GlGetProgramiv);
epoxy_proc!(glGetProgramInfoLog, GlGetProgramInfoLog);
epoxy_proc!(glDeleteProgram, GlDeleteProgram);
epoxy_proc!(glUseProgram, GlUseProgram);
epoxy_proc!(glGetUniformLocation, GlGetUniformLocation);
epoxy_proc!(glUniform1i, GlUniform1i);
epoxy_proc!(glUniform2f, GlUniform2f);
epoxy_proc!(glUniform3f, GlUniform3f);
epoxy_proc!(glUniform4f, GlUniform4f);
epoxy_proc!(glUniform1f, GlUniform1f);
epoxy_proc!(glUniformMatrix3fv, GlUniformMatrix3fv);
epoxy_proc!(glGenTextures, GlGenTextures);
epoxy_proc!(glDeleteTextures, GlDeleteTextures);
epoxy_proc!(glDeleteBuffers, GlDeleteBuffers);
epoxy_proc!(glDeleteVertexArrays, GlDeleteVertexArrays);
epoxy_proc!(glBindTexture, GlBindTexture);
epoxy_proc!(glTexParameteri, GlTexParameteri);
epoxy_proc!(glTexImage2D, GlTexImage2D);
epoxy_proc!(glTexSubImage2D, GlTexSubImage2D);
epoxy_proc!(glActiveTexture, GlActiveTexture);
epoxy_proc!(glPixelStorei, GlPixelStorei);
epoxy_proc!(glGenVertexArrays, GlGenVertexArrays);
epoxy_proc!(glBindVertexArray, GlBindVertexArray);
epoxy_proc!(glGenBuffers, GlGenBuffers);
epoxy_proc!(glBindBuffer, GlBindBuffer);
epoxy_proc!(glBufferData, GlBufferData);
epoxy_proc!(glBufferSubData, GlBufferSubData);
epoxy_proc!(glEnableVertexAttribArray, GlEnableVertexAttribArray);
epoxy_proc!(glVertexAttribPointer, GlVertexAttribPointer);
epoxy_proc!(glDrawArrays, GlDrawArrays);
epoxy_proc!(glEnable, GlEnable);
epoxy_proc!(glDisable, GlDisable);
epoxy_proc!(glBlendFunc, GlBlendFunc);
epoxy_proc!(glGetIntegerv, GlGetIntegerv);
epoxy_proc!(glGetString, GlGetString);
epoxy_proc!(glGetError, GlGetError);

fn call<T>(name: &str, proc: Option<T>) -> T {
    proc.unwrap_or_else(|| panic!("libepoxy did not resolve {name}"))
}

/// Returns whether the current context is desktop OpenGL (vs GLES).
pub fn is_desktop_gl() -> bool {
    #[link(name = "epoxy")]
    unsafe extern "C" {
        fn epoxy_is_desktop_gl() -> u8;
    }
    // SAFETY: no arguments; epoxy has already loaded the GL library.
    unsafe { epoxy_is_desktop_gl() != 0 }
}

/// A raw GL resource id.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GlId(pub u32);

/// Creates a shader object of `kind` (vertex or fragment).
pub fn create_shader(kind: u32) -> Result<GlId, String> {
    let create = call("glCreateShader", glCreateShader());
    // SAFETY: `kind` is one of the GL shader type constants.
    let id = unsafe { create(kind) };
    if id == 0 {
        Err("glCreateShader returned 0".to_string())
    } else {
        Ok(GlId(id))
    }
}

/// Deletes a shader object.
pub fn delete_shader(shader: GlId) {
    let f = call("glDeleteShader", glDeleteShader());
    // SAFETY: id was created by `create_shader`.
    unsafe { f(shader.0) };
}

/// Compiles a shader object created by [`create_shader`].
pub fn compile_shader(shader: GlId, source: &str) -> Result<(), String> {
    let c_source = std::ffi::CString::new(source).map_err(|_| "shader contains NUL".to_string())?;
    let ptr = c_source.as_ptr();
    let src_array = [ptr];
    let source_fn = call("glShaderSource", glShaderSource());
    // SAFETY: shader id is live; pointer array lives for the call.
    unsafe {
        source_fn(shader.0, 1, src_array.as_ptr(), std::ptr::null());
    }
    let compile_fn = call("glCompileShader", glCompileShader());
    // SAFETY: shader id is live.
    unsafe { compile_fn(shader.0) };
    let status_fn = call("glGetShaderiv", glGetShaderiv());
    let mut status: i32 = 0;
    // SAFETY: out pointer is valid for the duration of the call.
    unsafe { status_fn(shader.0, GL_COMPILE_STATUS, &mut status) };
    if status == 0 {
        let log_fn = call("glGetShaderInfoLog", glGetShaderInfoLog());
        let mut log = [0 as c_char; 512];
        // SAFETY: fixed-size buffer, GL writes at most its length.
        unsafe {
            log_fn(shader.0, 512, std::ptr::null_mut(), log.as_mut_ptr());
        }
        // SAFETY: GL always NUL-terminates the info log.
        let message = unsafe { CStr::from_ptr(log.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        return Err(message);
    }
    Ok(())
}

/// Creates a program object.
pub fn create_program() -> Result<GlId, String> {
    let create = call("glCreateProgram", glCreateProgram());
    // SAFETY: no arguments.
    let id = unsafe { create() };
    if id == 0 {
        Err("glCreateProgram returned 0".to_string())
    } else {
        Ok(GlId(id))
    }
}

/// Attaches a shader to a program.
pub fn attach_shader(program: GlId, shader: GlId) {
    let f = call("glAttachShader", glAttachShader());
    // SAFETY: both ids are live GL objects.
    unsafe { f(program.0, shader.0) };
}

/// Binds a vertex attribute location by name before linking.
pub fn bind_attrib_location(program: GlId, index: u32, name: &str) {
    let f = call("glBindAttribLocation", glBindAttribLocation());
    let c_name = std::ffi::CString::new(name).unwrap_or_default();
    // SAFETY: name is NUL-terminated; program is a live GL object.
    unsafe { f(program.0, index, c_name.as_ptr()) };
}

/// Links a program and returns the link error, if any.
pub fn link_program(program: GlId) -> Result<(), String> {
    let link = call("glLinkProgram", glLinkProgram());
    // SAFETY: program id is a live GL object.
    unsafe { link(program.0) };
    let status_fn = call("glGetProgramiv", glGetProgramiv());
    let mut status: i32 = 0;
    // SAFETY: out pointer is valid for the duration of the call.
    unsafe { status_fn(program.0, GL_LINK_STATUS, &mut status) };
    if status == 0 {
        let log_fn = call("glGetProgramInfoLog", glGetProgramInfoLog());
        let mut log = [0 as c_char; 512];
        // SAFETY: fixed-size buffer, GL writes at most its length.
        unsafe { log_fn(program.0, 512, std::ptr::null_mut(), log.as_mut_ptr()) };
        // SAFETY: GL always NUL-terminates the info log.
        let message = unsafe { CStr::from_ptr(log.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        return Err(message);
    }
    Ok(())
}

/// Deletes a linked program.
pub fn delete_program(program: GlId) {
    let f = call("glDeleteProgram", glDeleteProgram());
    // SAFETY: id was created by `create_program`.
    unsafe { f(program.0) };
}

/// Returns the uniform location for `name`, or `-1` when optimized out.
pub fn uniform_location(program: GlId, name: &str) -> i32 {
    let f = call("glGetUniformLocation", glGetUniformLocation());
    let c_name = std::ffi::CString::new(name).unwrap_or_default();
    // SAFETY: name is NUL-terminated; program is a live GL object.
    unsafe { f(program.0, c_name.as_ptr()) }
}

/// Makes `program` current (0 unbinds).
pub fn use_program(program: GlId) {
    let f = call("glUseProgram", glUseProgram());
    // SAFETY: program is a live GL object (0 unbinds).
    unsafe { f(program.0) };
}

/// Sets an integer uniform.
pub fn uniform_1i(location: i32, value: i32) {
    let f = call("glUniform1i", glUniform1i());
    // SAFETY: location came from `uniform_location`.
    unsafe { f(location, value) };
}

/// Sets a vec2 uniform.
pub fn uniform_2f(location: i32, x: f32, y: f32) {
    let f = call("glUniform2f", glUniform2f());
    // SAFETY: location came from `uniform_location`.
    unsafe { f(location, x, y) };
}

/// Sets a vec3 uniform.
pub fn uniform_3f(location: i32, x: f32, y: f32, z: f32) {
    let f = call("glUniform3f", glUniform3f());
    // SAFETY: location came from `uniform_location`.
    unsafe { f(location, x, y, z) };
}

/// Sets a vec4 uniform.
pub fn uniform_4f(location: i32, x: f32, y: f32, z: f32, w: f32) {
    let f = call("glUniform4f", glUniform4f());
    // SAFETY: location came from `uniform_location`.
    unsafe { f(location, x, y, z, w) };
}

/// Sets a float uniform.
pub fn uniform_1f(location: i32, value: f32) {
    let f = call("glUniform1f", glUniform1f());
    // SAFETY: location came from `uniform_location`.
    unsafe { f(location, value) };
}

/// Sets a column-major 3x3 matrix uniform.
pub fn uniform_matrix_3fv(location: i32, matrix: &[f32; 9]) {
    let f = call("glUniformMatrix3fv", glUniformMatrix3fv());
    // SAFETY: matrix has 9 floats and location came from `uniform_location`.
    unsafe { f(location, 1, GL_FALSE, matrix.as_ptr()) };
}

/// Creates a texture object.
pub fn create_texture() -> GlId {
    let f = call("glGenTextures", glGenTextures());
    let mut id: u32 = 0;
    // SAFETY: out pointer is valid for the duration of the call.
    unsafe { f(1, &mut id) };
    GlId(id)
}

/// Deletes a texture object.
pub fn delete_texture(texture: GlId) {
    let f = call("glDeleteTextures", glDeleteTextures());
    // SAFETY: id was created by `create_texture`.
    unsafe { f(1, &texture.0) };
}

/// Deletes a buffer object.
pub fn delete_buffer(buffer: GlId) {
    let f = call("glDeleteBuffers", glDeleteBuffers());
    // SAFETY: id was created by `create_buffer`.
    unsafe { f(1, &buffer.0) };
}

/// Deletes a vertex array object.
pub fn delete_vertex_array(vao: GlId) {
    let f = call("glDeleteVertexArrays", glDeleteVertexArrays());
    // SAFETY: id was created by `create_vertex_array`.
    unsafe { f(1, &vao.0) };
}

/// Binds a 2D texture (0 unbinds).
pub fn bind_texture_2d(texture: u32) {
    let f = call("glBindTexture", glBindTexture());
    // SAFETY: texture is a live GL texture name or 0.
    unsafe { f(GL_TEXTURE_2D, texture) };
}

/// Sets a 2D texture parameter.
pub fn texture_parameter_i32(target: u32, name: u32, value: i32) {
    let f = call("glTexParameteri", glTexParameteri());
    // SAFETY: target/name/value are GL constants.
    unsafe { f(target, name, value) };
}

/// Allocates a 2D texture image (with null data for uninitialized storage).
pub fn tex_image_2d_rgba8(width: i32, height: i32, data: Option<&[u8]>) {
    let f = call("glTexImage2D", glTexImage2D());
    let ptr = data.map_or(std::ptr::null(), |slice| slice.as_ptr().cast::<c_void>());
    // SAFETY: when data is Some, the slice covers width*height*4 bytes; null is
    // valid for allocation-only uploads.
    unsafe {
        f(
            GL_TEXTURE_2D,
            0,
            GL_RGBA8 as i32,
            width,
            height,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            ptr,
        );
    }
}

/// Updates a sub-rectangle of the bound 2D texture.
pub fn tex_sub_image_2d_rgba8(x: i32, y: i32, width: i32, height: i32, data: &[u8]) {
    let f = call("glTexSubImage2D", glTexSubImage2D());
    // SAFETY: the caller guarantees `data` covers width*height*4 bytes.
    unsafe {
        f(
            GL_TEXTURE_2D,
            0,
            x,
            y,
            width,
            height,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            data.as_ptr().cast::<c_void>(),
        );
    }
}

/// Selects a texture unit.
pub fn active_texture(unit: u32) {
    let f = call("glActiveTexture", glActiveTexture());
    // SAFETY: unit is a valid GL texture unit constant.
    unsafe { f(unit) };
}

/// Sets pixel-store state.
pub fn pixel_store_i32(name: u32, value: i32) {
    let f = call("glPixelStorei", glPixelStorei());
    // SAFETY: name/value are GL constants.
    unsafe { f(name, value) };
}

/// Creates a vertex array object.
pub fn create_vertex_array() -> GlId {
    let f = call("glGenVertexArrays", glGenVertexArrays());
    let mut id: u32 = 0;
    // SAFETY: out pointer is valid for the duration of the call.
    unsafe { f(1, &mut id) };
    GlId(id)
}

/// Binds a vertex array object (0 unbinds).
pub fn bind_vertex_array(vao: GlId) {
    let f = call("glBindVertexArray", glBindVertexArray());
    // SAFETY: id was created by `create_vertex_array`.
    unsafe { f(vao.0) };
}

/// Creates a buffer object.
pub fn create_buffer() -> GlId {
    let f = call("glGenBuffers", glGenBuffers());
    let mut id: u32 = 0;
    // SAFETY: out pointer is valid for the duration of the call.
    unsafe { f(1, &mut id) };
    GlId(id)
}

/// Binds a buffer object (0 unbinds).
pub fn bind_buffer(target: u32, buffer: GlId) {
    let f = call("glBindBuffer", glBindBuffer());
    // SAFETY: target is a GL buffer target; id is a live buffer or 0.
    unsafe { f(target, buffer.0) };
}

/// Allocates buffer storage.
pub fn buffer_data(target: u32, size_bytes: usize, usage: u32) {
    let f = call("glBufferData", glBufferData());
    // SAFETY: null data allocates uninitialized storage of `size_bytes`.
    unsafe { f(target, size_bytes as isize, std::ptr::null(), usage) };
}

/// Updates part of a buffer.
pub fn buffer_sub_data(target: u32, offset_bytes: usize, data: &[f32]) {
    let f = call("glBufferSubData", glBufferSubData());
    // SAFETY: data slice is valid and fits the previously allocated buffer.
    unsafe {
        f(
            target,
            offset_bytes as isize,
            (data.len() * std::mem::size_of::<f32>()) as isize,
            data.as_ptr().cast::<c_void>(),
        );
    }
}

/// Enables a vertex attribute array.
pub fn enable_vertex_attrib_array(index: u32) {
    let f = call("glEnableVertexAttribArray", glEnableVertexAttribArray());
    // SAFETY: index is a valid attribute location.
    unsafe { f(index) };
}

/// Configures a vertex attribute pointer.
pub fn vertex_attrib_pointer(index: u32, size: i32, stride: i32, offset_bytes: usize) {
    let f = call("glVertexAttribPointer", glVertexAttribPointer());
    // SAFETY: the bound VBO covers the configured layout.
    unsafe {
        f(
            index,
            size,
            GL_FLOAT,
            GL_FALSE,
            stride,
            offset_bytes as *const c_void,
        );
    }
}

/// Issues a draw call.
pub fn draw_arrays(mode: u32, first: i32, count: i32) {
    let f = call("glDrawArrays", glDrawArrays());
    // SAFETY: the bound VAO/VBO are configured for this draw.
    unsafe { f(mode, first, count) };
}

/// Enables a GL capability.
pub fn enable(cap: u32) {
    let f = call("glEnable", glEnable());
    // SAFETY: cap is a GL capability constant.
    unsafe { f(cap) };
}

/// Disables a GL capability.
pub fn disable(cap: u32) {
    let f = call("glDisable", glDisable());
    // SAFETY: cap is a GL capability constant.
    unsafe { f(cap) };
}

/// Sets the blend function.
pub fn blend_func(src: u32, dst: u32) {
    let f = call("glBlendFunc", glBlendFunc());
    // SAFETY: src/dst are GL blend factor constants.
    unsafe { f(src, dst) };
}

/// Sets the viewport.
pub fn viewport(x: i32, y: i32, width: i32, height: i32) {
    let f = call("glViewport", glViewport());
    // SAFETY: dimensions are non-negative.
    unsafe { f(x, y, width, height) };
}

/// Sets the clear color.
pub fn clear_color(r: f32, g: f32, b: f32, a: f32) {
    let f = call("glClearColor", glClearColor());
    // SAFETY: no pointers.
    unsafe { f(r, g, b, a) };
}

/// Clears buffers selected by `mask`.
pub fn clear(mask: u32) {
    let f = call("glClear", glClear());
    // SAFETY: mask is a GL buffer bit mask.
    unsafe { f(mask) };
}

/// Returns a GL error code (0 when none).
pub fn get_error() -> u32 {
    let f = call("glGetError", glGetError());
    // SAFETY: no arguments.
    unsafe { f() }
}

/// Returns the current GL version string, if any.
pub fn version_string() -> Option<String> {
    let f = call("glGetString", glGetString());
    // SAFETY: GL returns a NUL-terminated string or null.
    let ptr = unsafe { f(GL_VERSION) };
    if ptr.is_null() {
        None
    } else {
        // SAFETY: GL guarantees a NUL-terminated string for GL_VERSION.
        Some(unsafe { CStr::from_ptr(ptr.cast::<c_char>()) }.to_string_lossy().into_owned())
    }
}

/// Queries one integer GL state value.
pub fn get_integerv(name: u32) -> i32 {
    let f = call("glGetIntegerv", glGetIntegerv());
    let mut value: i32 = 0;
    // SAFETY: out pointer is valid for the duration of the call.
    unsafe { f(name, &mut value) };
    value
}
